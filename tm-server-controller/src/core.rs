use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use dashmap::DashMap;
use dxr::{Fault, MethodCall, MethodResponse, TryFromValue, TryToParams, Value};

use tachyonix::{Receiver, Sender};
use thiserror::Error;
use tm_server_types::event::Event;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{error, info, warn};

use crate::method::TypeMethodCall;

/// How long the server may take to send the GBXRemote handshake after the TCP connection is open.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

const HANDSHAKE: &[u8] = b"GBXRemote 2";

/// Every method call starts with it.
const XML_HEADER: &[u8] = br#"<?xml version="1.0"?>"#;

/// Handlers of method calls and their responses are above it, the ones of callbacks are not.
const FIRST_HANDLER: u32 = 0x80000000;

/// Bytes waiting to be written before no more calls are taken from the queue.
/// Keeps a burst of calls from growing the write buffer without bound while the socket is slow.
const WRITE_HIGH_WATER: usize = 1 << 20;

/// Gets the raw body of the response, the caller parses it in its own task.
type Responder = oneshot::Sender<Bytes>;

#[derive(Debug)]
struct GbxMessage {
    /// The method call without the xml header, which is written with the packet.
    call: String,
    responder: Responder,
}

/// Asks the task owning the connection for something only it can do.
enum Control {
    /// Open a new connection if there is none, answered once it is open.
    Reconnect(oneshot::Sender<Result<(), ClientError>>),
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
/// One task owns the queue of calls and the connection: it writes the calls, reads the
/// responses and hands the callbacks to a task of their own, which parses and delivers them.
/// Interaction should be fully typed and can be achieved by importing trait from the types module.
///
/// When the connection drops, pending and new calls fail with [`ClientError::Disconnected`]
/// and [`TrackmaniaServer::reconnect`] opens a new one. Registered event handlers stay in place.
pub struct TrackmaniaServer {
    url: String,

    /// Queue of calls for the task owning the connection.
    message_sender: Sender<GbxMessage>,

    /// Reaches the task owning the connection for reconnects.
    control: mpsc::Sender<Control>,

    events: EventSinks,

    state: watch::Receiver<ConnectionState>,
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
        info!("Connected to the Trackmania server at {url}.");

        let (message_sender, calls) = tachyonix::channel::<GbxMessage>(128);
        let (control, controls) = mpsc::channel(4);
        let (state_sender, state) = watch::channel(ConnectionState::Connected);

        // With many players trackmania can dump a shitload of events so the capacity is very large to prevent overflows.
        let (global, _) = broadcast::channel(500);
        let events = EventSinks {
            global,
            registered: RegisiteredCallbacks::new(),
        };

        // Parsing callbacks happens next to the connection, so a burst of them does not hold up calls.
        let (callbacks, bodies) = mpsc::unbounded_channel();
        tokio::spawn(deliver_callbacks(bodies, events.clone()));

        tokio::spawn(
            Owner {
                url: url.clone(),
                calls,
                controls,
                callbacks,
                state: state_sender,
            }
            .run(stream),
        );

        Ok(Self {
            url,
            message_sender,
            control,
            events,
            state,
        })
    }

    /// Opens a new connection after the previous one ended. Does nothing while still connected.
    pub async fn reconnect(&self) -> Result<(), ClientError> {
        let (reply, answer) = oneshot::channel();
        self.control
            .send(Control::Reconnect(reply))
            .await
            .map_err(|_| ClientError::Disconnected)?;
        answer.await.map_err(|_| ClientError::Disconnected)?
    }

    pub fn is_connected(&self) -> bool {
        *self.state.borrow() == ConnectionState::Connected
    }

