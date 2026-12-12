//! "Do not disturb" while a video is open (Linux): desktop notifications
//! are held back, then let through again afterwards. There's no standard
//! for it, so the first thing that works is used: your own commands
//! (Preferences), KDE Plasma's notification inhibition, the caelestia
//! shell, swaync, dunst, mako, or GNOME's banner setting. Whatever was
//! already in do-not-disturb mode is left that way afterwards.
//!
//! All switching happens on a single background worker so a backend probe
//! or a user command can never block the GTK main thread. `set()` just
//! sends a request; `release_blocking()` sends "off" and waits for it.

use std::io::{Write, read_to_string};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use crate::config::Settings;

/// How long a backend probe or user command may run before we give up.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

/// How long `release_blocking` waits for the worker to acknowledge "off".
const RELEASE_TIMEOUT: Duration = Duration::from_secs(4);

/// How often to poll a running child.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Delay before retrying a failed off-command once during clean disable.
const DISABLE_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Maximum time to wait for a disarmed watchdog child to exit before killing it.
const WATCHDOG_REAP_TIMEOUT: Duration = Duration::from_millis(500);

const CAELESTIA_OFF: &[&str] = &[
    "qs",
    "-c",
    "caelestia",
    "ipc",
    "call",
    "notifs",
    "disableDnd",
];
const SWAYNC_OFF: &[&str] = &["swaync-client", "--dnd-off"];
const DUNST_OFF: &[&str] = &["dunstctl", "set-paused", "false"];
const MAKO_OFF: &[&str] = &["makoctl", "mode", "-r", "do-not-disturb"];
const GNOME_OFF: &[&str] = &[
    "gsettings",
    "set",
    "org.gnome.desktop.notifications",
    "show-banners",
    "true",
];

/// Detached helper holding the read end of an anonymous stdin pipe so
/// an ungraceful exit (crash, SIGKILL) still restores notifications.
struct Watchdog {
    child: Child,
    pipe: ChildStdin,
}

impl Watchdog {
    fn disarm(mut self) {
        let _ = self.pipe.write_all(b"ok\n");
        let _ = self.pipe.flush();
        drop(self.pipe);
        let start = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {
                    if start.elapsed() >= WATCHDOG_REAP_TIMEOUT {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        return;
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
        }
    }
}

/// How do-not-disturb was turned on, so it can be turned off the same way.
enum Held {
    /// The user's "on" command ran; this is their "off" command.
    Custom(String, Option<Watchdog>),
    /// KDE: inhibited over this D-Bus connection (closing it also ends it).
    Plasma(zbus::Connection, u32),
    Caelestia(Option<Watchdog>),
    Swaync(Option<Watchdog>),
    Dunst(Option<Watchdog>),
    Mako(Option<Watchdog>),
    Gnome(Option<Watchdog>),
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);
static RELEASING: AtomicBool = AtomicBool::new(false);

/// A request for the background worker. `Release` carries a channel the
/// caller waits on to learn when "off" has been applied.
enum Msg {
    Set(bool),
    Release(mpsc::Sender<()>),
    RecoverStale,
}

/// The worker thread, started lazily on the first `set` or
/// `release_blocking` call. It applies requests one at a time, in order,
/// so an "on" followed quickly by an "off" can't run out of order.
static WORKER: OnceLock<mpsc::Sender<Msg>> = OnceLock::new();

fn worker() -> &'static mpsc::Sender<Msg> {
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || loop_worker(rx));
        tx
    })
}

fn loop_worker(rx: mpsc::Receiver<Msg>) {
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Set(on) => apply(on),
            Msg::Release(ack) => {
                apply(false);
                let _ = ack.send(());
            }
            Msg::RecoverStale => recover_stale_at(&lease_path()),
        }
    }
}

/// Checks for a stale lease file from a crashed process and restores
/// notifications if its owner is gone. Non-blocking: runs on the worker.
pub fn recover_stale() {
    let _ = worker().send(Msg::RecoverStale);
}

