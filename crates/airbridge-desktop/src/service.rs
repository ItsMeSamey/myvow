use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

const UNIT: &str = "vow.service";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(8);
const NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum ServiceState {
    #[default]
    Checking,
    Starting,
    Started,
    Stopping,
    Stopped,
    Failed,
    Unavailable,
}

impl ServiceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Checking => "Checking",
            Self::Starting => "Starting",
            Self::Started => "Started",
            Self::Stopping => "Stopping",
            Self::Stopped => "Stopped",
            Self::Failed => "Failed",
            Self::Unavailable => "Unavailable",
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct ServiceStatus {
    pub state: ServiceState,
    pub enabled: Option<bool>,
    pub busy: bool,
    pub error: Option<String>,
}

impl ServiceStatus {
    pub fn running(&self) -> bool {
        self.state == ServiceState::Started
    }

    pub fn run_label(&self) -> &'static str {
        if self.running() || self.state == ServiceState::Starting {
            "Stop"
        } else {
            "Start"
        }
    }

    pub fn enable_label(&self) -> &'static str {
        if self.enabled == Some(true) {
            "Disable"
        } else {
            "Enable"
        }
    }

    pub fn controls_available(&self) -> bool {
        !self.busy
            && matches!(
                self.state,
                ServiceState::Started | ServiceState::Stopped | ServiceState::Failed
            )
    }

    pub fn enable_control_available(&self) -> bool {
        self.controls_available() && self.enabled.is_some()
    }

    fn unavailable(error: impl ToString) -> Self {
        Self {
            state: ServiceState::Unavailable,
            error: Some(error.to_string()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Start,
    Stop,
    Enable,
    Disable,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Enable => "enable",
            Self::Disable => "disable",
        }
    }

    fn apply(self) -> io::Result<()> {
        systemctl(&[self.verb(), UNIT]).map(|_| ())
    }
}

pub struct ServiceController {
    actions: Sender<Action>,
    updates: Receiver<ServiceUpdate>,
    status: ServiceStatus,
    pending: bool,
    last_known_running: Option<bool>,
}

struct ServiceUpdate {
    status: ServiceStatus,
    completed_action: bool,
}

impl ServiceController {
    pub fn new() -> Self {
        let (actions, receive_actions) = mpsc::channel();
        let (send_updates, updates) = mpsc::channel();
        let status = match thread::Builder::new()
            .name("vow-service-control".into())
            .spawn(move || manage_service(receive_actions, send_updates))
        {
            Ok(_) => ServiceStatus {
                busy: true,
                ..ServiceStatus::default()
            },
            Err(error) => ServiceStatus::unavailable(error),
        };
        Self {
            actions,
            updates,
            status,
            pending: false,
            last_known_running: None,
        }
    }

    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        for update in self.updates.try_iter() {
            if update.completed_action {
                self.pending = false;
            }
            let mut status = update.status;
            // A failed manager query cannot establish that the IPC daemon stopped.
            match status.state {
                ServiceState::Started => self.last_known_running = Some(true),
                ServiceState::Stopping | ServiceState::Stopped | ServiceState::Failed => {
                    self.last_known_running = Some(false);
                }
                ServiceState::Starting => self.last_known_running = None,
                ServiceState::Checking | ServiceState::Unavailable => {}
            }
            status.busy = self.pending;
            changed |= status != self.status;
            self.status = status;
        }
        changed
    }

    pub fn last_known_running(&self) -> Option<bool> {
        self.last_known_running
    }

    pub fn status(&self) -> &ServiceStatus {
        &self.status
    }

    pub fn toggle_running(&mut self) -> bool {
        self.dispatch(if self.status.running() {
            Action::Stop
        } else {
            Action::Start
        })
    }

    pub fn toggle_enabled(&mut self) -> bool {
        let Some(enabled) = self.status.enabled else {
            return false;
        };
        self.dispatch(if enabled {
            Action::Disable
        } else {
            Action::Enable
        })
    }

    fn dispatch(&mut self, action: Action) -> bool {
        if !self.status.controls_available() {
            return false;
        }
        if self.actions.send(action).is_ok() {
            self.pending = true;
            self.status.busy = true;
            self.status.error = None;
        } else {
            self.status = ServiceStatus::unavailable("The service control worker stopped.");
        }
        true
    }
}

fn manage_service(actions: Receiver<Action>, updates: Sender<ServiceUpdate>) {
    let (initial, mut action_error) = match ensure_service() {
        Ok(status) if matches!(status.state, ServiceState::Stopped | ServiceState::Failed) => {
            let error = Action::Start.apply().err().map(|error| error.to_string());
            (status_with_error(error.as_deref()), error)
        }
        Ok(status) => (status, None),
        Err(error) => (ServiceStatus::unavailable(error), None),
    };
    let mut notification = if initial.controls_available() {
        start_notification_helper().ok()
    } else {
        None
    };
    if updates
        .send(ServiceUpdate {
            status: initial,
            completed_action: false,
        })
        .is_err()
    {
        return;
    }

    loop {
        let completed_action = match actions.recv_timeout(POLL_INTERVAL) {
            Ok(action) => {
                action_error = action.apply().err().map(|error| error.to_string());
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if notification
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(None)))
        {
            notification = None;
        }
        let status = status_with_error(action_error.as_deref());
        if updates
            .send(ServiceUpdate {
                status,
                completed_action,
            })
            .is_err()
        {
            break;
        }
    }
}