    /// Follows the connection state as it changes.
    pub fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.state.clone()
    }

    /// Resolves once the current connection is lost, with the reason why.
    pub async fn disconnected(&self) -> DisconnectReason {
        let mut state = self.state.clone();
        loop {
            if let ConnectionState::Disconnected(reason) = &*state.borrow_and_update() {
                return reason.clone();
            }
            // The task owning the connection only ends once the client is dropped.
            if state.changed().await.is_err() {
                return DisconnectReason::Closed;
            }
        }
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

        // serialize XML-RPC method call, the xml header goes with the packet.
        let call = MethodCall { name, params }.to_xml()?;

        // Responsible to notify us when the method response is there.
        // It is dropped without an answer if the connection ends first.
        let (responder, response) = oneshot::channel();
        self.message_sender
            .send(GbxMessage { call, responder })
            .await
            .map_err(|_| ClientError::Disconnected)?;

        // Wait till we receive the response for the method call.
        let body = response.await.map_err(|_| ClientError::Disconnected)?;

        // Parsed here, so the connection only moves bytes.
        Ok(MethodResponse::from_xml(&String::from_utf8_lossy(&body))?.value)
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

/// Parses and delivers the callbacks of every connection, in the order they arrived.
async fn deliver_callbacks(mut bodies: mpsc::UnboundedReceiver<Bytes>, events: EventSinks) {
    while let Some(body) = bodies.recv().await {
        events.dispatch(&String::from_utf8_lossy(&body));
    }
}

/// The task owning the queue of calls and the connection, for as long as the client lives.
/// Nothing else touches them, so no state is shared and none outlives its connection.
struct Owner {
    url: String,
    calls: Receiver<GbxMessage>,
    controls: mpsc::Receiver<Control>,
    callbacks: mpsc::UnboundedSender<Bytes>,
    state: watch::Sender<ConnectionState>,
}

impl Owner {
    async fn run(mut self, first: TcpStream) {
        let mut stream = Some(first);
        loop {
            if let Some(connected) = stream.take() {
                let Some(reason) = Connection::new()
                    .drive(
                        connected,
                        &mut self.calls,
                        &mut self.controls,
                        &self.callbacks,
                    )
                    .await
                else {
                    // Every sender is gone, so the client was dropped and nobody is left to notify.
                    return;
                };
                error!("Lost the connection to the Trackmania server: {reason}");
                // The connection is gone with its pending calls, which fail with `ClientError::Disconnected`.
                self.state
                    .send_replace(ConnectionState::Disconnected(reason));
            }

            // Disconnected: calls that slipped past the check fail now, they never wait for the next connection.
            tokio::select! {
                call = self.calls.recv() => {
                    if call.is_err() {
                        return;
                    }
                }
                control = self.controls.recv() => match control {
                    Some(Control::Reconnect(reply)) => match open(&self.url).await {
                        Ok(opened) => {
                            info!("Connected to the Trackmania server at {}.", self.url);
                            // Connected before the answer, so the first calls of the caller are taken.
                            self.state.send_replace(ConnectionState::Connected);
                            stream = Some(opened);
                            _ = reply.send(Ok(()));
                        }
                        Err(error) => _ = reply.send(Err(error)),
                    },
                    None => return,
                },
            }
        }
    }
}

/// What one connection to the server keeps: its buffers and the calls waiting on it.
struct Connection {
    read: BytesMut,
    write: BytesMut,
    /// Responders of sent calls by their handler.
    pending: HashMap<u32, Responder>,
    handler: u32,
}

impl Connection {
    fn new() -> Self {
        Self {
            read: BytesMut::with_capacity(8 * 1024),
            write: BytesMut::with_capacity(8 * 1024),
            pending: HashMap::new(),
            handler: FIRST_HANDLER,
        }
    }

    /// Writes queued calls and reads responses and callbacks until the connection ends.
    /// Returns why it ended, or nothing once the client is gone.
    ///
    /// Reading, writing and taking calls are branches of one loop and each is cancel safe,
    /// so a write the server does not take never hides that it closed the connection.
    async fn drive(
        mut self,
        mut stream: TcpStream,
        calls: &mut Receiver<GbxMessage>,
        controls: &mut mpsc::Receiver<Control>,
        callbacks: &mpsc::UnboundedSender<Bytes>,
    ) -> Option<DisconnectReason> {
        let (mut reader, mut writer) = stream.split();
        loop {
            tokio::select! {
                read = reader.read_buf(&mut self.read) => match read {
                    // The remote closed the connection. For this to be a clean
                    // shutdown, there should be no data in the read buffer. If
                    // there is, this means that the peer closed the socket while
                    // sending a frame.
                    Ok(0) if self.read.is_empty() => return Some(DisconnectReason::Closed),
                    Ok(0) => return Some(DisconnectReason::ClosedMidMessage),
                    Err(error) => return Some(DisconnectReason::Read(error.to_string())),
                    Ok(_) => {
                        while let Some((handler, body)) = next_packet(&mut self.read) {
                            if handler > FIRST_HANDLER {
                                match self.pending.remove(&handler) {
                                    Some(responder) => _ = responder.send(body),
                                    None => warn!("Received a response for unknown method call {handler}."),
                                }
                            } else {
                                // if its not a method response it must be an event.
                                _ = callbacks.send(body);
                            }
                        }
                    }
                },
                written = writer.write_buf(&mut self.write), if !self.write.is_empty() => {
                    if let Err(error) = written {
                        return Some(DisconnectReason::Write(error.to_string()));
                    }
                }
                call = calls.recv(), if self.write.len() < WRITE_HIGH_WATER => {
                    let Ok(call) = call else {
                        return None;
                    };
                    self.queue(call);
                    // Whatever else waits goes out with it.
                    while self.write.len() < WRITE_HIGH_WATER {
                        let Ok(call) = calls.try_recv() else {
                            break;
                        };
                        self.queue(call);
                    }
                }
                Some(Control::Reconnect(reply)) = controls.recv() => {
                    // Still connected, nothing to do.
                    _ = reply.send(Ok(()));
                }
            }
        }
    }

    /// Puts a call into the write buffer as a packet and keeps its responder for the response.
    fn queue(&mut self, message: GbxMessage) {
        // Increment the handler before each method call. Responses use handlers above 0x80000000.
        self.handler = self.handler.checked_add(1).unwrap_or(FIRST_HANDLER + 1);
        let handler = self.handler;

        // Registered before writing so a fast response always finds its responder.
        self.pending.insert(handler, message.responder);

        // Since GbxRemote packets expect little endian write them out.
        let size = XML_HEADER.len() + message.call.len();
        self.write.reserve(8 + size);
        self.write.put_u32_le(size as u32);
        self.write.put_u32_le(handler);
        self.write.put_slice(XML_HEADER);
        self.write.put_slice(message.call.as_bytes());

        tracing::debug!("Queued a method call {handler}: {:?}", message.call);
    }
}

/// Takes the next complete packet out of the buffer, its body without a copy.
fn next_packet(buffer: &mut BytesMut) -> Option<(u32, Bytes)> {
    let header = buffer.get(..8)?;
    let size = u32::from_le_bytes(header[..4].try_into().expect("4 bytes")) as usize;
    let handler = u32::from_le_bytes(header[4..].try_into().expect("4 bytes"));
    if buffer.len() < 8 + size {
        return None;
    }
    buffer.advance(8);
    Some((handler, buffer.split_to(size).freeze()))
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
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    use super::{ClientError, DisconnectReason, GbxMessage, TrackmaniaServer};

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
            self.read_call_body().await.0
        }

        /// Reads the next method call and returns its handler and body.
        async fn read_call_body(&mut self) -> (u32, String) {
            let size = timeout(LIMIT, self.0.read_u32_le()).await.unwrap().unwrap();
            let handler = self.0.read_u32_le().await.unwrap();
            let mut body = vec![0; size as usize];
            self.0.read_exact(&mut body).await.unwrap();
            (handler, String::from_utf8(body).unwrap())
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

    #[tokio::test]
    async fn a_call_queued_after_the_drop_fails_and_never_reaches_the_next_connection() {
        let (fake, url) = FakeServer::start().await;
        let (server, connection) = tokio::join!(
            async { TrackmaniaServer::new(url).await.unwrap() },
            fake.accept()
        );
        drop(connection);
        timeout(LIMIT, server.disconnected()).await.unwrap();

        // A call which saw the connection up right before it dropped reaches the queue only now.
        let (responder, response) = oneshot::channel();
        server
            .message_sender
            .send(GbxMessage {
                call: "<methodCall><methodName>GetVersion</methodName><params/></methodCall>"
                    .into(),
                responder,
            })
            .await
            .unwrap();
        assert!(
            timeout(LIMIT, response)
                .await
                .expect("the call waits for a connection that may never come")
                .is_err()
        );

        let (reconnected, mut connection) = tokio::join!(server.reconnect(), fake.accept());
        reconnected.unwrap();
        let (result, ()) = tokio::join!(call(&server), async {
            let (handler, body) = connection.read_call_body().await;
            assert!(
                body.contains("EnableCallbacks"),
                "the new connection got another call first: {body}"
            );
            connection.respond_true(handler).await;
        });
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn a_server_closing_while_a_write_is_stuck_is_noticed() {
        let (fake, url) = FakeServer::start().await;
        let (server, mut connection) = tokio::join!(
            async { Arc::new(TrackmaniaServer::new(url).await.unwrap()) },
            fake.accept()
        );

        // Far more than the socket buffers hold, and the server reads only its header.
        let stuck = tokio::spawn({
            let server = server.clone();
            async move {
                server
                    .call::<_, bool>("ChatSendServerMessage", "x".repeat(32 << 20))
                    .await
            }
        });
        let size = timeout(LIMIT, connection.0.read_u32_le())
            .await
            .unwrap()
            .unwrap();
        assert!(size > 32 << 20);
        connection.0.shutdown().await.unwrap();

        assert_eq!(
            timeout(LIMIT, server.disconnected())
                .await
                .expect("the closed connection went unnoticed behind the write"),
            DisconnectReason::Closed
        );
        assert!(matches!(
            timeout(LIMIT, stuck).await.unwrap().unwrap(),
            Err(ClientError::Disconnected)
        ));
    }
}
