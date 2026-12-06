use std::{convert::Infallible, process::ExitCode, sync::OnceLock, time::Duration};

use nadeo_api::NadeoClient;

use spacetimedb_sdk::Uuid;
use tm_server_controller::TrackmaniaServer;

use crate::{
    chat::setup_chat, connection::MyDbConnection, fatal::Fatal, state::setup_state_synchronization,
    trackmania::ConnectSettings,
};
use tm_server_manager_api_rs::EventRawServerState;
use tokio::{
    signal,
    sync::{Mutex, mpsc},
};

mod chat;
mod config;
mod connection;
mod driver;
mod fatal;
mod methods;
mod state;
mod trackmania;

#[cfg(test)]
mod test;

/// Exposes the associated trackmania server globally.
static TRACKMANIA: OnceLock<TrackmaniaServer> = OnceLock::new();

/// Exposes the SpacetimeDB connection.
static SPACETIME: MyDbConnection = MyDbConnection::new();

/// Exposes the NadeoAPI with server auth.
static NADEO: OnceLock<Mutex<NadeoClient>> = OnceLock::new();

/// Path to the Filesystem of the trackmnia server UserData.
static TRACKMANIA_FILES: OnceLock<String> = OnceLock::new();

static SERVER_METADATA: OnceLock<Mutex<EventRawServerState>> = OnceLock::new();
//static EVENT_CACHE: LazyLock<StdMutex<VecDeque<Event>>> =
//LazyLock::new(|| StdMutex::new(VecDeque::with_capacity(1000)));

use tracing::level_filters::LevelFilter;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _, util::SubscriberInitExt};

pub(crate) fn init_tracing_subscriber() {
    tracing_subscriber::registry()
        .with(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .with_env_var("DEBUG_LOG_LEVEL")
                .from_env_lossy(),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
}

#[tokio::main]
async fn main() -> ExitCode {
    // Loaded before tracing because the .env file may set the log level.
    let dotenv =
        dotenvy::from_path(env!("CARGO_MANIFEST_DIR").to_string() + "/.env").or_else(|dbg_error| {
            dotenvy::dotenv()
                .map(|_| ())
                .map_err(|prod_error| format!("Error Prod: {prod_error}, Error Dbg: {dbg_error}"))
        });

    init_tracing_subscriber();

    if let Err(error) = dotenv {
        tracing::warn!("No .env file was found. {error}")
    }

    let fatal_errors = fatal::channel();

    tokio::select! {
        _ = shutdown_signal() => {
            tracing::info!("Shutting down.");
            ExitCode::SUCCESS
        }
        result = run(fatal_errors) => {
            let Err(fatal) = result;
            tracing::error!("{fatal}");
            fatal.exit_code()
        }
    }
}

/// Sets everything up and then waits for the first fatal error.
async fn run(mut fatal_errors: mpsc::UnboundedReceiver<Fatal>) -> Result<Infallible, Fatal> {
    let tm_server_login = required("TM_MASTERSERVER_LOGIN", "")?;
    let tm_server_password = required("TM_MASTERSERVER_PASSWORD", "")?;
    let tm_account_id = required(
        "TM_ACCOUNT_ID",
        "This will be the account where the server will be available under and can be obtained from e.g. trackmania.io. \
        We hope to make this optional in the future but depend on a change from nadeo on that sooo good luck ^^",
    )?;
    if let Err(error) = Uuid::parse_str(&tm_account_id) {
        return Err(Fatal::Config(format!(
            "TM_ACCOUNT_ID is not a valid account id: {error}"
        )));
    }
    let tm_server_url = required(
        "TM_SERVER_URL",
        "This is needed to connect to the Trackmania server.",
    )?;

    let connect_settings = ConnectSettings {
        superadmin_password: std::env::var("TM_SUPERADMIN_PASSWORD").unwrap_or("SuperAdmin".into()),
        timeout: Duration::from_secs(seconds("TM_CONNECT_TIMEOUT", 120)?),
    };

    let files =
        TRACKMANIA_FILES.get_or_init(|| std::env::var("TM_FILES").unwrap_or("./UserData".into()));

    if !std::fs::exists(files).is_ok_and(|b| b) {
        return Err(Fatal::Config(format!(
            "The TM_FILES variable is set to {files} but the directory does not exist. \
            Consider mounting the correct directory if you are using a docker container."
        )));
    }
    tracing::info!("Successfully detected the trackmania filesystem.");

    if let Err(error) = std::fs::create_dir_all(files.clone() + "/Scripts/Modes/Trackmania") {
        return Err(Fatal::Config(format!(
            "Could not create the scripts directory. Perhaps you are missing permissions? Reason: {error}"
        )));
    }

    {
        //Initialize the NadeoClient
        let nadeo = NadeoClient::builder()
            .with_server_auth(&tm_server_login, &tm_server_password)
            .user_agent("tm-server-bridge")
            .build()
            .await
            .map_err(|error| {
                Fatal::Runtime(format!(
                    "Could not authenticate with the Nadeo API. Check TM_MASTERSERVER_LOGIN and TM_MASTERSERVER_PASSWORD. Reason: {error}"
                ))
            })?;
        _ = NADEO.set(nadeo.into());
    }

    //Connect to the Trackmania server
    let server = trackmania::connect(&tm_server_url, &connect_settings).await?;
    let started_at = trackmania::server_started_at(&server).await;
    _ = TRACKMANIA.set(server);

    if !SPACETIME.connect(false).await {
        return Err(Fatal::Runtime(
            "Could not connect to SpacetimeDB server".into(),
        ));
    };

    driver::setup_driver();
    setup_state_synchronization().await;
    setup_chat().await;

    trackmania::supervise(connect_settings, started_at);

    Err(fatal_errors.recv().await.unwrap_or_else(|| {
        Fatal::Runtime("The channel for fatal errors closed unexpectedly.".into())
    }))
}

/// Reads an environment variable that must be set.
fn required(name: &str, hint: &str) -> Result<String, Fatal> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(Fatal::Config(
            format!("Environment variable {name} must be set. {hint}")
                .trim_end()
                .to_string(),
        )),
    }
}

/// Reads an optional environment variable holding a number of seconds.
fn seconds(name: &str, default: u64) -> Result<u64, Fatal> {
    match std::env::var(name) {
        Ok(value) => value.trim().parse().map_err(|_| {
            Fatal::Config(format!(
                "Environment variable {name} must be a number of seconds, got: {value}"
            ))
        }),
        Err(_) => Ok(default),
    }
}

/// Resolves on Ctrl+C, or on SIGTERM which is what `docker stop` sends.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        match signal::unix::signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                return;
            }
            Err(error) => tracing::error!("Unable to listen for SIGTERM: {error}"),
        }
    }

    if let Err(error) = signal::ctrl_c().await {
        tracing::error!("Unable to listen for shutdown signal: {error}");
        // Never resolve instead of shutting down right away.
        std::future::pending::<()>().await;
    }
}