fn status_with_error(error: Option<&str>) -> ServiceStatus {
    match status() {
        Ok(mut status) => {
            if let Some(error) = error {
                status.error = Some(error.to_owned());
            }
            status
        }
        Err(error) => ServiceStatus::unavailable(error),
    }
}

fn status() -> io::Result<ServiceStatus> {
    let output = invoke_systemctl(&[
        "show",
        "--property=LoadState,ActiveState,UnitFileState",
        UNIT,
    ])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() || stdout.lines().any(|line| line == "LoadState=not-found") {
        parse_status(&stdout)
    } else {
        Err(control_error(&output))
    }
}

fn parse_status(output: &str) -> io::Result<ServiceStatus> {
    let mut load = None;
    let mut active = None;
    let mut enabled = None;
    for (name, value) in output.lines().filter_map(|line| line.split_once('=')) {
        match name {
            "LoadState" => load = Some(value),
            "ActiveState" => active = Some(value),
            "UnitFileState" => {
                enabled = match value {
                    "enabled" | "enabled-runtime" => Some(true),
                    "disabled" | "indirect" => Some(false),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    let state = match load {
        Some("not-found") => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VOW user service is not installed.",
            ));
        }
        Some("masked") => return Ok(ServiceStatus::unavailable("VOW user service is masked.")),
        Some("loaded") => match active {
            Some("active" | "reloading" | "refreshing") => ServiceState::Started,
            Some("activating") => ServiceState::Starting,
            Some("deactivating") => ServiceState::Stopping,
            Some("inactive") => ServiceState::Stopped,
            Some("failed") => ServiceState::Failed,
            _ => {
                return Ok(ServiceStatus::unavailable(
                    "Unknown VOW user service state.",
                ))
            }
        },
        _ => {
            return Ok(ServiceStatus::unavailable(
                "Could not load the VOW user service.",
            ))
        }
    };
    Ok(ServiceStatus {
        state,
        enabled,
        ..ServiceStatus::default()
    })
}

fn ensure_service() -> io::Result<ServiceStatus> {
    match status() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            install_service()?;
            status()
        }
        result => result,
    }
}

pub fn install_service() -> io::Result<()> {
    install_unit(&unit_path()?, &env::current_exe()?)?;
    systemctl(&["daemon-reload"])?;
    Ok(())
}

fn unit_path() -> io::Result<PathBuf> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
        .ok_or_else(|| {
            io::Error::other("Could not locate the systemd user configuration directory.")
        })?;
    Ok(config.join("systemd/user").join(UNIT))
}

fn install_unit(path: &Path, executable: &Path) -> io::Result<()> {
    if path.symlink_metadata().is_ok() {
        return Ok(());
    }
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("Invalid user unit path."))?;
    fs::create_dir_all(directory)?;
    let contents = unit_file(executable)?;
    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let mut temporary = directory.join(format!(".{UNIT}.{}.tmp", std::process::id()));
    let mut file = loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => break file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let suffix = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                temporary = directory.join(format!(".{UNIT}.{}.{suffix}.tmp", std::process::id()));
            }
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        match fs::hard_link(&temporary, path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    })();
    let _ = fs::remove_file(temporary);
    result
}

fn unit_file(executable: &Path) -> io::Result<String> {
    if !executable.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "VOW executable path is relative.",
        ));
    }
    let path = executable.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "The VOW executable path must be UTF-8 for systemd.",
        )
    })?;
    let mut command = String::new();
    for character in path.chars() {
        match character {
            '\\' => command.push_str("\\\\"),
            '"' => command.push_str("\\\""),
            '%' => command.push_str("%%"),
            character if character.is_control() => {
                for byte in character.encode_utf8(&mut [0; 4]).as_bytes() {
                    use std::fmt::Write as _;
                    write!(command, "\\x{byte:02x}").expect("writing to String");
                }
            }
            character => command.push(character),
        }
    }
    Ok(format!(
        "# Installed by VOW. Customize with systemctl --user edit vow.service.\n\
         [Unit]\nDescription=VOW local audio bridge\nAfter=pipewire-pulse.service pulseaudio.service\n\n\
         [Service]\nType=simple\nExecStart=:\"{command}\" --daemon\n\
         Restart=on-failure\nRestartSec=2s\nRuntimeDirectory=vow\nRuntimeDirectoryMode=0700\n\
         UMask=0077\nTimeoutStopSec=5s\n\n\
         [Install]\nWantedBy=default.target\n"
    ))
}

