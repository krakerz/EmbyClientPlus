//! Whether SVP is installed and SVP Manager is running, so the player can
//! say why interpolation isn't happening instead of silently not doing it.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use crate::config::Settings;

/// Where SVP's installer puts it unless told otherwise.
#[cfg(target_os = "linux")]
pub fn default_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.home_dir().join("SVP4"))
}

/// The 64-bit installer uses Program Files; older ones used Program
/// Files (x86).
#[cfg(windows)]
pub fn default_dir() -> Option<PathBuf> {
    let candidates = [
        ("ProgramFiles", r"C:\Program Files"),
        ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
    ]
    .map(|(var, fallback)| {
        PathBuf::from(std::env::var_os(var).unwrap_or_else(|| fallback.into())).join("SVP 4")
    });
    candidates
        .iter()
        .find(|dir| is_install(dir))
        .or(candidates.first())
        .cloned()
}

#[cfg(target_os = "macos")]
pub fn default_dir() -> Option<PathBuf> {
    Some(PathBuf::from("/Applications/SVP 4 Mac.app"))
}

/// How the default folder reads in Preferences.
pub fn default_dir_label() -> &'static str {
    if cfg!(windows) {
        r"C:\Program Files\SVP 4"
    } else if cfg!(target_os = "macos") {
        "/Applications/SVP 4 Mac.app"
    } else {
        "~/SVP4"
    }
}

/// The configured SVP folder (Preferences), else `$SVP_DIR`, else the
/// usual one.
pub fn install_dir() -> Option<PathBuf> {
    let configured = Settings::load().unwrap_or_default().frame_gen.svp_dir;
    if !configured.trim().is_empty() {
        return Some(PathBuf::from(configured.trim()));
    }
    std::env::var_os("SVP_DIR")
        .map(PathBuf::from)
        .or_else(default_dir)
}

/// SVP Manager's executable inside an install folder.
fn manager_path(dir: &std::path::Path) -> PathBuf {
    if cfg!(windows) {
        dir.join("SVPManager.exe")
    } else if cfg!(target_os = "macos") {
        // The bundle itself, or (since Finder's folder picker can't choose
        // inside an app) the folder holding it, e.g. /Applications.
        let bundle = if dir.extension().is_some_and(|ext| ext == "app") {
            dir.to_path_buf()
        } else {
            dir.join("SVP 4 Mac.app")
        };
        bundle.join("Contents/MacOS/SVPManager")
    } else {
        dir.join("SVPManager")
    }
}

/// Whether `dir` looks like an SVP install.
pub fn is_install(dir: &std::path::Path) -> bool {
    manager_path(dir).exists()
}

pub fn installed() -> bool {
    install_dir().is_some_and(|dir| is_install(&dir))
}

/// Scans /proc for the SVPManager process (its `comm` is exactly that).
/// A zombie (crashed, not yet reaped) is gone for our purposes.
#[cfg(target_os = "linux")]
pub fn manager_running() -> bool {
    manager_pid().is_some()
}

/// Pid of the live SVPManager process, if any.
#[cfg(target_os = "linux")]
pub fn manager_pid() -> Option<u32> {
    let entries = std::fs::read_dir("/proc").ok()?;
    entries.filter_map(Result::ok).find_map(|entry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let dir = entry.path();
        let comm = std::fs::read_to_string(dir.join("comm")).ok()?;
        if !is_manager(&comm) {
            return None;
        }
        let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
        (proc_state(&stat) != Some('Z')).then_some(pid)
    })
}

/// The state letter of a `/proc/<pid>/stat` line (`Z` = zombie). The comm
/// field can hold spaces and parentheses, so the last `)` ends it.
#[cfg(any(target_os = "linux", test))]
fn proc_state(stat: &str) -> Option<char> {
    stat[stat.rfind(')')? + 1..].trim_start().chars().next()
}

