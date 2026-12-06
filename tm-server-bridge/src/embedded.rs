//! Embedded mode: the bridge starts the Trackmania server itself and keeps it running.
//!
//! Used by the all in one image, where both live in one container. The bridge writes the
//! server's `dedicated_cfg.txt`, starts the server, forwards its output into the log and
//! restarts it when it crashes or stops answering. The connection to the server is restored
//! by [`crate::trackmania::supervise`] like for an external server.

use std::{
    collections::VecDeque,
    io::Read,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::{Notify, oneshot, watch},
    time::{Instant, sleep, timeout},
};

use crate::{
    TRACKMANIA,
    fatal::{self, Fatal},
};

/// Lines of server output kept to explain a crash.
const OUTPUT_TAIL: usize = 50;
/// How long the server gets to exit on its own when the container stops.
const STOP_GRACE: Duration = Duration::from_secs(3);

const WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(10);
/// Unanswered status calls in a row after which the server counts as hung.
const WATCHDOG_STRIKES: u32 = 3;

const DEDICATED_CFG: &str = "dedicated_cfg.txt";
const MATCH_SETTINGS: &str = "MatchSettings/manager.txt";

/// Whether the bridge connects to a server running elsewhere or runs its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    External,
    Embedded,
}

impl Mode {
    pub fn from_env() -> Result<Mode, Fatal> {
        Mode::from_env_value(std::env::var("TM_SERVER_MODE").ok().as_deref())
    }

    fn from_env_value(value: Option<&str>) -> Result<Mode, Fatal> {
        match value {
            None | Some("") | Some("external") => Ok(Mode::External),
            Some("embedded") => Ok(Mode::Embedded),
            Some(other) => Err(Fatal::Config(format!(
                "TM_SERVER_MODE must be `external` or `embedded`, got: {other}"
            ))),
        }
    }
}

/// Everything the embedded server is started with.
pub struct Settings {
    /// Folder of the server installation, holding `TrackmaniaServer` and `Packs`.
    pub server_dir: PathBuf,
    /// The UserData folder the server and the bridge share.
    pub user_data: PathBuf,
    pub login: String,
    pub password: String,
    pub superadmin_password: String,
    pub server_name: String,
    pub server_port: u16,
    pub xmlrpc_port: u16,
    pub force_ip_address: String,
}

impl Settings {
    pub fn xmlrpc_url(&self) -> String {
        format!("127.0.0.1:{}", self.xmlrpc_port)
    }
}

/// Writes the server configuration and starts the server. Restarts it whenever it exits.
pub fn start(settings: Settings) -> Result<(), Fatal> {
    seed_user_data(&settings)?;
    write_dedicated_cfg(&settings)?;

    let control = CONTROL.get_or_init(Control::new);
    tokio::spawn(run(settings, RestartPolicy::DEFAULT, control));
    Ok(())
}

/// Starts checking that the server still answers. Call once the connection is set up.
pub fn start_watchdog() {
    if let Some(control) = CONTROL.get() {
        tokio::spawn(watchdog(control));
    }
}

/// Stops the server before the bridge exits. Gives it a moment to exit on its own first,
/// because `tini -g` already passed it the signal that stops the container.
pub async fn stop() {
    let Some(control) = CONTROL.get() else {
        return;
    };
    let (done, stopped) = oneshot::channel();
    if control.stop.send(Some(done)).is_err() {
        return;
    }
    _ = timeout(STOP_GRACE + Duration::from_secs(2), stopped).await;
}

/// When to restart a crashed server and when to give up.
#[derive(Debug, Clone, Copy)]
struct RestartPolicy {
    /// More crashes than this within `window` end the bridge instead of restarting again.
    max_crashes: usize,
    window: Duration,
    /// Wait before the first restart in the window, doubling with every further crash.
    first_backoff: Duration,
    max_backoff: Duration,
}

