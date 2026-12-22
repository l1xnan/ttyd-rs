use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use bytes::Bytes;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::{broadcast, mpsc as tokio_mpsc, watch};

use crate::config::Config;

fn configure_command(command: &mut CommandBuilder, config: &Config, user: Option<&str>) {
    // Fill the login environment before TERM so a value from /etc/environment
    // cannot replace the terminal type the web client expects.
    ensure_login_env(command);
    #[cfg(unix)]
    ensure_login_shell(command);
    if let Some(cwd) = &config.cwd {
        command.cwd(cwd);
    }
    command.env("TERM", &config.terminal_type);
    if let Some(user) = user.filter(|user| !user.is_empty()) {
        command.env("TTYD_USER", user);
    }
}

/// Give the PTY the environment a normal server login would have.
///
/// systemd and container runtimes often start the process without `HOME`,
/// `USER`, `LOGNAME`, or a locale. A shell then expands `$HOME/.atuin/...`
/// to `/.atuin/...`, and profile scripts miss the rest of the login
/// environment. Values already set on the process are left unchanged.
fn ensure_login_env(command: &mut CommandBuilder) {
    #[cfg(unix)]
    {
        ensure_identity(command);
        apply_login_files(command);
        ensure_default_path(command);
        ensure_mail(command);
    }

    // Git Bash and other Unix-like shells on Windows read HOME, while the
    // process environment usually only has USERPROFILE.
    #[cfg(windows)]
    {
        let profile = command
            .get_env("USERPROFILE")
            .filter(|profile| !profile.is_empty())
            .map(|profile| profile.to_os_string());
        if let Some(profile) = profile {
            set_if_empty(command, "HOME", &profile);
        }
    }
}

fn set_if_empty(command: &mut CommandBuilder, key: &str, value: &OsStr) {
    if value.is_empty() {
        return;
    }
    if command
        .get_env(key)
        .is_some_and(|current| !current.is_empty())
    {
        return;
    }
    command.env(key, value);
}

#[cfg(unix)]
struct LoginUser {
    name: String,
    home: OsString,
    shell: OsString,
}

#[cfg(unix)]
fn current_user() -> Option<LoginUser> {
    use nix::unistd::{Uid, User};

    let user = User::from_uid(Uid::current()).ok().flatten()?;
    if user.name.is_empty() {
        return None;
    }
    Some(LoginUser {
        name: user.name,
        home: user.dir.into_os_string(),
        shell: user.shell.into_os_string(),
    })
}

/// `login(1)` sets these from the passwd entry when PAM did not.
#[cfg(unix)]
fn ensure_identity(command: &mut CommandBuilder) {
    let Some(user) = current_user() else {
        return;
    };
    set_if_empty(command, "HOME", &user.home);
    set_if_empty(command, "USER", OsStr::new(&user.name));
    set_if_empty(command, "LOGNAME", OsStr::new(&user.name));
    set_if_empty(command, "SHELL", &user.shell);
}

/// PAM reads these before the shell starts. Apply only keys that are still unset.
#[cfg(unix)]
fn apply_login_files(command: &mut CommandBuilder) {
    for path in [
        "/etc/environment",
        "/etc/locale.conf",
        "/etc/default/locale",
    ] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        apply_environment_text(command, &text);
    }
}

#[cfg(unix)]
fn apply_environment_text(command: &mut CommandBuilder, text: &str) {
    for (key, value) in parse_environment_file(text) {
        set_if_empty(command, &key, OsStr::new(&value));
    }
}

/// Parse the `KEY=VALUE` files PAM and the locale setup use.
#[cfg(unix)]
fn parse_environment_file(text: &str) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !valid_env_key(key) {
            continue;
        }
        let value = unquote_env_value(value.trim());
        if value.is_empty() {
            continue;
        }
        vars.push((key.to_owned(), value));
    }
    vars
}

#[cfg(unix)]
fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