/// Looks through the running processes for SVP Manager.
#[cfg(not(target_os = "linux"))]
pub fn manager_running() -> bool {
    use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    system.processes().values().any(|process| {
        let name = process.name().to_string_lossy();
        is_manager(name.strip_suffix(".exe").unwrap_or(&name))
            && process.status() != ProcessStatus::Zombie
    })
}

/// What the VapourSynth stand-in (packaging/vsshim) reads: the VSScript
/// library to load, and one to load instead if that one fails.
const VSSCRIPT_VAR: &str = "EMBYCLIENTPLUS_VSSCRIPT";
#[cfg(not(target_os = "macos"))]
const FALLBACK_VAR: &str = "EMBYCLIENTPLUS_VSSCRIPT_FALLBACK";

/// SVP's VSScript library on Linux.
#[cfg(target_os = "linux")]
fn svp_vsscript() -> Option<PathBuf> {
    install_dir()
        .map(|dir| dir.join("mpv/libvapoursynth-script.so.0"))
        .filter(|path| path.is_file())
}

/// Where an installed (non-SVP) VapourSynth's VSScript library may be:
/// distro packages (pip style, or the classic soname), then
/// `pip install --user`.
#[cfg(target_os = "linux")]
fn system_vsscript_candidates() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = [
        "/usr/lib/libvsscript.so",
        "/usr/lib64/libvsscript.so",
        "/usr/local/lib/libvsscript.so",
        "/usr/lib/x86_64-linux-gnu/libvsscript.so",
        "/usr/lib/libvapoursynth-script.so.0",
        "/usr/lib64/libvapoursynth-script.so.0",
        "/usr/local/lib/libvapoursynth-script.so.0",
        "/usr/lib/x86_64-linux-gnu/libvapoursynth-script.so.0",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    if let Some(lib) = directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".local/lib"))
        && let Ok(entries) = std::fs::read_dir(lib)
    {
        candidates.extend(entries.filter_map(Result::ok).map(|entry| {
            entry
                .path()
                .join("site-packages/vapoursynth/libvsscript.so")
        }));
    }
    candidates
}

/// Where a separately installed VapourSynth's VSScript.dll may be: the
/// VapourSynth installer's folder, then pip installs into python.org's
/// Pythons (per user, all users, `pip install --user`).
#[cfg(windows)]
fn system_vsscript_candidates() -> Vec<PathBuf> {
    let env_dir = |var: &str| std::env::var_os(var).map(PathBuf::from);
    let pythons = |root: Option<PathBuf>, inner: &str| -> Vec<PathBuf> {
        root.and_then(|root| std::fs::read_dir(root).ok())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with("python")
            })
            .map(|entry| entry.path().join(inner))
            .collect()
    };
    let mut candidates = Vec::new();
    if let Some(dir) = env_dir("ProgramFiles") {
        candidates.push(dir.join(r"VapourSynth\core\VSScript.dll"));
        candidates.push(dir.join(r"VapourSynth\VSScript.dll"));
    }
    let site = r"Lib\site-packages\vapoursynth\VSScript.dll";
    candidates.extend(pythons(
        env_dir("LOCALAPPDATA").map(|d| d.join(r"Programs\Python")),
        site,
    ));
    candidates.extend(pythons(env_dir("ProgramFiles"), site));
    candidates.extend(pythons(
        env_dir("APPDATA").map(|d| d.join("Python")),
        r"site-packages\vapoursynth\VSScript.dll",
    ));
    candidates
}

/// The installed (non-SVP) VapourSynth's VSScript library. On Linux it is
/// resolved to its real path, because pip-style VapourSynth looks itself
/// up in vapoursynth.toml by the path it was loaded from and repairs a
/// stale entry only for that one.
#[cfg(not(target_os = "macos"))]
pub fn system_vapoursynth() -> Option<PathBuf> {
    let svp = install_dir();
    #[cfg(target_os = "linux")]
    let svp = svp.and_then(|dir| dir.canonicalize().ok());
    system_vsscript_candidates()
        .into_iter()
        .filter_map(|path| {
            #[cfg(target_os = "linux")]
            let path = path.canonicalize().ok()?;
            path.is_file().then_some(path)
        })
        .find(|path| svp.as_ref().is_none_or(|svp| !path.starts_with(svp)))
}