impl RestartPolicy {
    const DEFAULT: RestartPolicy = RestartPolicy {
        max_crashes: 5,
        window: Duration::from_secs(10 * 60),
        first_backoff: Duration::from_secs(1),
        max_backoff: Duration::from_secs(60),
    };

    fn backoff(&self, recent_crashes: usize) -> Duration {
        let exponent = recent_crashes.saturating_sub(1).min(16) as u32;
        self.first_backoff
            .saturating_mul(1 << exponent)
            .min(self.max_backoff)
    }
}

struct Control {
    /// Set once when the bridge shuts down, with where to report that the server stopped.
    stop: watch::Sender<Option<oneshot::Sender<()>>>,
    /// Asks the supervisor to kill a hung server.
    kill: Notify,
}

impl Control {
    fn new() -> Control {
        Control {
            stop: watch::Sender::new(None),
            kill: Notify::new(),
        }
    }
}

static CONTROL: OnceLock<Control> = OnceLock::new();

/// Starts the server and restarts it until the bridge shuts down or it crashes too often.
async fn run(settings: Settings, policy: RestartPolicy, control: &'static Control) {
    let mut stop = control.stop.subscribe();
    let mut crashes = CrashHistory::default();
    let tail = Arc::new(Mutex::new(VecDeque::with_capacity(OUTPUT_TAIL)));

    loop {
        let mut child = match spawn(&settings, &tail) {
            Ok(child) => child,
            Err(error) => {
                fatal::report(Fatal::Config(format!(
                    "Could not start the Trackmania server at {}: {error}",
                    settings.server_dir.display()
                )));
                return;
            }
        };
        let started = Instant::now();

        let status = tokio::select! {
            status = child.wait() => status,
            _ = control.kill.notified() => {
                tracing::error!("The Trackmania server stopped answering. Killing it.");
                _ = child.start_kill();
                child.wait().await
            }
            _ = stop.changed() => {
                if timeout(STOP_GRACE, child.wait()).await.is_err() {
                    _ = child.start_kill();
                    _ = child.wait().await;
                }
                tracing::info!("Stopped the Trackmania server.");
                if let Some(done) = control.stop.send_replace(None) {
                    _ = done.send(());
                }
                return;
            }
        };

        let output = tail
            .lock()
            .map(|lines| Vec::from(lines.clone()).join("\n"))
            .unwrap_or_default();
        tracing::error!(
            "The Trackmania server exited after {}s ({}). Its last output:\n{output}",
            started.elapsed().as_secs(),
            describe(status)
        );

        let now = Instant::now();
        let recent = crashes.record(now, policy.window);
        if recent > policy.max_crashes {
            fatal::report(Fatal::Runtime(format!(
                "The Trackmania server crashed {recent} times within {}s. Giving up. Its last output:\n{output}",
                policy.window.as_secs()
            )));
            return;
        }

        let wait = policy.backoff(recent);
        tracing::warn!(
            "Restarting the Trackmania server in {:.1}s (crash {recent}, at most {} within {}s).",
            wait.as_secs_f32(),
            policy.max_crashes,
            policy.window.as_secs()
        );
        tokio::select! {
            _ = sleep(wait) => {}
            _ = stop.changed() => {
                if let Some(done) = control.stop.send_replace(None) {
                    _ = done.send(());
                }
                return;
            }
        }
    }
}

fn spawn(settings: &Settings, tail: &Arc<Mutex<VecDeque<String>>>) -> std::io::Result<Child> {
    let mut child = Command::new(settings.server_dir.join("TrackmaniaServer"))
        .args([
            "/nodaemon".to_string(),
            format!("/dedicated_cfg={DEDICATED_CFG}"),
            format!("/game_settings={MATCH_SETTINGS}"),
        ])
        .current_dir(&settings.server_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    tracing::info!("Started the Trackmania server (pid {:?}).", child.id());

    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(forward_output(stdout, tail.clone()));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(forward_output(stderr, tail.clone()));
    }
    Ok(child)
}