#[cfg(unix)]
fn unquote_env_value(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let quote = bytes[0];
        if (quote == b'"' || quote == b'\'') && bytes[bytes.len() - 1] == quote {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

/// If nothing supplied PATH, use the same default `login(1)` would.
#[cfg(unix)]
fn ensure_default_path(command: &mut CommandBuilder) {
    if command.get_env("PATH").is_some_and(|path| !path.is_empty()) {
        return;
    }
    let root = nix::unistd::Uid::current().is_root();
    let path = std::fs::read_to_string("/etc/login.defs")
        .ok()
        .and_then(|text| login_defs_path(&text, root))
        .unwrap_or_else(|| default_login_path(root).to_owned());
    set_if_empty(command, "PATH", OsStr::new(&path));
}

#[cfg(unix)]
fn login_defs_path(text: &str, root: bool) -> Option<String> {
    let key = if root { "ENV_SUPATH" } else { "ENV_PATH" };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if parts.next() != Some(key) {
            continue;
        }
        let Some(assignment) = parts.next() else {
            continue;
        };
        if let Some(path) = assignment.strip_prefix("PATH=") {
            let path = unquote_env_value(path);
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(unix)]
fn default_login_path(root: bool) -> &'static str {
    if root {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    } else {
        "/usr/local/bin:/usr/bin:/bin:/usr/local/games:/usr/games"
    }
}

#[cfg(unix)]
fn ensure_mail(command: &mut CommandBuilder) {
    if command.get_env("MAIL").is_some_and(|mail| !mail.is_empty()) {
        return;
    }
    let Some(user) = command
        .get_env("USER")
        .and_then(|user| user.to_str())
        .map(str::to_owned)
    else {
        return;
    };
    if user.is_empty() || user.contains('/') || user.contains('\0') {
        return;
    }
    let mail = if Path::new("/var/mail").is_dir() {
        format!("/var/mail/{user}")
    } else if Path::new("/var/spool/mail").is_dir() {
        format!("/var/spool/mail/{user}")
    } else {
        return;
    };
    command.env("MAIL", mail);
}

/// A bare shell is how `ttyd bash` is usually started. SSH execs that shell
/// as a login shell, so `/etc/profile` and `~/.profile` run. Do the same,
/// and leave a command that already has arguments alone.
#[cfg(unix)]
fn ensure_login_shell(command: &mut CommandBuilder) {
    let argv = command.get_argv();
    if argv.len() != 1 {
        return;
    }
    let Some(program) = argv[0].to_str() else {
        return;
    };
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if !matches!(
        name,
        "bash" | "rbash" | "zsh" | "fish" | "ksh" | "mksh" | "csh" | "tcsh"
    ) {
        return;
    }
    command.arg("-l");
}

/// Queued client input messages. A fast or hostile writable client cannot grow this without bound.
pub const INPUT_QUEUE_CAPACITY: usize = 64;

/// Largest `0` payload accepted from one WebSocket frame.
pub const MAX_INPUT_FRAME: usize = 256 * 1024;

/// Default amount of PTY output kept for replay when a client reconnects.
pub const DEFAULT_OUTPUT_BUFFER_LIMIT: usize = 4 * 1024 * 1024;

const EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Running,
    Exited(i32),
}

#[derive(Clone, Debug)]
pub struct OutputFrame {
    pub offset: u64,
    pub data: Bytes,
}

impl OutputFrame {
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.data.len() as u64)
    }
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    Data(OutputFrame),
    Eof,
}

pub enum InputReject {
    Full(Vec<u8>),
    Closed,
}

/// Raw output history kept for reconnecting clients.
struct OutputRing {
    chunks: VecDeque<Bytes>,
    bytes: usize,
    start: u64,
    limit: usize,
}