/// Why the System VapourSynth choice can't be used here, if it can't.
#[cfg(not(target_os = "macos"))]
pub fn system_vapoursynth_unavailable() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    if !shim_present() {
        return Some("This build loads SVP's VapourSynth directly");
    }
    if system_vapoursynth().is_none() {
        return Some(if cfg!(windows) {
            "No VapourSynth found besides SVP's"
        } else {
            "No system VapourSynth found (install your distribution's vapoursynth package)"
        });
    }
    None
}

/// The library the System preference picks at startup, when it's set and usable.
#[cfg(not(target_os = "macos"))]
fn system_vapoursynth_choice() -> Option<PathBuf> {
    let source = Settings::load().unwrap_or_default().frame_gen.vapoursynth;
    if source != crate::config::VapourSynthSource::System {
        return None;
    }
    #[cfg(target_os = "linux")]
    if !shim_present() {
        return None;
    }
    system_vapoursynth()
}

#[cfg(target_os = "linux")]
type LoadedFn = unsafe extern "C" fn() -> *const libc::c_char;

/// The stand-in's report function, when libmpv got the stand-in. The
/// compat AppImage hands libmpv SVP's library directly.
#[cfg(target_os = "linux")]
fn shim_loaded_fn() -> Option<LoadedFn> {
    // SAFETY: a NUL-terminated name, looked up in the global scope.
    let symbol =
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"embyclientplus_vsshim_loaded".as_ptr()) };
    // SAFETY: packaging/vsshim defines it as `const char *(void)`.
    (!symbol.is_null())
        .then(|| unsafe { std::mem::transmute::<*mut libc::c_void, LoadedFn>(symbol) })
}

#[cfg(target_os = "linux")]
fn shim_present() -> bool {
    preload_shim();
    shim_loaded_fn().is_some()
}

/// mpv 0.42+ no longer links VSScript: its vapoursynth filter dlopens
/// `libvsscript.so` when SVP first attaches. Load the stand-in now, from the
/// same search path (our rpath, or the launcher's LD_LIBRARY_PATH), so the
/// log and Preferences see it from the start; mpv's own dlopen then gets
/// this same copy. Anything else under that name is closed again and left
/// to mpv.
#[cfg(target_os = "linux")]
fn preload_shim() {
    if shim_loaded_fn().is_some() {
        return;
    }
    // SAFETY: a NUL-terminated name; the stand-in has no initialisers that
    // read anything but the environment, which is final by now.
    let handle = unsafe {
        libc::dlopen(
            c"libvsscript.so".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_GLOBAL,
        )
    };
    if !handle.is_null() && shim_loaded_fn().is_none() {
        // SAFETY: the handle we just opened, not used afterwards.
        unsafe { libc::dlclose(handle) };
    }
}

/// The VSScript library the stand-in loaded, once SVP's filter has run in
/// this session, for Preferences.
#[cfg(target_os = "linux")]
pub fn active_vapoursynth() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let loaded = shim_loaded_fn()?;
    // SAFETY: NULL, or a NUL-terminated string the stand-in never changes
    // after publishing it.
    let path = unsafe { loaded() };
    if path.is_null() {
        return None;
    }
    // SAFETY: checked non-NULL above.
    let bytes = unsafe { std::ffi::CStr::from_ptr(path) }.to_bytes();
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(windows)]
pub fn active_vapoursynth() -> Option<PathBuf> {
    None
}

