use std::borrow::Cow;
use std::io::Cursor;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, BytesMut};
use dashmap::DashMap;
use dxr::{Fault, MethodCall, MethodResponse, TryFromValue, TryToParams, Value};

use tachyonix::Sender;
use thiserror::Error;
use tm_server_types::event::Event;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, OwnedMutexGuard, broadcast, oneshot, watch};
use tracing::{error, info, warn};

use crate::method::TypeMethodCall;

/// How long the server may take to send the GBXRemote handshake after the TCP connection is open.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

const HANDSHAKE: &[u8] = b"GBXRemote 2";

#[derive(Debug)]
struct GbxPacket {
    handler: u32,
    body: String,
}

impl GbxPacket {
    fn parse(buf: &mut Cursor<&[u8]>) -> Result<GbxPacket, ClientError> {
        if buf.remaining() < 8 {
            return Err(ClientError::Incomplete);
        }
        let size = buf.get_u32_le() as usize;
        let handler = buf.get_u32_le();
        if buf.remaining() < size {
            return Err(ClientError::Incomplete);
        }

        let body = String::from_utf8_lossy(&buf.chunk()[..size]).into_owned();

        // Advance the buffer to body size. (Header Methods calls of u32 do this automatically)
        buf.advance(size);

        Ok(GbxPacket { handler, body })
    }

    fn is_method_response(&self) -> bool {
        self.handler > 0x80000000u32
    }
}

type Responder = oneshot::Sender<Result<MethodResponse, dxr::Error>>;

#[derive(Debug)]
struct GbxMessage {
    content: String,
    responder: Responder,
}

/// Associates all events to a channel.
#[derive(Clone, Debug)]
struct RegisiteredCallbacks(
    #[allow(clippy::type_complexity)]
    Arc<
        DashMap<
            String,
            (
                broadcast::Receiver<Arc<Event>>,
                broadcast::Sender<Arc<Event>>,
            ),
        >,
    >,
);

impl RegisiteredCallbacks {
    fn new() -> Self {
        RegisiteredCallbacks(Arc::new(DashMap::new()))
    }

    fn get(&self, key: &str) -> broadcast::Receiver<Arc<Event>> {
        if let Some(entry) = self.0.get(key) {
            entry.1.subscribe()
        } else {
            let new_channel = broadcast::channel::<Arc<Event>>(8);
            let ret = new_channel.0.subscribe();

            self.0
                .insert(key.to_owned(), (new_channel.1, new_channel.0));

            ret
        }
    }

    fn send(&self, key: &str, event: Arc<Event>) {
        if let Some(entry) = self.0.get(key) {
            _ = entry.1.send(event);
        }
    }
}

/// Everything events get delivered to. Outlives single connections so subscriptions survive a reconnect.
#[derive(Clone, Debug)]
struct EventSinks {
    global: broadcast::Sender<Arc<Event>>,
    registered: RegisiteredCallbacks,
}

impl EventSinks {
    fn dispatch(&self, body: &str) {
        match parse_callback(body) {
            Ok(Some((name, event))) => {
                let event = Arc::new(event);
                // Having no global listener is fine, so a failed send is not an error.
                _ = self.global.send(event.clone());
                self.registered.send(&name, event);
            }
            Ok(None) => {}
            Err(error) => error!("Could not parse callback from the server: {error}"),
        }
    }
}