impl OutputRing {
    fn new(limit: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            bytes: 0,
            start: 0,
            limit: limit.max(1),
        }
    }

    fn end(&self) -> u64 {
        self.start.saturating_add(self.bytes as u64)
    }

    fn push(&mut self, data: Bytes) -> OutputFrame {
        let offset = self.end();
        self.bytes = self.bytes.saturating_add(data.len());
        self.chunks.push_back(data.clone());

        // Keep the buffer bounded, but always retain at least one chunk so a
        // single oversized read can still be replayed.
        while self.bytes > self.limit && self.chunks.len() > 1 {
            let Some(front) = self.chunks.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(front.len());
            self.start = self.start.saturating_add(front.len() as u64);
        }

        OutputFrame { offset, data }
    }

    fn snapshot(&self) -> (Vec<u8>, u64) {
        let mut output = Vec::with_capacity(self.bytes);
        for chunk in &self.chunks {
            output.extend_from_slice(chunk);
        }
        (output, self.end())
    }
}

pub struct PtySession {
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Arc<Mutex<Box<dyn ChildKiller + Send + Sync>>>,
    pid: Option<u32>,
    #[cfg(unix)]
    pgid: Option<i32>,
    pub input_tx: tokio_mpsc::Sender<Vec<u8>>,
    events: broadcast::Sender<SessionEvent>,
    ring: Arc<Mutex<OutputRing>>,
    status: watch::Sender<SessionStatus>,
    exited: Arc<AtomicBool>,
    kill_signal: i32,
}