/// Linux: SVP's VSScript library, or with the System preference the
/// installed one, with SVP's as the stand-in's fallback.
#[cfg(target_os = "linux")]
fn expose_vapoursynth_linux() {
    if std::env::var_os(VSSCRIPT_VAR).is_some() {
        return;
    }
    let svp = svp_vsscript();
    // SAFETY (all): called first thing in main, while single-threaded.
    match system_vapoursynth_choice() {
        Some(system) => unsafe {
            std::env::set_var(VSSCRIPT_VAR, system);
            if let Some(svp) = svp {
                std::env::set_var(FALLBACK_VAR, svp);
            }
        },
        None => {
            if let Some(svp) = svp {
                unsafe { std::env::set_var(VSSCRIPT_VAR, svp) };
            }
        }
    }
}

/// VapourSynth's scripting library as SVP ships it.
#[cfg(windows)]
const VSSCRIPT_NAMES: &[&str] = &["VSScript.dll"];
#[cfg(target_os = "macos")]
const VSSCRIPT_NAMES: &[&str] = &[
    "libvapoursynth-script.0.dylib",
    "libvapoursynth-script.dylib",
    // pip-style VapourSynth (what `vapoursynth get-vsscript` reports).
    "libvsscript.dylib",
];

/// Tells the bundled VapourSynth stand-in (packaging/vsshim) which VSScript
/// library libmpv's vapoursynth filter uses: SVP's own, or with the System
/// preference (Linux, Windows) the installed one, with SVP's as the fallback.
///
/// Must run before libmpv initialises and before any other thread starts.
pub fn expose_vapoursynth() {
    #[cfg(target_os = "linux")]
    expose_vapoursynth_linux();
    #[cfg(not(target_os = "linux"))]
    {
        const VAR: &str = VSSCRIPT_VAR;
        // mpv builds with VapourSynth 74+ support (Homebrew's) load VSScript
        // at run time from VSSCRIPT_PATH, not through the stand-in; one the
        // user set wins.
        const MPV_VAR: &str = "VSSCRIPT_PATH";
        if std::env::var_os(VAR).is_some() {
            return;
        }
        #[cfg(windows)]
        let system = system_vapoursynth_choice();
        let user_set = std::env::var_os(MPV_VAR)
            .map(PathBuf::from)
            .filter(|path| path.is_file());
        let dirs = vsscript_search_dirs();
        match user_set.or_else(|| {
            dirs.iter()
                .find_map(|dir| find_file(dir, VSSCRIPT_NAMES, 4))
        }) {
            Some(library) => {
                // SVP's VapourSynth (pip style) finds Python by searching
                // for python.exe on the program's folder, then PATH; SVP's
                // own mpv sits beside it, we don't. So its folder goes on PATH,
                // unless the installed VapourSynth comes first: then that one
                // must find its own Python, and the stand-in adds SVP's folder
                // only if it falls back.
                #[cfg(windows)]
                if system.is_none()
                    && let Some(dir) = library.parent()
                {
                    let mut paths = vec![dir.to_path_buf()];
                    paths.extend(std::env::split_paths(
                        &std::env::var_os("PATH").unwrap_or_default(),
                    ));
                    if let Ok(path) = std::env::join_paths(paths) {
                        // SAFETY: called first thing in main, while single-threaded.
                        unsafe { std::env::set_var("PATH", path) };
                    }
                }
                // mpv 0.42+ on Windows loads VSScript itself from
                // VSSCRIPT_PATH: give it the packaged stand-in, which picks
                // the System or SVP's VapourSynth (with the fallback), as
                // older mpv got it by linking VSScript.dll.
                #[cfg(windows)]
                let for_mpv = windows_stand_in().unwrap_or_else(|| library.clone());
                #[cfg(not(windows))]
                let for_mpv = library.clone();
                // Logging isn't up yet; this is reported by `log_vapoursynth`.
                // SAFETY: called first thing in main, while single-threaded.
                unsafe {
                    std::env::set_var(MPV_VAR, &for_mpv);
                    std::env::set_var(VAR, &library);
                }
                #[cfg(windows)]
                if let Some(system) = system {
                    // SAFETY: as above.
                    unsafe {
                        std::env::set_var(VAR, system);
                        std::env::set_var(FALLBACK_VAR, &library);
                    }
                }
            }
            None => {
                #[cfg(windows)]
                if let Some(system) = system {
                    // SAFETY: as above.
                    unsafe { std::env::set_var(VAR, system) };
                    return;
                }
                let looked = dirs
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>();
                // SAFETY: as above.
                unsafe { std::env::set_var(NOT_FOUND_VAR, looked.join("; ")) };
            }
        }
    }
}