/// Logs every line the server prints and keeps the last few to explain a crash.
async fn forward_output(output: impl AsyncRead + Unpin, tail: Arc<Mutex<VecDeque<String>>>) {
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::info!(target: "tm_server", "{line}");
        if let Ok(mut tail) = tail.lock() {
            if tail.len() == OUTPUT_TAIL {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    }
}

/// Kills the server when it keeps the connection open but stops answering.
async fn watchdog(control: &'static Control) {
    let server = TRACKMANIA.wait();
    let mut strikes = 0;
    loop {
        sleep(WATCHDOG_INTERVAL).await;
        if !server.is_connected() {
            // Reconnecting is handled elsewhere and has its own timeout.
            strikes = 0;
            continue;
        }
        let answered = timeout(
            WATCHDOG_TIMEOUT,
            server.call::<_, dxr::Value>("GetStatus", ()),
        )
        .await
        .is_ok();
        strikes = if answered { 0 } else { strikes + 1 };
        if strikes >= WATCHDOG_STRIKES {
            strikes = 0;
            control.kill.notify_one();
        }
    }
}

fn describe(status: std::io::Result<ExitStatus>) -> String {
    let status = match status {
        Ok(status) => status,
        Err(error) => return format!("could not read its exit status: {error}"),
    };
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let name = match signal {
                6 => " (SIGABRT)",
                9 => " (SIGKILL, e.g. out of memory)",
                11 => " (SIGSEGV)",
                15 => " (SIGTERM)",
                _ => "",
            };
            return format!("killed by signal {signal}{name}");
        }
    }
    status.to_string()
}

/// When the server crashed recently.
#[derive(Default)]
struct CrashHistory {
    at: VecDeque<Instant>,
}

impl CrashHistory {
    /// Records a crash and returns how many happened within the window, this one included.
    fn record(&mut self, now: Instant, window: Duration) -> usize {
        while self
            .at
            .front()
            .is_some_and(|&at| now.duration_since(at) > window)
        {
            self.at.pop_front();
        }
        self.at.push_back(now);
        self.at.len()
    }
}

/// Copies what the image ships in UserData into the mounted folder where it is missing.
/// A named volume gets these files from the image anyway, a bind mount starts empty.
fn seed_user_data(settings: &Settings) -> Result<(), Fatal> {
    let defaults = settings.server_dir.join("UserData.default");
    if defaults.is_dir() {
        copy_missing(&defaults, &settings.user_data).map_err(|error| {
            Fatal::Config(format!(
                "Could not fill {} with the server defaults. Is it writable? Reason: {error}",
                settings.user_data.display()
            ))
        })?;
    }

    // The server needs match settings to boot. The manager replaces them with its own.
    let match_settings = settings.user_data.join("Maps").join(MATCH_SETTINGS);
    let example = settings.user_data.join("Maps/MatchSettings/example.txt");
    if !match_settings.exists() && example.exists() {
        std::fs::copy(&example, &match_settings).map_err(|error| {
            Fatal::Config(format!(
                "Could not create {}: {error}",
                match_settings.display()
            ))
        })?;
    }
    Ok(())
}