/// Turns do-not-disturb on (`true`, if Preferences wants it and it isn't
/// already) or back off (`false`). Non-blocking: the work is handed to the
/// background worker and returns at once.
pub fn set(on: bool) {
    let _ = worker().send(Msg::Set(on));
}

/// Turns do-not-disturb off and waits for the worker to acknowledge it,
/// giving up after `RELEASE_TIMEOUT`. Used on app/window close so the
/// desktop isn't left in do-not-disturb mode.
pub fn release_blocking() {
    RELEASING.store(true, Ordering::SeqCst);
    let (ack_tx, ack_rx) = mpsc::channel();
    let _ = worker().send(Msg::Release(ack_tx));
    let _ = ack_rx.recv_timeout(RELEASE_TIMEOUT);
}

/// Applies one request: enable, disable, or nothing if the state is
/// already what was asked for. Keeps the previous backend cache and held
/// state, just on the worker thread instead of the caller's.
fn apply(on: bool) {
    if on && RELEASING.load(Ordering::SeqCst) {
        return;
    }
    let Ok(mut held) = HELD.lock() else { return };
    if on && held.is_none() {
        let settings = Settings::load().unwrap_or_default().playback;
        if settings.do_not_disturb {
            if let Some(state) = enable(&settings.dnd_on_command, &settings.dnd_off_command) {
                if RELEASING.load(Ordering::SeqCst) {
                    if let Err(state) = disable(state) {
                        *held = Some(state);
                    }
                } else {
                    *held = Some(state);
                }
            } else {
                tracing::info!("do not disturb: nothing on this desktop could be switched");
            }
        }
    } else if !on
        && let Some(state) = held.take()
        && let Err(state) = disable(state)
    {
        *held = Some(state);
    }
}

fn enable(on_command: &str, off_command: &str) -> Option<Held> {
    if !on_command.trim().is_empty() {
        if !shell(on_command) {
            return None;
        }
        let watchdog = if off_command.trim().is_empty() {
            None
        } else {
            let path = lease_path();
            write_lease(&path, &format!("custom:{off_command}"));
            spawn_watchdog_shell(&path, off_command)
        };
        return Some(Held::Custom(off_command.to_string(), watchdog));
    }
    // Probing costs a D-Bus wait and several subprocesses, so what this
    // desktop has is looked up once per process (nothing included).
    static BACKEND: OnceLock<Option<Backend>> = OnceLock::new();
    if let Some(backend) = BACKEND.get() {
        return backend.and_then(|backend| attempt(backend).flatten());
    }
    let mut found = None;
    let mut held = None;
    for backend in Backend::ALL {
        if let Some(result) = attempt(backend) {
            found = Some(backend);
            held = result;
            break;
        }
    }
    let _ = BACKEND.set(found);
    held
}

#[derive(Clone, Copy)]
enum Backend {
    Plasma,
    Caelestia,
    Swaync,
    Dunst,
    Mako,
    Gnome,
}

impl Backend {
    /// In the order they're tried.
    const ALL: [Backend; 6] = [
        Backend::Plasma,
        Backend::Caelestia,
        Backend::Swaync,
        Backend::Dunst,
        Backend::Mako,
        Backend::Gnome,
    ];
}