/// The VapourSynth stand-in packaged next to the app (`bin/VSScript.dll`,
/// packaging/package-windows.sh); `None` in a development build.
#[cfg(windows)]
fn windows_stand_in() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join("VSScript.dll");
    path.is_file().then_some(path)
}

/// Set instead of `EMBYCLIENTPLUS_VSSCRIPT` when no VSScript library was
/// found: the folders searched, for the log.
#[cfg(not(target_os = "linux"))]
const NOT_FOUND_VAR: &str = "EMBYCLIENTPLUS_VSSCRIPT_SEARCHED";

/// When no VapourSynth was found for SVP at startup, what to do about it
/// (SVP attaches but can't interpolate without one). On Linux SVP not
/// being installed is reported elsewhere.
pub fn vapoursynth_hint() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    if MANAGER_EXITED_AT_ONCE.load(std::sync::atomic::Ordering::Relaxed) {
        return Some(COMPAT_GLIBC_HINT);
    }
    #[cfg(not(target_os = "linux"))]
    if std::env::var_os("EMBYCLIENTPLUS_VSSCRIPT").is_none() {
        return Some(if cfg!(target_os = "macos") {
            "SVP needs VapourSynth: install it with “brew install vapoursynth”, then restart the app"
        } else {
            "SVP's VapourSynth wasn't found: reinstall SVP 4, then restart the app"
        });
    }
    None
}