/// Parses a callback into its name and typed event. Returns `None` for events that are not typed yet.
fn parse_callback(body: &str) -> Result<Option<(String, Event)>, String> {
    let callback = MethodCall::from_xml(body).map_err(|e| format!("invalid callback: {e}"))?;
    let name = callback.name.to_string();

    // Event from the ModeScript extension which is the newer counterpart to the legacy events.
    if name == "ManiaPlanet.ModeScriptCallbackArray" {
        let [script_name, values, ..] = callback.params.as_slice() else {
            return Err("ModeScript callback is missing parameters".into());
        };
        let script_name = String::try_from_value(script_name).map_err(|e| e.to_string())?;
        let values = Vec::<Value>::try_from_value(values).map_err(|e| e.to_string())?;
        let body = values
            .first()
            .ok_or_else(|| format!("ModeScript callback {script_name} has no body"))?;
        let body = String::try_from_value(body).map_err(|e| e.to_string())?;

        tracing::debug!("Received callback new. Name: {script_name}, Body: {body:?}");

        // Parse the event to make it fully typed.
        let event = Event::from_modescript(&script_name, body)
            .map_err(|e| format!("could not deserialize ModeScript event {script_name}: {e:?}"))?;
        Ok(event.map(|event| (script_name, event)))
    } else {
        tracing::debug!(
            "Received callback old. Name: {:?} , Body: {:?}",
            name,
            callback.params
        );
        let event = Event::from_legacy(&name, callback.params)
            .map_err(|e| format!("could not deserialize legacy event {name}: {e:?}"))?;
        Ok(event.map(|event| (name, event)))
    }
}

/// Whether the client currently has a connection to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Disconnected(DisconnectReason),
}

/// Why a connection to the server ended.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DisconnectReason {
    #[error("the server closed the connection")]
    Closed,
    #[error("the server closed the connection in the middle of a message")]
    ClosedMidMessage,
    #[error("reading from the server failed: {0}")]
    Read(String),
    #[error("writing to the server failed: {0}")]
    Write(String),
}

/// Interact with a server through xml-rpc.
/// Implemented with separate read and write threads.
/// Events will also execute as separate tokio tasks.
/// Interaction should be fully typed and can be achieved by importing trait from the types module.
///
/// When the connection drops, pending and new calls fail with [`ClientError::Disconnected`]
/// and [`TrackmaniaServer::reconnect`] opens a new one. Registered event handlers stay in place.
pub struct TrackmaniaServer {
    url: String,

    /// Handler to reach the write thread and pass a message to the server.
    message_sender: Sender<GbxMessage>,

    /// Queue of messages to write. Locked by the task driving the current connection.
    outbox: Arc<Mutex<tachyonix::Receiver<GbxMessage>>>,

    events: EventSinks,

    state: Arc<watch::Sender<ConnectionState>>,

    /// Serializes reconnect attempts.
    reconnecting: Mutex<()>,
}

impl std::fmt::Debug for TrackmaniaServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackmaniaServer")
            .field("url", &self.url)
            .field("state", &*self.state.borrow())
            .finish_non_exhaustive()
    }
}

impl TrackmaniaServer {
    pub async fn new(url: impl Into<String>) -> Result<Self, ClientError> {
        let url = url.into();
        let stream = open(&url).await?;

        let (message_sender, outbox) = tachyonix::channel::<GbxMessage>(128);

        // With many players trackmania can dump a shitload of events so the capacity is very large to prevent overflows.
        let (global, _) = broadcast::channel(500);

        let client = Self {
            url,
            message_sender,
            outbox: Arc::new(Mutex::new(outbox)),
            events: EventSinks {
                global,
                registered: RegisiteredCallbacks::new(),
            },
            state: Arc::new(watch::Sender::new(ConnectionState::Connected)),
            reconnecting: Mutex::new(()),
        };

        let outbox = client.outbox.clone().lock_owned().await;
        client.start_connection(stream, outbox);

        Ok(client)
    }

    /// Opens a new connection after the previous one ended. Does nothing while still connected.
    pub async fn reconnect(&self) -> Result<(), ClientError> {
        let _reconnecting = self.reconnecting.lock().await;
        if self.is_connected() {
            return Ok(());
        }

        let stream = open(&self.url).await?;

        // Waits for the task of the previous connection to let go of the queue.
        let outbox = self.outbox.clone().lock_owned().await;
        self.start_connection(stream, outbox);

        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        *self.state.borrow() == ConnectionState::Connected
    }