/// `None`: the backend isn't on this desktop. Otherwise whether
/// do-not-disturb was switched on: it isn't when it was on already.
fn attempt(backend: Backend) -> Option<Option<Held>> {
    // Each: is it there, and is do-not-disturb off now? Then switch it on.
    Some(match backend {
        Backend::Plasma => return plasma_inhibit().map(Some),
        Backend::Caelestia => {
            let caelestia = ["qs", "-c", "caelestia", "ipc", "call", "notifs"];
            let enabled = output(&[&caelestia[..], &["isDndEnabled"]].concat())?;
            (enabled.trim() == "false" && run(&[&caelestia[..], &["enableDnd"]].concat()))
                .then(|| Held::Caelestia(arm_builtin("caelestia", CAELESTIA_OFF)))
        }
        Backend::Swaync => {
            let enabled = output(&["swaync-client", "--get-dnd"])?;
            (enabled.trim() == "false" && run(&["swaync-client", "--dnd-on"]))
                .then(|| Held::Swaync(arm_builtin("swaync", SWAYNC_OFF)))
        }
        Backend::Dunst => {
            let paused = output(&["dunstctl", "is-paused"])?;
            (paused.trim() == "false" && run(&["dunstctl", "set-paused", "true"]))
                .then(|| Held::Dunst(arm_builtin("dunst", DUNST_OFF)))
        }
        Backend::Mako => {
            let modes = output(&["makoctl", "mode"])?;
            (!modes.lines().any(|m| m.trim() == "do-not-disturb")
                && run(&["makoctl", "mode", "-a", "do-not-disturb"]))
            .then(|| Held::Mako(arm_builtin("mako", MAKO_OFF)))
        }
        Backend::Gnome => {
            if !std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("GNOME")) {
                return None;
            }
            let key = ["org.gnome.desktop.notifications", "show-banners"];
            let shown = output(&[&["gsettings", "get"][..], &key[..]].concat())?;
            (shown.trim() == "true"
                && run(&[&["gsettings", "set"][..], &key[..], &["false"]].concat()))
            .then(|| Held::Gnome(arm_builtin("gnome", GNOME_OFF)))
        }
    })
}

#[cfg(test)]
fn describe(state: &Held) -> &'static str {
    match state {
        Held::Custom(..) => "custom",
        Held::Plasma(..) => "plasma",
        Held::Caelestia(_) => "caelestia",
        Held::Swaync(_) => "swaync",
        Held::Dunst(_) => "dunst",
        Held::Mako(_) => "mako",
        Held::Gnome(_) => "gnome",
    }
}

fn disable(state: Held) -> Result<(), Held> {
    let finish_cli = |watchdog: Option<Watchdog>| {
        if let Some(w) = watchdog {
            w.disarm();
        }
        let _ = std::fs::remove_file(lease_path());
        Ok(())
    };
    match state {
        Held::Custom(command, watchdog) => {
            if command.trim().is_empty() {
                return Ok(());
            }
            if run_with_retry(|| shell(&command)) {
                finish_cli(watchdog)
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Custom(command, watchdog))
            }
        }
        Held::Plasma(connection, cookie) => {
            let ok = run_with_retry(|| {
                let conn = connection.clone();
                crate::runtime::block_on_timeout(
                    async move {
                        conn.call_method(
                            Some("org.freedesktop.Notifications"),
                            "/org/freedesktop/Notifications",
                            Some("org.freedesktop.Notifications"),
                            "UnInhibit",
                            &cookie,
                        )
                        .await
                        .is_ok()
                    },
                    Duration::from_secs(2),
                )
                .unwrap_or(false)
            });
            if ok {
                Ok(())
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Plasma(connection, cookie))
            }
        }
        Held::Caelestia(w) => {
            if run_with_retry(|| run(CAELESTIA_OFF)) {
                finish_cli(w)
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Caelestia(w))
            }
        }
        Held::Swaync(w) => {
            if run_with_retry(|| run(SWAYNC_OFF)) {
                finish_cli(w)
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Swaync(w))
            }
        }
        Held::Dunst(w) => {
            if run_with_retry(|| run(DUNST_OFF)) {
                finish_cli(w)
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Dunst(w))
            }
        }
        Held::Mako(w) => {
            if run_with_retry(|| run(MAKO_OFF)) {
                finish_cli(w)
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Mako(w))
            }
        }
        Held::Gnome(w) => {
            if run_with_retry(|| run(GNOME_OFF)) {
                finish_cli(w)
            } else {
                tracing::warn!("do not disturb: couldn't turn it back off");
                Err(Held::Gnome(w))
            }
        }
    }
}

fn run_with_retry(mut f: impl FnMut() -> bool) -> bool {
    if f() {
        return true;
    }
    std::thread::sleep(DISABLE_RETRY_DELAY);
    f()
}

fn lease_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("embyclientplus-dnd.lease")
}