/// Says in the log which VapourSynth SVP will get (once logging is up),
/// and points the VapourSynth stand-in's own log next to ours.
pub fn log_vapoursynth() {
    #[cfg(target_os = "linux")]
    if !shim_present() {
        tracing::info!("VapourSynth for SVP: SVP's, linked directly (no stand-in in this build)");
        return;
    }
    if let Some(dir) = crate::logging::log_dir() {
        let path = dir.join("vapoursynth.log");
        let _ = std::fs::remove_file(&path);
        // SAFETY: still at startup, before libmpv or any other thread
        // reads the environment.
        unsafe { std::env::set_var("EMBYCLIENTPLUS_VSSHIM_LOG", path) };
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(fallback) = std::env::var_os(FALLBACK_VAR) {
        tracing::info!(
            "VapourSynth for SVP: the system's, {} (SVP's {} if it fails; see vapoursynth.log)",
            PathBuf::from(std::env::var_os(VSSCRIPT_VAR).unwrap_or_default()).display(),
            PathBuf::from(fallback).display()
        );
        return;
    }
    if let Some(library) = std::env::var_os(VSSCRIPT_VAR) {
        tracing::info!("VapourSynth for SVP: {}", PathBuf::from(library).display());
    } else {
        #[cfg(not(target_os = "linux"))]
        if let Some(searched) = std::env::var_os(NOT_FOUND_VAR) {
            tracing::warn!(
                "no VapourSynth for SVP (VSScript library not found in {}); SVP can't interpolate",
                searched.to_string_lossy()
            );
        }
        #[cfg(target_os = "linux")]
        tracing::warn!(
            "no VapourSynth for SVP (SVP's VSScript library not found); SVP can't interpolate"
        );
    }
}

/// Where SVP's VapourSynth is: its own portable copy on Windows (under
/// `mpv64`); on macOS SVP uses Homebrew's (or the VapourSynth installer's).
#[cfg(windows)]
fn vsscript_search_dirs() -> Vec<PathBuf> {
    install_dir().into_iter().collect()
}

/// SVP for Mac uses Homebrew's VapourSynth (or MacPorts'), and asks it
/// where its scripting library is with `vapoursynth get-vsscript`; so do
/// we, then fall back to the usual library folders. Apps started from
/// Finder don't get Homebrew's PATH, hence the full paths.
#[cfg(target_os = "macos")]
fn vsscript_search_dirs() -> Vec<PathBuf> {
    let reported = [
        "/opt/homebrew/bin/vapoursynth",
        "/usr/local/bin/vapoursynth",
        "/opt/local/bin/vapoursynth",
    ]
    .into_iter()
    .find_map(|tool| {
        let output = Command::new(tool).arg("get-vsscript").output().ok()?;
        let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        (output.status.success() && path.is_file()).then(|| path.parent().map(PathBuf::from))?
    });
    reported
        .into_iter()
        .chain(
            [
                "/opt/homebrew/opt/vapoursynth/lib",
                // R74+ lives in a Python venv: libexec/lib/python3.x/site-packages/vapoursynth.
                "/opt/homebrew/opt/vapoursynth/libexec",
                "/opt/homebrew/lib",
                "/usr/local/opt/vapoursynth/lib",
                "/usr/local/opt/vapoursynth/libexec",
                "/usr/local/lib",
                "/opt/local/lib",
                "/Library/Frameworks/VapourSynth.framework",
            ]
            .into_iter()
            .map(PathBuf::from),
        )
        .collect()
}

/// The first file named one of `names` in `dir`, looking `depth` folders deep.
#[cfg(not(target_os = "linux"))]
fn find_file(dir: &std::path::Path, names: &[&str], depth: usize) -> Option<PathBuf> {
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    let named = |path: &&PathBuf| {
        path.file_name()
            .is_some_and(|n| names.iter().any(|name| n.eq_ignore_ascii_case(name)))
    };
    if let Some(found) = entries.iter().find(|p| p.is_file() && named(p)) {
        return Some(found.clone());
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|p| p.is_dir())
        .find_map(|p| find_file(p, names, depth - 1))
}

/// How long SVP Manager gets to exit on SIGTERM before it's killed.
#[cfg(unix)]
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The SVP Manager this app started, if any; only that one gets stopped.
static STARTED: Mutex<Option<Child>> = Mutex::new(None);

/// The compat AppImage bundles its own glibc, but SVP's libraries come from
/// the host and need 2.38+; on older systems the Manager dies right away.
#[cfg(target_os = "linux")]
const COMPAT_GLIBC_HINT: &str =
    "SVP needs a newer system (glibc 2.38 or later) in the compatibility AppImage";

/// Set when, in the compat flavour, the Manager we started exited within
/// [`EARLY_EXIT_WINDOW`]; `vapoursynth_hint` then surfaces the toast.
#[cfg(target_os = "linux")]
static MANAGER_EXITED_AT_ONCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "linux")]
const EARLY_EXIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// Compat only: watches the Manager we just started for a quick exit.
#[cfg(target_os = "linux")]
fn watch_for_early_exit() {
    use std::sync::atomic::Ordering;
    MANAGER_EXITED_AT_ONCE.store(false, Ordering::Relaxed);
    std::thread::spawn(|| {
        let deadline = std::time::Instant::now() + EARLY_EXIT_WINDOW;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let Ok(mut started) = STARTED.lock() else {
                return;
            };
            // Taken by `stop_started`: we're quitting.
            let Some(child) = started.as_mut() else {
                return;
            };
            if let Ok(Some(status)) = child.try_wait() {
                // A launcher that hands over to a surviving process is fine.
                if !manager_running() {
                    tracing::warn!("SVP Manager exited at once ({status}); {COMPAT_GLIBC_HINT}");
                    MANAGER_EXITED_AT_ONCE.store(true, Ordering::Relaxed);
                }
                return;
            }
        }
    });
}