    /// Follows the connection state as it changes.
    pub fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.state.subscribe()
    }

    /// Resolves once the current connection is lost, with the reason why.
    pub async fn disconnected(&self) -> DisconnectReason {
        let mut state = self.state.subscribe();
        loop {
            if let ConnectionState::Disconnected(reason) = &*state.borrow_and_update() {
                return reason.clone();
            }
            // Cannot fail because `self` keeps the sender alive.
            _ = state.changed().await;
        }
    }

    fn start_connection(
        &self,
        stream: TcpStream,
        outbox: OwnedMutexGuard<tachyonix::Receiver<GbxMessage>>,
    ) {
        // Set before the task starts so a connection that fails right away cannot be overwritten as connected.
        self.state.send_replace(ConnectionState::Connected);
        info!("Connected to the Trackmania server at {}.", self.url);

        tokio::spawn(drive_connection(
            stream,
            outbox,
            self.events.clone(),
            self.state.clone(),
        ));
    }

    /// Returns a handle that receives every message of the selected event.
    pub fn subscribe<'a>(&'a self, event: impl Into<&'a str>) -> broadcast::Receiver<Arc<Event>> {
        self.events.registered.get(event.into())
    }

    /// Executes the specified function whenever the specified event is triggered.
    //TODO: maybe supply the trackmania server as a ref somehow but im not sure how to do that rn so whatever.
    pub fn on<'b, T, F, R>(&self, event: impl Into<&'b str>, execute: F)
    where
        for<'a> &'a T: From<&'a Event>,
        for<'a> F: async_fn_traits::AsyncFn1<&'a T, OutputFuture: Send, Output = R>,
        F: Send + Sync + 'static,
    {
        let mut receiver = self.events.registered.get(event.into());

        tokio::spawn(async move {
            while let Some(event) = next_event(&mut receiver).await {
                execute(Into::<&T>::into(event.deref())).await;
            }
        });
    }

    /// The specified handler function gets called on every event that the server sends to us.
    pub fn on_event(&self, handle: impl Fn(&Event) + Send + Sync + 'static) {
        let mut receiver = self.events.global.subscribe();

        tokio::spawn(async move {
            while let Some(event) = next_event(&mut receiver).await {
                handle(&event);
            }
        });
    }

    /// Allows to call a method on the server through the Method enum.
    /// Needs to be awaited in order to be executed and receive the response.
    pub async fn method(
        &self,
        method: tm_server_types::method::MethodCall,
    ) -> tm_server_types::method::MethodResponse {
        method.call_with_server(self).await
    }

    /// Allows to call a method on the server.
    /// Needs to be awaited in order to be executed and receive the response.
    //#[tracing::instrument(name = "TrackmaniaServer::call", level = "info")]
    pub async fn call<P, R: TryFromValue>(&self, method: &str, args: P) -> Result<R, ClientError>
    where
        P: TryToParams + std::fmt::Debug,
    {
        let params = args.try_to_params()?;
        let result = self.call_inner(Cow::Borrowed(method), params).await?;

        // extract return value
        Ok(R::try_from_value(&result)?)
    }

    // Internal helper to get correct method call response.
    async fn call_inner(
        &self,
        name: Cow<'_, str>,
        params: Vec<Value>,
    ) -> Result<Value, ClientError> {
        // Fail right away instead of queueing calls nobody will answer.
        if !self.is_connected() {
            return Err(ClientError::Disconnected);
        }

        // serialize XML-RPC method call
        let request_xml = MethodCall { name, params }.to_xml()?;

        // concatenate the body with the xml header.
        let body = [r#"<?xml version="1.0"?>"#, &request_xml].join("");

        // Responsible to notify us when the method response is there.
        // It is dropped without an answer if the connection ends first.
        let (responder, response) = oneshot::channel();
        self.message_sender
            .send(GbxMessage {
                content: body,
                responder,
            })
            .await
            .map_err(|_| ClientError::Disconnected)?;

        // Wait till we receive the response for the method call.
        let response = response.await.map_err(|_| ClientError::Disconnected)?;

        Ok(response?.value)
    }
}