fn write_lease(path: &Path, tag: &str) {
    let content = format!("{}\n{}\n", std::process::id(), tag);
    if let Err(e) = std::fs::write(path, content) {
        tracing::warn!(
            "do not disturb: couldn't write lease {}: {e}",
            path.display()
        );
    }
}

fn arm_builtin(tag: &str, off_argv: &[&str]) -> Option<Watchdog> {
    let path = lease_path();
    write_lease(&path, tag);
    spawn_watchdog_argv(&path, off_argv)
}

fn spawn_watchdog_argv(lease: &Path, off_argv: &[&str]) -> Option<Watchdog> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("IFS= read -r line; [ \"$line\" = ok ] && exit 0; rm -f \"$1\"; shift; exec \"$@\"")
        .arg("_")
        .arg(lease)
        .args(off_argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().ok()?;
    let pipe = child.stdin.take()?;
    Some(Watchdog { child, pipe })
}

fn spawn_watchdog_shell(lease: &Path, off_cmd: &str) -> Option<Watchdog> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("IFS= read -r line; [ \"$line\" = ok ] && exit 0; rm -f \"$1\"; eval \"$2\"")
        .arg("_")
        .arg(lease)
        .arg(off_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().ok()?;
    let pipe = child.stdin.take()?;
    Some(Watchdog { child, pipe })
}

fn recover_stale_at(path: &Path) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let Some((pid_line, rest)) = content.split_once('\n') else {
        let _ = std::fs::remove_file(path);
        return;
    };
    let Ok(pid) = pid_line.trim().parse::<u32>() else {
        let _ = std::fs::remove_file(path);
        return;
    };
    if pid == std::process::id() || Path::new(&format!("/proc/{pid}")).exists() {
        return;
    }
    let tag = rest.trim();
    let ok = match tag {
        "caelestia" => run(CAELESTIA_OFF),
        "swaync" => run(SWAYNC_OFF),
        "dunst" => run(DUNST_OFF),
        "mako" => run(MAKO_OFF),
        "gnome" => run(GNOME_OFF),
        _ => match tag.strip_prefix("custom:") {
            Some(cmd) if !cmd.trim().is_empty() => shell(cmd),
            _ => true,
        },
    };
    if !ok {
        tracing::warn!("do not disturb: stale lease recovery failed for {tag}");
    }
    let _ = std::fs::remove_file(path);
}

/// KDE Plasma (and anything else implementing the spec's `Inhibit`):
/// notifications stay held while the returned connection is open.
fn plasma_inhibit() -> Option<Held> {
    crate::runtime::block_on_timeout(
        async {
            let connection = zbus::Connection::session().await.ok()?;
            let hints: std::collections::HashMap<&str, zbus::zvariant::Value> =
                std::collections::HashMap::new();
            let reply = connection
                .call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "Inhibit",
                    &(crate::APP_ID, "Watching a video", hints),
                )
                .await
                .ok()?;
            let cookie: u32 = reply.body().deserialize().ok()?;
            Some(Held::Plasma(connection, cookie))
        },
        std::time::Duration::from_secs(2),
    )
    .flatten()
}

/// Runs a user's command line through the shell; true if it succeeded.
fn shell(command: &str) -> bool {
    run(&["sh", "-c", command])
}

/// Runs `argv`, giving up after `COMMAND_TIMEOUT` if it doesn't answer.
/// Returns true if the command exited successfully.
fn run(argv: &[&str]) -> bool {
    let mut child = match Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if start.elapsed() >= COMMAND_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::info!(
                        "do not disturb: {} didn't answer in {} s",
                        argv[0],
                        COMMAND_TIMEOUT.as_secs()
                    );
                    return false;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(_) => return false,
        }
    }
}