fn invoke_systemctl(arguments: &[&str]) -> io::Result<Output> {
    run_command(
        Command::new("systemctl")
            .args(["--user", "--no-pager"])
            .args(arguments)
            .env("LC_ALL", "C"),
        SYSTEMCTL_TIMEOUT,
    )
    .map_err(|error| io::Error::other(format!("Could not run systemctl --user. {error}")))
}

fn systemctl(arguments: &[&str]) -> io::Result<Output> {
    let output = invoke_systemctl(arguments)?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(control_error(&output))
    }
}

fn control_error(output: &Output) -> io::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr.lines().find(|line| !line.trim().is_empty());
    io::Error::other(reason.unwrap_or("systemctl could not control the VOW user service."))
}

fn run_command(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "The desktop service command timed out.",
                    )
                }));
            }
        }
    }
}

fn start_notification_helper() -> io::Result<Child> {
    Command::new(env::current_exe()?)
        .arg("--service-notify")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

pub fn notify_service() -> io::Result<()> {
    let status = status()?;
    if !status.controls_available() {
        return Ok(());
    }

    let state_action = if status.running() {
        Action::Stop
    } else {
        Action::Start
    };
    let startup_action = status.enabled.map(|enabled| {
        if enabled {
            Action::Disable
        } else {
            Action::Enable
        }
    });
    let mut command = Command::new("notify-send");
    command.args([
        "--app-name=VOW",
        "--icon=audio-headphones",
        "--wait",
        "--expire-time=15000",
        &format!("--action={}={}", state_action.verb(), status.run_label()),
    ]);
    if let Some(action) = startup_action {
        command.arg(format!(
            "--action={}={} at login",
            action.verb(),
            status.enable_label()
        ));
    }
    command.args([
        "VOW daemon",
        &format!(
            "{} · {}",
            status.state.label(),
            match status.enabled {
                Some(true) => "Enabled at login",
                Some(false) => "Disabled at login",
                None => "Startup status unavailable",
            }
        ),
    ]);

    let output = match run_command(&mut command, NOTIFICATION_TIMEOUT) {
        Ok(output) if output.status.success() => output,
        Ok(_) => return Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    };
    let choice = String::from_utf8_lossy(&output.stdout);
    for action in [Some(state_action), startup_action].into_iter().flatten() {
        if choice.trim() == action.verb() {
            action.apply()?;
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_query_failure_keeps_the_last_confirmed_daemon_polling_state() {
        let (send, updates) = mpsc::channel();
        let mut service = ServiceController {
            actions: mpsc::channel().0,
            updates,
            status: ServiceStatus::default(),
            pending: false,
            last_known_running: None,
        };
        let report = |state| {
            send.send(ServiceUpdate {
                status: ServiceStatus {
                    state,
                    ..ServiceStatus::default()
                },
                completed_action: false,
            })
            .unwrap();
        };
        report(ServiceState::Unavailable);
        service.tick();
        assert_eq!(service.last_known_running(), None);

        report(ServiceState::Started);
        report(ServiceState::Unavailable);
        service.tick();
        assert_eq!(service.last_known_running(), Some(true));
        assert_eq!(service.status().state, ServiceState::Unavailable);
        assert!(!service.status().controls_available());

        report(ServiceState::Stopped);
        report(ServiceState::Unavailable);
        service.tick();
        assert_eq!(service.last_known_running(), Some(false));

        report(ServiceState::Starting);
        report(ServiceState::Unavailable);
        service.tick();
        assert_eq!(service.last_known_running(), None);
    }

    #[test]
    fn running_and_enabled_are_independent() {
        let status =
            parse_status("LoadState=loaded\nActiveState=active\nUnitFileState=disabled\n").unwrap();
        assert_eq!(status.state, ServiceState::Started);
        assert_eq!(status.enabled, Some(false));
        assert_eq!(status.run_label(), "Stop");
        assert_eq!(status.enable_label(), "Enable");

        let status =
            parse_status("LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled-runtime\n")
                .unwrap();
        assert_eq!(status.state, ServiceState::Stopped);
        assert_eq!(status.enabled, Some(true));
        assert_eq!(status.run_label(), "Start");
        assert_eq!(status.enable_label(), "Disable");
    }

    #[test]
    fn managed_unit_quotes_paths_and_protects_its_runtime_directory() {
        let unit = unit_file(Path::new("/home/a/VOW % stable/vow")).unwrap();
        assert!(unit.contains("ExecStart=:\"/home/a/VOW %% stable/vow\" --daemon\n"));
        assert!(unit.contains("RuntimeDirectory=vow\nRuntimeDirectoryMode=0700\n"));
        assert!(unit.contains("WantedBy=default.target"));
    }
}