impl PtySession {
    pub fn spawn(
        config: &Config,
        extra_args: &[String],
        columns: u16,
        rows: u16,
        user: Option<&str>,
    ) -> Result<Self> {
        let mut argv = config.command.clone();
        argv.extend(extra_args.iter().map(OsString::from));

        let columns = if columns == 0 { 80 } else { columns };
        let rows = if rows == 0 { 24 } else { rows };

        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols: columns,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open a PTY")?;

        let mut command = CommandBuilder::new(&argv[0]);
        for arg in &argv[1..] {
            command.arg(arg);
        }
        configure_command(&mut command, config, user);

        let mut child = pair
            .slave
            .spawn_command(command)
            .context("failed to spawn the command")?;
        drop(pair.slave);

        let pid = child.process_id();
        let killer = child.clone_killer();
        #[cfg(unix)]
        let pgid = pair.master.process_group_leader();

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let mut writer = pair
            .master
            .take_writer()
            .context("failed to get PTY writer")?;

        let (input_tx, mut input_rx) = tokio_mpsc::channel::<Vec<u8>>(INPUT_QUEUE_CAPACITY);
        let (events, _) = broadcast::channel::<SessionEvent>(EVENT_CHANNEL_CAPACITY);
        let (status, _) = watch::channel(SessionStatus::Running);
        let ring = Arc::new(Mutex::new(OutputRing::new(config.session_buffer_size)));
        let exited = Arc::new(AtomicBool::new(false));
        let waiter_exited = exited.clone();
        let read_size = config.serv_buf_size.max(1);

        let reader_ring = ring.clone();
        let reader_events = events.clone();
        std::thread::Builder::new()
            .name("ttyd-pty-reader".to_owned())
            .spawn(move || {
                let mut buffer = vec![0u8; read_size];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            let frame = {
                                let mut ring = reader_ring
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                ring.push(Bytes::copy_from_slice(&buffer[..count]))
                            };
                            let _ = reader_events.send(SessionEvent::Data(frame));
                        }
                        Err(error) => {
                            if error.kind() != std::io::ErrorKind::Interrupted {
                                break;
                            }
                        }
                    }
                }
                let _ = reader_events.send(SessionEvent::Eof);
            })
            .context("failed to start PTY reader thread")?;

        std::thread::Builder::new()
            .name("ttyd-pty-writer".to_owned())
            .spawn(move || {
                while let Some(data) = input_rx.blocking_recv() {
                    if writer.write_all(&data).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .context("failed to start PTY writer thread")?;

        let waiter_status = status.clone();
        std::thread::Builder::new()
            .name("ttyd-pty-waiter".to_owned())
            .spawn(move || {
                let code = match child.wait() {
                    Ok(status) => status.exit_code() as i32,
                    Err(_) => -1,
                };
                // Publish the code before `exited` so a reaper that observes
                // `is_exited()` can always read the exit code. `send_replace`
                // also updates the value when no client is subscribed yet.
                waiter_status.send_replace(SessionStatus::Exited(code));
                waiter_exited.store(true, Ordering::SeqCst);
            })
            .context("failed to start PTY wait thread")?;

        Ok(Self {
            master: Mutex::new(pair.master),
            killer: Arc::new(Mutex::new(killer)),
            pid,
            #[cfg(unix)]
            pgid,
            input_tx,
            events,
            ring,
            status,
            exited,
            kill_signal: config.signal,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    pub fn status(&self) -> watch::Receiver<SessionStatus> {
        self.status.subscribe()
    }

    pub fn snapshot(&self) -> (Vec<u8>, u64) {
        self.ring
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Exit code of the child, once it has been reaped.
    pub fn exit_code(&self) -> Option<i32> {
        match *self.status.borrow() {
            SessionStatus::Exited(code) => Some(code),
            SessionStatus::Running => None,
        }
    }

    pub fn try_write(&self, data: Vec<u8>) -> Result<(), InputReject> {
        match self.input_tx.try_send(data) {
            Ok(()) => Ok(()),
            Err(tokio_mpsc::error::TrySendError::Full(data)) => Err(InputReject::Full(data)),
            Err(tokio_mpsc::error::TrySendError::Closed(_)) => Err(InputReject::Closed),
        }
    }

    pub fn resize(&self, columns: u16, rows: u16) {
        if columns == 0 || rows == 0 {
            return;
        }
        let Ok(master) = self.master.lock() else {
            return;
        };
        let _ = master.resize(PtySize {
            rows,
            cols: columns,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    pub fn kill(&self, signal: i32) {
        if self.exited.load(Ordering::SeqCst) {
            return;
        }

        #[cfg(not(unix))]
        let _ = signal;

        #[cfg(unix)]
        {
            let target = self.pgid.or_else(|| self.pid.map(|pid| pid as i32));
            if let Some(target) = target.filter(|target| *target > 0) {
                let signal = if signal > 0 { signal } else { 1 };
                let result = unsafe { libc::kill(-target, signal) };
                if result == 0 {
                    return;
                }
            }
        }

        if let Ok(mut killer) = self.killer.lock() {
            let _ = killer.kill();
        }
    }

    pub fn kill_default(&self) {
        self.kill(self.kill_signal);
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.kill(self.kill_signal);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use portable_pty::CommandBuilder;

    #[cfg(unix)]
    fn idle_command() -> Vec<OsString> {
        if cfg!(windows) {
            vec![
                OsString::from("powershell.exe"),
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from("Start-Sleep -Seconds 30"),
            ]
        } else {
            vec![OsString::from("sleep"), OsString::from("30")]
        }
    }

    #[cfg(unix)]
    fn idle_config() -> Config {
        Config {
            port: 0,
            interface: None,
            socket_owner: None,
            credential: None,
            username: None,
            login_announcement: None,
            auth_header: None,
            uid: None,
            gid: None,
            signal: 15,
            signal_name: "SIGTERM".to_owned(),
            cwd: None,
            endpoints: crate::config::Endpoints::from_base_path(None),
            ping_interval: 0,
            serv_buf_size: 4096,
            session_timeout: 30,
            session_buffer_size: DEFAULT_OUTPUT_BUFFER_LIMIT,
            history_limit: 20,
            ipv6: false,
            ssl: false,
            ssl_cert: None,
            ssl_key: None,
            ssl_ca: None,
            url_arg: false,
            writable: true,
            check_origin: false,
            max_clients: 0,
            once: false,
            exit_no_conn: false,
            browser: false,
            debug_level: 0,
            terminal_type: "xterm-256color".to_owned(),
            index: None,
            prefs_json: "{}".to_owned(),
            command: idle_command(),
            command_string: "sleep".to_owned(),
            http_transfer: false,
            http_transfer_root: None,
            http_transfer_dir: None,
            http_transfer_max_upload: 64 * 1024 * 1024,
            http_transfer_session_quota: 256 * 1024 * 1024,
            http_transfer_follow_cwd: true,
        }
    }

    #[cfg(unix)]
    #[test]
    fn input_queue_rejects_when_the_pty_stops_reading() {
        let config = idle_config();
        let session = PtySession::spawn(&config, &[], 80, 24, None).expect("spawn");
        let mut rejected = false;
        for _ in 0..4_096 {
            match session.try_write(vec![b'a'; 4096]) {
                Ok(()) => {}
                Err(InputReject::Full(_)) => {
                    rejected = true;
                    break;
                }
                Err(InputReject::Closed) => break,
            }
        }
        drop(session);
        assert!(rejected, "bounded input queue did not fill");
    }

    #[cfg(unix)]
    #[test]
    fn configure_command_fills_a_missing_login_environment() {
        let user = super::current_user().expect("passwd user");

        let mut missing = CommandBuilder::new("sh");
        for key in ["HOME", "USER", "LOGNAME", "SHELL", "PATH", "LANG", "MAIL"] {
            missing.env_remove(key);
        }
        super::configure_command(&mut missing, &idle_config(), Some("ada"));
        assert_eq!(missing.get_env("HOME"), Some(user.home.as_os_str()));
        assert_eq!(
            missing.get_env("USER").and_then(|value| value.to_str()),
            Some(user.name.as_str())
        );
        assert_eq!(
            missing.get_env("LOGNAME").and_then(|value| value.to_str()),
            Some(user.name.as_str())
        );
        assert_eq!(missing.get_env("SHELL"), Some(user.shell.as_os_str()));
        let path = missing
            .get_env("PATH")
            .and_then(|value| value.to_str())
            .expect("PATH");
        assert!(
            path.split(':')
                .any(|dir| dir == "/usr/bin" || dir == "/bin"),
            "PATH {path}"
        );
        if std::path::Path::new("/etc/default/locale").is_file()
            || std::path::Path::new("/etc/locale.conf").is_file()
        {
            assert!(missing
                .get_env("LANG")
                .is_some_and(|value| !value.is_empty()));
        }
        if std::path::Path::new("/var/mail").is_dir() {
            assert_eq!(
                missing.get_env("MAIL").and_then(|value| value.to_str()),
                Some(format!("/var/mail/{}", user.name).as_str())
            );
        }
        assert_eq!(
            missing.get_env("TERM").and_then(|value| value.to_str()),
            Some("xterm-256color")
        );
        assert_eq!(
            missing
                .get_env("TTYD_USER")
                .and_then(|value| value.to_str()),
            Some("ada")
        );
        assert_eq!(missing.get_argv(), &[OsString::from("sh")]);

        let mut empty = CommandBuilder::new("sh");
        empty.env("HOME", "");
        empty.env("USER", "");
        super::configure_command(&mut empty, &idle_config(), None);
        assert_eq!(empty.get_env("HOME"), Some(user.home.as_os_str()));
        assert_eq!(
            empty.get_env("USER").and_then(|value| value.to_str()),
            Some(user.name.as_str())
        );
        assert!(empty.get_env("TTYD_USER").is_none());

        let mut explicit = CommandBuilder::new("sh");
        explicit.env("HOME", "/tmp/keep-this-home");
        explicit.env("USER", "keep-this-user");
        explicit.env("LOGNAME", "keep-this-logname");
        explicit.env("PATH", "/tmp/keep-this-path");
        super::configure_command(&mut explicit, &idle_config(), None);
        assert_eq!(
            explicit.get_env("HOME").and_then(|value| value.to_str()),
            Some("/tmp/keep-this-home")
        );
        assert_eq!(
            explicit.get_env("USER").and_then(|value| value.to_str()),
            Some("keep-this-user")
        );
        assert_eq!(
            explicit.get_env("LOGNAME").and_then(|value| value.to_str()),
            Some("keep-this-logname")
        );
        assert_eq!(
            explicit.get_env("PATH").and_then(|value| value.to_str()),
            Some("/tmp/keep-this-path")
        );
    }

    #[cfg(unix)]
    #[test]
    fn environment_file_and_login_defs_parsers() {
        let parsed = super::parse_environment_file(
            "# comment\nPATH=\"/usr/bin:/bin\"\nLANG=C.UTF-8\nexport FOO=bar\n1BAD=no\nEMPTY=\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("LANG".to_owned(), "C.UTF-8".to_owned()),
                ("FOO".to_owned(), "bar".to_owned()),
            ]
        );

        let defs = "ENV_SUPATH\tPATH=/usr/sbin:/usr/bin\nENV_PATH PATH=/usr/bin:/bin\n";
        assert_eq!(
            super::login_defs_path(defs, true).as_deref(),
            Some("/usr/sbin:/usr/bin")
        );
        assert_eq!(
            super::login_defs_path(defs, false).as_deref(),
            Some("/usr/bin:/bin")
        );

        let mut command = CommandBuilder::new("sh");
        command.env("LANG", "keep");
        command.env_remove("FOO");
        super::apply_environment_text(&mut command, "LANG=C\nFOO=bar\n");
        assert_eq!(
            command.get_env("LANG").and_then(|value| value.to_str()),
            Some("keep")
        );
        assert_eq!(
            command.get_env("FOO").and_then(|value| value.to_str()),
            Some("bar")
        );
    }

    #[cfg(unix)]
    #[test]
    fn bare_shell_is_started_as_a_login_shell() {
        let mut bash = CommandBuilder::new("/bin/bash");
        super::configure_command(&mut bash, &idle_config(), None);
        assert_eq!(
            bash.get_argv(),
            &[OsString::from("/bin/bash"), OsString::from("-l")]
        );

        let mut with_args = CommandBuilder::new("bash");
        with_args.arg("-c");
        with_args.arg("true");
        super::configure_command(&mut with_args, &idle_config(), None);
        assert_eq!(
            with_args.get_argv(),
            &[
                OsString::from("bash"),
                OsString::from("-c"),
                OsString::from("true"),
            ]
        );

        let mut program = CommandBuilder::new("htop");
        super::configure_command(&mut program, &idle_config(), None);
        assert_eq!(program.get_argv(), &[OsString::from("htop")]);
    }

    #[cfg(unix)]
    fn collect_output(session: &PtySession) -> Vec<u8> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut last = Vec::new();
        let mut stable_since: Option<std::time::Instant> = None;
        loop {
            let (output, _) = session.snapshot();
            let exited = session.is_exited();
            if output == last {
                if exited {
                    if let Some(since) = stable_since {
                        if since.elapsed() >= std::time::Duration::from_millis(50) {
                            return output;
                        }
                    } else {
                        stable_since = Some(std::time::Instant::now());
                    }
                }
            } else {
                last = output;
                stable_since = None;
            }
            if std::time::Instant::now() > deadline {
                return last;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawned_shell_receives_login_identity() {
        let user = super::current_user().expect("passwd user");
        let expected_home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .unwrap_or_else(|| user.home.clone());
        let expected_user = std::env::var_os("USER")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OsString::from(&user.name));
        let expected_logname = std::env::var_os("LOGNAME")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OsString::from(&user.name));

        let mut config = idle_config();
        config.command = vec![
            OsString::from("sh"),
            OsString::from("-c"),
            OsString::from(r#"printf '%s\n%s\n%s\n' "$HOME" "$USER" "$LOGNAME""#),
        ];
        config.command_string = "sh -c printf".to_owned();
        let session = PtySession::spawn(&config, &[], 80, 24, None).expect("spawn");
        let output = collect_output(&session);
        drop(session);

        let text = String::from_utf8_lossy(&output).replace('\r', "");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![
                expected_home.to_str().expect("HOME"),
                expected_user.to_str().expect("USER"),
                expected_logname.to_str().expect("LOGNAME"),
            ],
            "pty output: {text:?}"
        );
    }
}
