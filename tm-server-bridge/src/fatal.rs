use std::{fmt, process::ExitCode, sync::OnceLock};

use tokio::sync::mpsc;

/// An error the bridge cannot recover from. Ends the process with a non-zero exit code.
#[derive(Debug)]
pub enum Fatal {
    /// The environment or mounted files are set up wrong, so restarting does not help. Exits with 2.
    Config(String),
    /// Something failed while running, e.g. a lost connection could not be restored. Exits with 1.
    Runtime(String),
}

impl Fatal {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Fatal::Config(_) => ExitCode::from(2),
            Fatal::Runtime(_) => ExitCode::from(1),
        }
    }
}

impl fmt::Display for Fatal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fatal::Config(message) => write!(f, "Configuration error: {message}"),
            Fatal::Runtime(message) => f.write_str(message),
        }
    }
}

static REPORTER: OnceLock<mpsc::UnboundedSender<Fatal>> = OnceLock::new();

/// Creates the channel background tasks report fatal errors to. Called once at startup.
pub fn channel() -> mpsc::UnboundedReceiver<Fatal> {
    let (sender, receiver) = mpsc::unbounded_channel();
    _ = REPORTER.set(sender);
    receiver
}

/// Ends the bridge from a background task.
pub fn report(fatal: Fatal) {
    match REPORTER.get() {
        Some(reporter) => _ = reporter.send(fatal),
        None => {
            tracing::error!("{fatal}");
            std::process::exit(1);
        }
    }
}
