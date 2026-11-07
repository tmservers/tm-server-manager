//! Connecting to the Trackmania server and keeping that connection up.

use std::{
    collections::HashMap,
    future::Future,
    time::{Duration, SystemTime},
};

use dxr::{TryFromValue, Value};
use tm_server_controller::{
    ClientError, TrackmaniaServer,
    method::{ModeScriptMethodsXmlRpc, XmlRpcMethods},
};
use tokio::time::{Instant, sleep};

use crate::{
    TRACKMANIA,
    config::reapply_config,
    fatal::{self, Fatal},
    state::{check_allowed_players, sync_players},
};

const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Start times estimated further apart than this mean the server restarted in between.
const RESTART_TOLERANCE: Duration = Duration::from_secs(15);

pub struct ConnectSettings {
    pub superadmin_password: String,
    /// How long to keep trying to (re)connect before giving up.
    pub timeout: Duration,
}

/// Why an attempt to connect failed.
enum Failure {
    /// Worth another try, e.g. the server is not up yet.
    Retry(ClientError),
    /// Trying again cannot help.
    Abort(Fatal),
}

impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        Failure::Retry(error)
    }
}

/// Connects to the server and prepares the session, retrying until the timeout passes.
pub async fn connect(url: &str, settings: &ConnectSettings) -> Result<TrackmaniaServer, Fatal> {
    let password = settings.superadmin_password.as_str();
    retry(
        "connect to the Trackmania server",
        settings.timeout,
        || async move {
            let server = TrackmaniaServer::new(url).await?;
            init_session(&server, password).await?;
            Ok(server)
        },
    )
    .await
}

/// Restores the connection whenever it drops and brings the server back in line with the backend.
/// Reports a fatal error when the connection cannot be restored within the timeout.
pub fn supervise(settings: ConnectSettings, mut started_at: Option<SystemTime>) {
    tokio::spawn(async move {
        let server = TRACKMANIA.wait();
        let password = settings.superadmin_password.as_str();
        loop {
            let reason = server.disconnected().await;
            tracing::error!(
                "Lost the connection to the Trackmania server ({reason}). Reconnecting..."
            );

            let reconnected = retry(
                "reconnect to the Trackmania server",
                settings.timeout,
                || async move {
                    server.reconnect().await?;
                    init_session(server, password).await
                },
            )
            .await;
            if let Err(fatal) = reconnected {
                fatal::report(fatal);
                return;
            }

            let now_started_at = server_started_at(server).await;
            let restarted = match (started_at, now_started_at) {
                (Some(before), Some(now)) => {
                    let drift = before
                        .duration_since(now)
                        .unwrap_or_else(|error| error.duration());
                    drift > RESTART_TOLERANCE
                }
                // Without both estimates assume the worst.
                _ => true,
            };
            started_at = now_started_at;

            restore(server, restarted).await;
        }
    });
}

/// Estimates when the server process started from its uptime. `None` if the server does not tell.
pub async fn server_started_at(server: &TrackmaniaServer) -> Option<SystemTime> {
    let stats: HashMap<String, Value> = server
        .call("GetNetworkStats", ())
        .await
        .inspect_err(|error| tracing::warn!("Could not read the server uptime: {error}"))
        .ok()?;
    let uptime = i32::try_from_value(stats.get("Uptime")?).ok()?;
    SystemTime::now().checked_sub(Duration::from_secs(uptime.max(0) as u64))
}

/// Prepares a fresh connection: API versions, authentication and the callbacks the bridge relies on.
async fn init_session(server: &TrackmaniaServer, superadmin_password: &str) -> Result<(), Failure> {
    let _: bool = server.call("SetApiVersion", "2023-03-25").await?;

    match server.authenticate("SuperAdmin", superadmin_password).await {
        Ok(true) => {}
        Ok(false) => return Err(rejected_password("the login was refused".into())),
        Err(ClientError::Fault { fault }) => return Err(rejected_password(fault.to_string())),
        Err(error) => return Err(error.into()),
    }

    let _: bool = server
        .call(
            "TriggerModeScriptEventArray",
            ("XmlRpc.SetApiVersion", ["3.11"]),
        )
        .await?;

    server.enable_callbacks(true).await?;
    server.enable_mode_script_callbacks(true).await?;

    server.chat_manual_routing(true, false).await?;

    Ok(())
}

fn rejected_password(reason: String) -> Failure {
    Failure::Abort(Fatal::Config(format!(
        "The Trackmania server rejected the SuperAdmin password ({reason}). Check TM_SUPERADMIN_PASSWORD."
    )))
}

/// Brings the server back in line with the backend after a reconnect.
async fn restore(server: &TrackmaniaServer, restarted: bool) {
    if restarted {
        tracing::warn!("The Trackmania server restarted. Re-applying the configuration.");
        reapply_config().await;
    }

    // Players may have joined or left while events were not received.
    if let Err(error) = sync_players().await {
        tracing::error!("Could not sync the players after reconnecting: {error}");
    }
    check_allowed_players();

    if let Err(error) = server
        .chat_send_server_massage("[tmservers.live] Reconnected the server to the backend.")
        .await
    {
        tracing::error!("Could not send the reconnect message: {error}");
    }
    tracing::info!("Restored the connection to the Trackmania server.");
}

/// Runs `attempt` with exponential backoff until it succeeds, aborts, or `timeout` passes.
async fn retry<T, F, Fut>(what: &str, timeout: Duration, mut attempt: F) -> Result<T, Fatal>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Failure>>,
{
    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_secs(1);
    loop {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(Failure::Abort(fatal)) => return Err(fatal),
            Err(Failure::Retry(error)) => error,
        };

        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Fatal::Runtime(format!(
                "Could not {what} within {}s. Last error: {error}",
                timeout.as_secs()
            )));
        }

        let wait = backoff.min(left);
        tracing::warn!(
            "Could not {what}: {error}. Retrying in {:.1}s.",
            wait.as_secs_f32()
        );
        sleep(wait).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}