/// Set by [`stop_started`]: the app is quitting, so no restarts.
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// When the Manager we started was spawned (compat early-exit check).
static STARTED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Crash-loop guard: this many restarts per [`RESTART_WINDOW`], then give up.
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

/// Sliding-window limit on automatic restarts.
#[derive(Default)]
struct RestartLimiter {
    restarts: Vec<std::time::Instant>,
}

impl RestartLimiter {
    /// Records a restart at `now` if the budget allows it.
    fn allow(&mut self, now: std::time::Instant) -> bool {
        self.restarts
            .retain(|&t| now.saturating_duration_since(t) < RESTART_WINDOW);
        if self.restarts.len() >= MAX_RESTARTS {
            return false;
        }
        self.restarts.push(now);
        true
    }
}

/// Takes the Manager we started out of [`STARTED`] if it has exited, which
/// also reaps it (an unreaped child stays a zombie that looks "running").
fn reap_exited() -> Option<std::process::ExitStatus> {
    let mut started = STARTED.lock().ok()?;
    let status = started.as_mut()?.try_wait().ok().flatten()?;
    *started = None;
    Some(status)
}

/// Whether an exit this soon after spawning is the compat glibc failure,
/// which `watch_for_early_exit` reports with a toast instead.
fn is_early_compat_exit() -> bool {
    #[cfg(target_os = "linux")]
    if crate::flavour::is_compat() {
        return STARTED_AT
            .lock()
            .ok()
            .and_then(|at| *at)
            .is_none_or(|at| at.elapsed() < EARLY_EXIT_WINDOW);
    }
    false
}

/// Restarts the Manager we started if it dies (SVP crashed on a handheld
/// mid-playback); SVP re-attaches to mpv's socket by itself.
fn spawn_watchdog() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| {
            let mut limiter = RestartLimiter::default();
            let mut gave_up = false;
            loop {
                std::thread::sleep(WATCH_INTERVAL);
                if QUITTING.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let Some(status) = reap_exited() else {
                    continue;
                };
                tracing::warn!("SVP Manager exited unexpectedly ({status})");
                // A clean exit is the user quitting it (tray): leave it closed;
                // playback start brings it back as before.
                if status.success() || is_early_compat_exit() {
                    continue;
                }
                if limiter.allow(std::time::Instant::now()) {
                    gave_up = false;
                    ensure_running();
                } else if !gave_up {
                    gave_up = true;
                    tracing::warn!(
                        "SVP Manager died {MAX_RESTARTS} times in {} min; not restarting it again for now",
                        RESTART_WINDOW.as_secs() / 60
                    );
                }
            }
        });
    });
}

/// Starts SVP Manager if it isn't running: at app launch (when auto-start
/// is on), so it's ready before any video, and again at playback if it
/// was closed. On the desktop it sits in the tray. In Game Mode it shares
/// gamescope's X display, but without Steam's game id it isn't part of
/// this app as far as gamescope is concerned, so it never takes focus.
pub fn ensure_running() {
    if let Some(status) = reap_exited() {
        tracing::warn!("SVP Manager exited unexpectedly ({status})");
    }
    if manager_running() {
        return;
    }
    let Some(dir) = install_dir().filter(|dir| is_install(dir)) else {
        return;
    };
    // SVP reads its profiles only at startup: overrides go in now or never.
    crate::svp_profile::apply_before_start();
    let manager = manager_path(&dir);
    let in_gamescope = crate::gamescope::detected();
    // A headless gamescope around it (to hide it) cost GPU time while
    // playing, which showed as stutter on handhelds; it runs plainly now.
    let mut command = Command::new(&manager);
    command
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if in_gamescope {
        // Qt would otherwise try gamescope's Wayland socket.
        command.env("QT_QPA_PLATFORM", "xcb");
        // Without Steam's game id and overlay, gamescope doesn't treat SVP
        // Manager as part of this game: its windows stay behind ours and
        // never take focus.
        for name in [
            "SteamAppId",
            "SteamGameId",
            "SteamOverlayGameId",
            "STEAM_GAME_DISPLAY_0",
            "LD_PRELOAD",
            "ENABLE_GAMESCOPE_WSI",
        ] {
            command.env_remove(name);
        }
    }
    // Our own gamescope workarounds are for this process only.
    command.env_remove("GDK_BACKEND").env_remove("GSK_RENDERER");
    match command.spawn() {
        Ok(child) => {
            tracing::info!("started SVP Manager (pid {})", child.id());
            if let Ok(mut started) = STARTED.lock() {
                // Checked under the lock: `stop_started` sets the flag
                // before taking it, so a restart can't outlive the quit.
                if QUITTING.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut child = child;
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                *started = Some(child);
            }
            if let Ok(mut at) = STARTED_AT.lock() {
                *at = Some(std::time::Instant::now());
            }
            spawn_watchdog();
            #[cfg(target_os = "linux")]
            if crate::flavour::is_compat() {
                watch_for_early_exit();
            }
        }
        Err(e) => tracing::warn!("couldn't start SVP Manager: {e}"),
    }
}