/// Receives the next event, skipping over events missed because the handler fell behind.
async fn next_event(receiver: &mut broadcast::Receiver<Arc<Event>>) -> Option<Arc<Event>> {
    loop {
        match receiver.recv().await {
            Ok(event) => return Some(event),
            Err(RecvError::Lagged(missed)) => {
                warn!("An event handler fell behind and missed {missed} events.")
            }
            Err(RecvError::Closed) => return None,
        }
    }
}

/// Opens a TCP connection and checks the GBXRemote handshake.
async fn open(url: &str) -> Result<TcpStream, ClientError> {
    let connection_error = |error: std::io::Error| ClientError::Connection {
        error: error.to_string(),
    };

    let mut stream = TcpStream::connect(url).await.map_err(connection_error)?;

    let handshake = async {
        let mut size = [0; 4];
        stream.read_exact(&mut size).await?;
        let size = u32::from_le_bytes(size) as usize;
        if size != HANDSHAKE.len() {
            return Ok(Err(format!("unexpected handshake length {size}")));
        }
        let mut name = vec![0; size];
        stream.read_exact(&mut name).await?;
        Ok::<_, std::io::Error>(if name == HANDSHAKE {
            Ok(())
        } else {
            Err(format!(
                "expected handshake GBXRemote 2 got: {}",
                String::from_utf8_lossy(&name)
            ))
        })
    };

    match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Err(_) => Err(ClientError::Connection {
            error: "timed out waiting for the GBXRemote handshake".into(),
        }),
        Ok(Err(error)) => Err(connection_error(error)),
        Ok(Ok(Err(error))) => Err(ClientError::Connection { error }),
        Ok(Ok(Ok(()))) => Ok(stream),
    }
}

/// Writes queued messages and reads responses and events until the connection ends,
/// then fails everything still waiting on it and marks the server as disconnected.
async fn drive_connection(
    stream: TcpStream,
    mut outbox: OwnedMutexGuard<tachyonix::Receiver<GbxMessage>>,
    events: EventSinks,
    state: Arc<watch::Sender<ConnectionState>>,
) {
    let (reader, mut writer) = stream.into_split();

    // Responders of sent calls by their handler. Scoped to this connection.
    let pending: Arc<DashMap<u32, Responder>> = Arc::new(DashMap::new());

    let mut read_task = tokio::spawn(read_loop(reader, pending.clone(), events));

    let mut handler = 0x80000000u32;
    let reason = loop {
        tokio::select! {
            joined = &mut read_task => {
                break joined.unwrap_or_else(|error| {
                    DisconnectReason::Read(format!("the read loop failed: {error}"))
                });
            }
            message = outbox.recv() => {
                // Every sender is gone, so the client was dropped and nobody is left to notify.
                let Ok(message) = message else {
                    read_task.abort();
                    return;
                };

                // Increment the handler before each method call. Responses use handlers above 0x80000000.
                handler = handler.checked_add(1).unwrap_or(0x80000001);

                // Registered before writing so a fast response always finds its responder.
                pending.insert(handler, message.responder);

                if let Err(error) = write_packet(&mut writer, handler, &message.content).await {
                    read_task.abort();
                    break DisconnectReason::Write(error.to_string());
                }

                tracing::debug!("Sent a method call {handler}: {:?}", message.content);
            }
        }
    };

    error!("Lost the connection to the Trackmania server: {reason}");
    state.send_replace(ConnectionState::Disconnected(reason));

    // Dropping the responders fails the calls waiting on them with `ClientError::Disconnected`.
    pending.clear();
    while let Ok(message) = outbox.try_recv() {
        drop(message);
    }
}