/// The command's output, if it exists and succeeds. Stdout is read on a
/// helper thread so a full pipe can't block the child; the whole probe
/// gives up after `COMMAND_TIMEOUT`.
fn output(argv: &[&str]) -> Option<String> {
    let mut child = match Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return None,
    };
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_to_string(&mut stdout).ok());
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = rx.recv_timeout(COMMAND_TIMEOUT).ok().flatten()?;
                return status.success().then_some(text);
            }
            Ok(None) => {
                if start.elapsed() >= COMMAND_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::info!(
                        "do not disturb: {} didn't answer in {} s",
                        argv[0],
                        COMMAND_TIMEOUT.as_secs()
                    );
                    return None;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_times_out_giving_none() {
        let start = Instant::now();
        let result = output(&["sh", "-c", "sleep 10"]);
        assert!(result.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_returns_stdout() {
        assert_eq!(output(&["sh", "-c", "echo hi"]), Some("hi\n".to_string()));
    }

    #[test]
    fn run_is_false_on_nonzero_exit() {
        assert!(!run(&["sh", "-c", "exit 1"]));
    }

    /// Switches this desktop's do-not-disturb on and back off (not run by
    /// default: it really does): `cargo test dnd -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn switches_this_desktop_on_and_off() {
        let held = super::enable("", "").expect("no do-not-disturb found here");
        println!("switched on: {}", super::describe(&held));
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = super::disable(held);
    }

    fn unique_temp_path(label: &str) -> PathBuf {
        use std::sync::atomic::AtomicU64;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "embyclientplus-test-{}-{}-{label}",
            std::process::id(),
            n
        ))
    }

    #[test]
    fn watchdog_disarm_does_not_trigger_off_command() {
        let lease = unique_temp_path("disarm.lease");
        let marker = unique_temp_path("disarm.marker");
        let _ = std::fs::remove_file(&marker);
        write_lease(&lease, "custom:true");
        let cmd = format!("touch '{}'", marker.display());
        let watchdog = spawn_watchdog_shell(&lease, &cmd).expect("spawn watchdog");
        watchdog.disarm();
        assert!(
            !marker.exists(),
            "disarmed watchdog must not run off command"
        );
        let _ = std::fs::remove_file(&lease);
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn watchdog_drop_triggers_off_command_and_removes_lease() {
        let lease = unique_temp_path("eof.lease");
        let marker = unique_temp_path("eof.marker");
        let _ = std::fs::remove_file(&marker);
        write_lease(&lease, "custom:true");
        let cmd = format!("touch '{}'", marker.display());
        let watchdog = spawn_watchdog_shell(&lease, &cmd).expect("spawn watchdog");
        drop(watchdog);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && (!marker.exists() || lease.exists()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(marker.exists(), "dropped watchdog must run off command");
        assert!(!lease.exists(), "dropped watchdog must remove lease file");
        let _ = std::fs::remove_file(&lease);
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn recover_stale_at_runs_for_dead_pid_and_skips_live_pid() {
        let dead_lease = unique_temp_path("dead.lease");
        let dead_marker = unique_temp_path("dead.marker");
        let _ = std::fs::remove_file(&dead_marker);
        std::fs::write(
            &dead_lease,
            format!("999999999\ncustom:touch '{}'\n", dead_marker.display()),
        )
        .expect("write dead lease");
        recover_stale_at(&dead_lease);
        assert!(dead_marker.exists(), "dead PID lease must trigger recovery");
        assert!(!dead_lease.exists(), "dead PID lease must be removed");
        let _ = std::fs::remove_file(&dead_marker);

        let live_lease = unique_temp_path("live.lease");
        let live_marker = unique_temp_path("live.marker");
        let _ = std::fs::remove_file(&live_marker);
        std::fs::write(
            &live_lease,
            format!(
                "{}\ncustom:touch '{}'\n",
                std::process::id(),
                live_marker.display()
            ),
        )
        .expect("write live lease");
        recover_stale_at(&live_lease);
        assert!(
            !live_marker.exists(),
            "live PID lease must not trigger recovery"
        );
        assert!(live_lease.exists(), "live PID lease must remain");
        let _ = std::fs::remove_file(&live_lease);
    }

    #[test]
    fn disable_failure_returns_err_with_held_state() {
        let state = Held::Custom("false".to_string(), None);
        assert!(disable(state).is_err());
    }
}