/// Stops the SVP Manager started by [`ensure_running`], at app exit.
pub fn stop_started() {
    QUITTING.store(true, std::sync::atomic::Ordering::Relaxed);
    let Ok(mut started) = STARTED.lock() else {
        return;
    };
    if let Some(mut child) = started.take() {
        // Politely first, so it can close cleanly; forcefully if it lingers.
        // (Windows has no polite signal for a GUI process: straight to kill.)
        #[cfg(unix)]
        {
            // SAFETY: a plain signal to the child process we started.
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            let deadline = std::time::Instant::now() + STOP_GRACE;
            while std::time::Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        tracing::info!("stopped the SVP Manager we started");
    }
}

fn is_manager(comm: &str) -> bool {
    comm.trim_end() == "SVPManager"
}

#[cfg(test)]
mod tests {
    use super::{MAX_RESTARTS, RESTART_WINDOW, RestartLimiter, is_manager, proc_state};
    use std::time::{Duration, Instant};

    #[test]
    fn matches_only_the_manager_process() {
        assert!(is_manager("SVPManager\n"));
        assert!(!is_manager("SVPManager2"));
        assert!(!is_manager("mpv"));
    }

    #[test]
    fn proc_state_survives_odd_comm_names() {
        assert_eq!(proc_state("42 (SVPManager) Z 1 42 42 0"), Some('Z'));
        assert_eq!(proc_state("42 (SVPManager) S 1 42 42 0"), Some('S'));
        assert_eq!(proc_state("42 (a b) R) Z 1 2"), Some('Z'));
        assert_eq!(proc_state("42 (x (y) R 1"), Some('R'));
        assert_eq!(proc_state("garbage"), None);
        assert_eq!(proc_state("1 (x)"), None);
    }

    #[test]
    fn restart_limiter_caps_then_recovers() {
        let mut limiter = RestartLimiter::default();
        let t0 = Instant::now();
        for i in 0..MAX_RESTARTS {
            assert!(limiter.allow(t0 + Duration::from_secs(i as u64)));
        }
        assert!(!limiter.allow(t0 + Duration::from_secs(60)));
        assert!(limiter.allow(t0 + RESTART_WINDOW + Duration::from_secs(1)));
    }

    #[cfg(unix)]
    #[test]
    fn killed_child_is_reaped_and_not_counted_as_running() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        assert!(child.try_wait().unwrap().is_none());
        // SIGKILL, not SIGABRT: a core dump keeps the child alive for a while.
        // SAFETY: signal to the child we just spawned.
        unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
        let deadline = Instant::now() + Duration::from_secs(10);
        // Zombie until reaped.
        #[cfg(target_os = "linux")]
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
            if proc_state(&stat) == Some('Z') {
                break;
            }
            assert!(Instant::now() < deadline, "not a zombie: {stat}");
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the killed child never exited");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!status.success());
    }
}