async fn write_packet(
    writer: &mut OwnedWriteHalf,
    handler: u32,
    body: &str,
) -> std::io::Result<()> {
    // Since GbxRemote packets expect little endian write them out.
    let mut packet = Vec::with_capacity(8 + body.len());
    packet.extend_from_slice(&(body.len() as u32).to_le_bytes());
    packet.extend_from_slice(&handler.to_le_bytes());
    packet.extend_from_slice(body.as_bytes());
    writer.write_all(&packet).await
}

/// Receives method call responses and events from the server until the connection ends.
async fn read_loop(
    mut reader: OwnedReadHalf,
    pending: Arc<DashMap<u32, Responder>>,
    events: EventSinks,
) -> DisconnectReason {
    let mut buffer: BytesMut = BytesMut::with_capacity(1024);

    /// Ensures only complete messages get passed as a valid packet and keeps the buffer in check.
    fn parse_packet(buffer: &mut BytesMut) -> Option<GbxPacket> {
        let mut cursor = Cursor::new(&buffer[..]);

        if let Ok(packet) = GbxPacket::parse(&mut cursor) {
            buffer.advance(cursor.position() as usize);

            // Return the frame to the caller.
            Some(packet)
        } else {
            None
        }
    }

    loop {
        while let Some(packet) = parse_packet(&mut buffer) {
            if packet.is_method_response() {
                let Some((_, responder)) = pending.remove(&packet.handler) else {
                    warn!(
                        "Received a response for unknown method call {}.",
                        packet.handler
                    );
                    continue;
                };
                let response = MethodResponse::from_xml(&packet.body);
                tracing::debug!(
                    "Received a response to a method call {}: {response:?}",
                    packet.handler
                );
                _ = responder.send(response);
            } else {
                // if its not a method response it must be an event.
                events.dispatch(&packet.body);
            }
        }

        // If we failed parsing a full packet we must have a partial packet.
        // That means we wait for another activity on the tcp socket.
        match reader.read_buf(&mut buffer).await {
            // The remote closed the connection. For this to be a clean
            // shutdown, there should be no data in the read buffer. If
            // there is, this means that the peer closed the socket while
            // sending a frame.
            Ok(0) if buffer.is_empty() => return DisconnectReason::Closed,
            Ok(0) => return DisconnectReason::ClosedMidMessage,
            Err(error) => return DisconnectReason::Read(error.to_string()),
            Ok(_) => (),
        }
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    /// Error variant for XML-RPC server faults.
    #[error("Trackmania server fault: {}", fault)]
    Fault {
        /// Fault returned by the server.
        #[from]
        fault: Fault,
    },
    /// Error variant for XML-RPC errors.
    #[error("XML-RPC error: {}", error)]
    RPC {
        /// XML-RPC parsing error.
        #[from]
        error: dxr::Error,
    },
    #[error("request incomplete")]
    Incomplete,
    #[error("Connection error: {}", error)]
    Connection {
        /// XML-RPC parsing error.
        error: String,
    },
    /// The call was not answered because there is no connection to the server.
    #[error("not connected to the Trackmania server")]
    Disconnected,
}

#[allow(unused)]
impl ClientError {
    fn fault(fault: Fault) -> Self {
        ClientError::Fault { fault }
    }

    fn rpc(error: dxr::Error) -> Self {
        ClientError::RPC { error }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tm_server_types::event::Event;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    use super::{ClientError, DisconnectReason, TrackmaniaServer};

    const LIMIT: Duration = Duration::from_secs(5);

    /// Stands in for a Trackmania server on a local port.
    struct FakeServer {
        listener: TcpListener,
    }

    impl FakeServer {
        async fn start() -> (Self, String) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = listener.local_addr().unwrap().to_string();
            (Self { listener }, url)
        }

        async fn accept(&self) -> FakeConnection {
            let (mut stream, _) = timeout(LIMIT, self.listener.accept())
                .await
                .unwrap()
                .unwrap();
            stream.write_all(&11u32.to_le_bytes()).await.unwrap();
            stream.write_all(b"GBXRemote 2").await.unwrap();
            FakeConnection(stream)
        }
    }

    struct FakeConnection(TcpStream);

    impl FakeConnection {
        /// Reads the next method call and returns its handler.
        async fn read_call(&mut self) -> u32 {
            let size = timeout(LIMIT, self.0.read_u32_le()).await.unwrap().unwrap();
            let handler = self.0.read_u32_le().await.unwrap();
            let mut body = vec![0; size as usize];
            self.0.read_exact(&mut body).await.unwrap();
            handler
        }

        async fn send(&mut self, handler: u32, body: &str) {
            self.0
                .write_all(&(body.len() as u32).to_le_bytes())
                .await
                .unwrap();
            self.0.write_all(&handler.to_le_bytes()).await.unwrap();
            self.0.write_all(body.as_bytes()).await.unwrap();
        }

        async fn respond_true(&mut self, handler: u32) {
            self.send(
                handler,
                r#"<?xml version="1.0" encoding="UTF-8"?><methodResponse><params><param><value><boolean>1</boolean></value></param></params></methodResponse>"#,
            )
            .await;
        }

        async fn send_chat_callback(&mut self) {
            self.send(
                0,
                r#"<?xml version="1.0" encoding="UTF-8"?><methodCall><methodName>ManiaPlanet.PlayerChat</methodName><params><param><value><i4>0</i4></value></param><param><value><string>AAAAAAAAAAAAAAAAAAAAAA</string></value></param><param><value><string>hi</string></value></param><param><value><boolean>0</boolean></value></param><param><value><i4>0</i4></value></param></params></methodCall>"#,
            )
            .await;
        }
    }

    async fn call(server: &TrackmaniaServer) -> Result<bool, ClientError> {
        timeout(LIMIT, server.call("EnableCallbacks", true))
            .await
            .expect("call did not finish")
    }

    #[tokio::test]
    async fn lost_connection_fails_pending_and_later_calls() {
        let (fake, url) = FakeServer::start().await;
        let (server, mut connection) = tokio::join!(
            async { TrackmaniaServer::new(url).await.unwrap() },
            fake.accept()
        );

        let (result, ()) = tokio::join!(call(&server), async {
            connection.read_call().await;
            drop(connection);
        });

        assert!(matches!(result, Err(ClientError::Disconnected)));
        assert_eq!(
            timeout(LIMIT, server.disconnected()).await.unwrap(),
            DisconnectReason::Closed
        );
        assert!(matches!(
            call(&server).await,
            Err(ClientError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn reconnect_keeps_event_handlers_and_serves_calls() {
        let (fake, url) = FakeServer::start().await;
        let (server, connection) = tokio::join!(
            async { TrackmaniaServer::new(url).await.unwrap() },
            fake.accept()
        );

        let (events, mut received) = mpsc::unbounded_channel::<Arc<Event>>();
        server.on_event(move |event| {
            _ = events.send(Arc::new(event.clone()));
        });

        drop(connection);
        timeout(LIMIT, server.disconnected()).await.unwrap();

        let (reconnected, mut connection) = tokio::join!(server.reconnect(), fake.accept());
        reconnected.unwrap();
        assert!(server.is_connected());

        connection.send_chat_callback().await;
        let event = timeout(LIMIT, received.recv()).await.unwrap().unwrap();
        assert!(matches!(&*event, Event::PlayerChat(chat) if chat.text == "hi"));

        let (result, ()) = tokio::join!(call(&server), async {
            let handler = connection.read_call().await;
            connection.respond_true(handler).await;
        });
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn malformed_callback_keeps_connection() {
        let (fake, url) = FakeServer::start().await;
        let (server, mut connection) = tokio::join!(
            async { TrackmaniaServer::new(url).await.unwrap() },
            fake.accept()
        );

        connection.send(0, "<methodCall>broken").await;

        let (result, ()) = tokio::join!(call(&server), async {
            let handler = connection.read_call().await;
            connection.respond_true(handler).await;
        });
        assert!(result.unwrap());
    }
}