fn copy_missing(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_missing(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Writes `dedicated_cfg.txt` from the default the server ships, on every start, so the
/// environment is the only place to configure the server.
fn write_dedicated_cfg(settings: &Settings) -> Result<(), Fatal> {
    let config_dir = settings.user_data.join("Config");
    let template_path = config_dir.join("dedicated_cfg.default.txt");
    let template = std::fs::read_to_string(&template_path).map_err(|error| {
        Fatal::Config(format!(
            "Could not read the server's default config {}: {error}",
            template_path.display()
        ))
    })?;

    let config = dedicated_cfg(&template, settings).map_err(|error| {
        Fatal::Config(format!(
            "The server's default config {} has an unexpected layout: {error}",
            template_path.display()
        ))
    })?;

    std::fs::write(config_dir.join(DEDICATED_CFG), config)
        .map_err(|error| Fatal::Config(format!("Could not write the server config: {error}")))
}

/// Fills in the default config. The Admin and User levels get random passwords because
/// only the bridge talks to XML-RPC, which stays on localhost.
fn dedicated_cfg(template: &str, settings: &Settings) -> Result<String, String> {
    let mut xml = template.to_string();
    set_level_password(&mut xml, "SuperAdmin", &settings.superadmin_password)?;
    set_level_password(&mut xml, "Admin", &random_password())?;
    set_level_password(&mut xml, "User", &random_password())?;

    let values: [(&[&str], String); 8] = [
        (&["masterserver_account", "login"], settings.login.clone()),
        (
            &["masterserver_account", "password"],
            settings.password.clone(),
        ),
        (&["server_options", "name"], settings.server_name.clone()),
        (
            &["system_config", "server_port"],
            settings.server_port.to_string(),
        ),
        (
            &["system_config", "xmlrpc_port"],
            settings.xmlrpc_port.to_string(),
        ),
        (&["system_config", "xmlrpc_allowremote"], "False".into()),
        (
            &["system_config", "force_ip_address"],
            settings.force_ip_address.clone(),
        ),
        (&["system_config", "bind_ip_address"], String::new()),
    ];
    for (path, value) in values {
        set_element(&mut xml, path, &value)?;
    }
    Ok(xml)
}

/// Replaces the text of the element at `path`, e.g. `["system_config", "server_port"]`.
fn set_element(xml: &mut String, path: &[&str], value: &str) -> Result<(), String> {
    let mut from = 0;
    let mut until = xml.len();
    for tag in path {
        let (start, end) = element_content(&xml[from..until], tag)
            .ok_or_else(|| format!("no <{}>", path.join("><")))?;
        until = from + end;
        from += start;
    }
    xml.replace_range(from..until, &escape(value));
    Ok(())
}

/// Sets the password of an authorization level, found by its name.
fn set_level_password(xml: &mut String, level: &str, password: &str) -> Result<(), String> {
    let name = format!("<name>{level}</name>");
    let (levels_start, levels_end) =
        element_content(xml, "authorization_levels").ok_or("no <authorization_levels>")?;
    let at = xml[levels_start..levels_end]
        .find(&name)
        .ok_or_else(|| format!("no authorization level {level}"))?
        + levels_start
        + name.len();
    let level_end = xml[at..levels_end]
        .find("</level>")
        .ok_or_else(|| format!("authorization level {level} is not closed"))?
        + at;
    let (start, end) = element_content(&xml[at..level_end], "password")
        .ok_or_else(|| format!("authorization level {level} has no <password>"))?;
    xml.replace_range(at + start..at + end, &escape(password));
    Ok(())
}

/// Byte range of the text between `<tag>` and `</tag>`, for the first such element.
fn element_content(xml: &str, tag: &str) -> Option<(usize, usize)> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some((start, end))
}

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// 32 hex characters from the system's random source.
pub fn random_password() -> String {
    let mut bytes = [0u8; 16];
    if let Err(error) =
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes))
    {
        // Still unique per start, and XML-RPC is only reachable from inside the container.
        tracing::warn!("Could not read /dev/urandom ({error}), using a time based password.");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes = (nanos ^ u128::from(std::process::id()) << 64).to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\" ?>
<dedicated>
	<authorization_levels>
		<level>
			<name>SuperAdmin</name>
			<password>SuperAdmin</password>
		</level>
		<level>
			<name>Admin</name>
			<password>Admin</password>
		</level>
		<level>
			<name>User</name>
			<password>User</password>
		</level>
	</authorization_levels>
	<masterserver_account>
		<login></login>
		<password></password>
	</masterserver_account>
	<server_options>
		<name></name>
		<password></password>
	</server_options>
	<system_config>
		<force_ip_address></force_ip_address>
		<server_port>2350</server_port>
		<bind_ip_address></bind_ip_address>
		<xmlrpc_port>5000</xmlrpc_port>
		<xmlrpc_allowremote>True</xmlrpc_allowremote>			<!-- comment -->
	</system_config>
</dedicated>
";

    fn settings() -> Settings {
        Settings {
            server_dir: "/server".into(),
            user_data: "/server/UserData".into(),
            login: "my_login".into(),
            password: "pa<ss>&\"word".into(),
            superadmin_password: "secret".into(),
            server_name: "Cup Server".into(),
            server_port: 2351,
            xmlrpc_port: 5001,
            force_ip_address: String::new(),
        }
    }

    fn content<'a>(xml: &'a str, path: &[&str]) -> &'a str {
        let mut slice = xml;
        for tag in path {
            let (start, end) = element_content(slice, tag).unwrap();
            slice = &slice[start..end];
        }
        slice
    }

    fn level_password<'a>(xml: &'a str, level: &str) -> &'a str {
        let at = xml.find(&format!("<name>{level}</name>")).unwrap();
        content(&xml[at..], &["password"])
    }

    #[test]
    fn fills_in_the_settings() {
        let xml = dedicated_cfg(TEMPLATE, &settings()).unwrap();
        assert_eq!(
            content(&xml, &["masterserver_account", "login"]),
            "my_login"
        );
        assert_eq!(content(&xml, &["server_options", "name"]), "Cup Server");
        assert_eq!(content(&xml, &["system_config", "server_port"]), "2351");
        assert_eq!(content(&xml, &["system_config", "xmlrpc_port"]), "5001");
        assert_eq!(
            content(&xml, &["system_config", "xmlrpc_allowremote"]),
            "False"
        );
        // The player password is a different element with the same name and stays empty.
        assert_eq!(content(&xml, &["server_options", "password"]), "");
        // Comments and the byte order mark survive.
        assert!(xml.starts_with('\u{feff}'));
        assert!(xml.contains("<!-- comment -->"));
    }

    #[test]
    fn escapes_values() {
        let xml = dedicated_cfg(TEMPLATE, &settings()).unwrap();
        assert_eq!(
            content(&xml, &["masterserver_account", "password"]),
            "pa&lt;ss&gt;&amp;&quot;word"
        );
    }

    #[test]
    fn replaces_every_default_password() {
        let xml = dedicated_cfg(TEMPLATE, &settings()).unwrap();
        assert_eq!(level_password(&xml, "SuperAdmin"), "secret");
        let admin = level_password(&xml, "Admin");
        let user = level_password(&xml, "User");
        for password in [admin, user] {
            assert_eq!(password.len(), 32);
            assert!(password.chars().all(|c| c.is_ascii_hexdigit()));
        }
        assert_ne!(admin, user);
    }

    #[test]
    fn rewriting_an_existing_config_is_stable() {
        let once = dedicated_cfg(TEMPLATE, &settings()).unwrap();
        let twice = dedicated_cfg(&once, &settings()).unwrap();
        assert_eq!(
            content(&once, &["masterserver_account", "password"]),
            content(&twice, &["masterserver_account", "password"])
        );
        assert_eq!(level_password(&twice, "SuperAdmin"), "secret");
    }

    #[test]
    fn reports_a_missing_element() {
        let template = TEMPLATE.replace("<xmlrpc_port>5000</xmlrpc_port>", "");
        let error = dedicated_cfg(&template, &settings()).unwrap_err();
        assert!(error.contains("system_config><xmlrpc_port"), "{error}");
    }

    #[test]
    fn crashes_outside_the_window_are_forgotten() {
        let window = RestartPolicy::DEFAULT.window;
        let start = Instant::now();
        let mut history = CrashHistory::default();
        assert_eq!(history.record(start, window), 1);
        assert_eq!(history.record(start + Duration::from_secs(60), window), 2);
        assert_eq!(history.record(start + Duration::from_secs(120), window), 3);
        // The first crash is now more than ten minutes ago.
        assert_eq!(
            history.record(start + window + Duration::from_secs(1), window),
            3
        );
    }

    #[test]
    fn restart_backoff_doubles_up_to_a_minute() {
        let waits: Vec<_> = (1..=8)
            .map(|n| RestartPolicy::DEFAULT.backoff(n).as_secs())
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    /// A stand-in for the server: a shell script in a temporary server folder.
    fn fake_server(script: &str) -> (tempdir::Dir, Settings) {
        let dir = tempdir::Dir::new();
        let path = dir.0.join("TrackmaniaServer");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = Settings {
            server_dir: dir.0.clone(),
            user_data: dir.0.join("UserData"),
            ..settings()
        };
        (dir, settings)
    }

    fn fast_policy() -> RestartPolicy {
        RestartPolicy {
            max_crashes: 3,
            window: Duration::from_secs(60),
            first_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(40),
        }
    }

    fn control() -> &'static Control {
        Box::leak(Box::new(Control::new()))
    }

    #[tokio::test]
    async fn a_crash_loop_ends_the_bridge_with_the_server_output() {
        let mut fatal_errors = fatal::channel();
        let (dir, settings) = fake_server(
            "echo started >> \"$0.starts\"; echo 'Loading map'; echo 'boom' >&2; exit 3",
        );
        timeout(
            Duration::from_secs(10),
            run(settings, fast_policy(), control()),
        )
        .await
        .expect("the supervisor gives up instead of restarting forever");

        let starts = std::fs::read_to_string(dir.0.join("TrackmaniaServer.starts")).unwrap();
        // Three crashes are tolerated, the fourth ends it.
        assert_eq!(starts.lines().count(), 4);
        let Some(Fatal::Runtime(message)) = fatal_errors.try_recv().ok() else {
            panic!("expected a runtime error to be reported");
        };
        assert!(message.contains("crashed 4 times"), "{message}");
        assert!(message.contains("boom"), "{message}");
    }

    #[tokio::test]
    async fn stopping_ends_a_running_server_without_a_restart() {
        let (dir, settings) = fake_server("echo started >> \"$0.starts\"; exec sleep 60");
        let control = control();
        let supervisor = tokio::spawn(run(settings, fast_policy(), control));
        sleep(Duration::from_millis(300)).await;

        let (done, stopped) = oneshot::channel();
        control.stop.send(Some(done)).unwrap();
        timeout(STOP_GRACE + Duration::from_secs(2), stopped)
            .await
            .expect("the server is stopped within the grace period")
            .unwrap();
        supervisor.await.unwrap();

        let starts = std::fs::read_to_string(dir.0.join("TrackmaniaServer.starts")).unwrap();
        assert_eq!(starts.lines().count(), 1);
    }

    #[tokio::test]
    async fn a_hung_server_is_killed_and_restarted() {
        let (dir, settings) = fake_server("echo started >> \"$0.starts\"; exec sleep 60");
        let control = control();
        let supervisor = tokio::spawn(run(settings, fast_policy(), control));
        sleep(Duration::from_millis(300)).await;

        control.kill.notify_one();
        sleep(Duration::from_millis(500)).await;

        let starts = std::fs::read_to_string(dir.0.join("TrackmaniaServer.starts")).unwrap();
        assert_eq!(starts.lines().count(), 2);
        supervisor.abort();
    }

    /// A temporary folder removed when dropped.
    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);

        impl Dir {
            pub fn new() -> Dir {
                static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("tm-bridge-embedded-{}-{n}", std::process::id()));
                std::fs::create_dir_all(&path).unwrap();
                Dir(path)
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn mode_defaults_to_external() {
        // Only the parser: reading the real environment would race with other tests.
        assert!(matches!(Mode::from_env_value(None), Ok(Mode::External)));
        assert!(matches!(
            Mode::from_env_value(Some("embedded")),
            Ok(Mode::Embedded)
        ));
        assert!(Mode::from_env_value(Some("Embedded")).is_err());
    }
}
