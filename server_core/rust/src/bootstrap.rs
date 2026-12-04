//! Reaching a server that may not be running yet: probe it, else start it under
//! `start.lock`, else wait for whoever holds the lock. The two rules this holds, one
//! starter and a server that holds none of its caller's stdin, stdout and stderr, are
//! `server_core/README.md`, section "The two rules this crate exists to hold".

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tracing::{info, warn};

use crate::ServerId;

/// Bound on the "is anything there" probe. A loopback connect answers in microseconds or
/// not at all.
const PROBE_TIMEOUT: Duration = Duration::from_millis(600);

/// How often to re-probe while waiting for a server that is starting.
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// The fields the bring-up (the probe, the start under `start.lock`, the wait) reads from
/// a module's client config, borrowed so each module keeps its own config type.
#[derive(Debug, Clone, Copy)]
pub struct Bootstrap<'a> {
    /// `host:port`, for the listening probe.
    pub addr: &'a str,
    /// The server binary. `None` disables auto-start: a missing server is then an error
    /// naming what to start.
    pub exe: Option<&'a Path>,
    /// Working directory for the spawned server. The server finds its module and TOML from
    /// its own executable and the config `envs` names, never from this directory.
    pub workdir: &'a Path,
    /// Environment handed to the spawned server, so it listens where this client will
    /// dial.
    pub envs: &'a [(String, String)],
    /// How long a just-started server has to accept connections. It covers process start,
    /// not a model load: every server here binds before it loads a model, `stt_server`
    /// before its warmup and `mic_server` before its first subscriber builds the VAD.
    pub start_timeout: Duration,
    /// Where `start.lock` and the spawned server's log live.
    pub state_dir: &'a Path,
}

/// Is anything accepting connections at `addr`?
///
/// A bare TCP connect: it says nothing about the model or device behind the port.
pub async fn is_listening(addr: &str) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// Start the server, or wait for whoever else is starting it.
pub async fn ensure_started(id: &ServerId, cfg: Bootstrap<'_>) -> Result<(), String> {
    let binary = id.binary();
    let Some(exe) = cfg.exe else {
        return Err(format!(
            "no {} server is running at {} and auto-start is disabled — start one with \
             `cargo run --release --features server --bin {}`",
            id.label, cfg.addr, binary
        ));
    };
    if !exe.is_file() {
        return Err(format!(
            "no {} server is running at {} and the server binary is missing at {} — \
             build it with `cargo build --release --features server --bin {}`",
            id.label,
            cfg.addr,
            exe.display(),
            binary
        ));
    }
    make_private_dir(cfg.state_dir).map_err(|e| {
        format!(
            "state dir {}: {e} — set {} to a directory this account owns",
            cfg.state_dir.display(),
            id.state_dir_env()
        )
    })?;

    // Only the holder of this lock spawns. The kernel releases it if the holder dies.
    let lock_path = cfg.state_dir.join("start.lock");
    let deadline = Instant::now() + cfg.start_timeout;
    let lock = {
        use fs4::fs_std::FileExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("start lock {}: {e}", lock_path.display()))?;
        match f.try_lock_exclusive() {
            Ok(true) => Some(f),
            // Another process is starting it: wait for that server.
            _ => None,
        }
    };

    if lock.is_none() {
        info!("another process is starting the {} server — waiting for it", id.label);
        return wait_until_listening(id, cfg, deadline, None).await;
    }

    // Re-check under the lock: the server may have come up between the probe and here,
    // and a second one would bind-fail and leave a confusing log.
    if is_listening(cfg.addr).await {
        return Ok(());
    }

    // The log, never the caller's streams: the caller's stdout may be a protocol stream,
    // and whoever reads it waits for EOF.
    let log_path = cfg.state_dir.join(id.log_name());
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("server log {}: {e}", log_path.display()))?;
    let log2 = log.try_clone().map_err(|e| format!("server log: {e}"))?;

    // Absolute before `current_dir`: on Unix a relative program is resolved from the
    // child's working directory, on Windows from the caller's.
    let exe = crate::module::absolutize(exe);
    info!("starting the {} server ({}), logging to {}",
          id.label, exe.display(), log_path.display());
    let mut cmd = tokio::process::Command::new(&exe);
    cmd.current_dir(workdir_or_exe_parent(id, cfg.workdir, &exe))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    crate::spawn::hide_console(&mut cmd);
    for (k, v) in cfg.envs {
        cmd.env(k, v);
    }
    release_caller_stdio();
    // Not kill_on_drop: the server outlives the client that started it, because other
    // clients share its model or device.
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", exe.display()))?;

    let r = wait_until_listening(id, cfg, deadline, Some(&mut child)).await;
    // Held until the server accepts, so a client arriving during start-up waits for this
    // server and does not spawn its own.
    drop(lock);
    r
}

/// Makes this process's stdin, stdout and stderr not inheritable. On Windows a child gets
/// every inheritable handle of its parent besides the three its spawn names, and a
/// client's standard handles are inheritable because it inherited them: a server holding
/// them keeps its caller's pipe from reaching EOF until the server exits. A later spawn
/// asking for `Stdio::inherit()` still gets them, since std duplicates the handle as
/// inheritable for that spawn. Unix opens every descriptor close-on-exec and puts the
/// null device and the log over the child's three, so there is nothing to clear.
fn release_caller_stdio() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

        let handles = [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ];
        for h in handles {
            // A process started with no such stream has none to leak.
            if h.is_null() {
                continue;
            }
            // SAFETY: `h` is this process's standard handle, which std leaves open for the
            // process's life. A handle that refuses keeps its flag; the start goes ahead.
            unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

/// Creates `dir` owner-only on Unix and sets an existing one to owner-only. Only the
/// owner can set a mode, so a directory another account owns fails here, and one with no
/// group or other write bit holds no lock or log symlink of another account's. A symlink
/// is refused, not followed: whoever placed it chose the directory. Windows' per-user
/// roots need neither.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
            return Err(std::io::Error::other("it is a symlink"));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// `workdir` if it exists, else the binary's directory.
///
/// Spawning into a missing directory fails outright, and every server here finds its
/// module from its own executable path, so a stale config value must not stop the start.
fn workdir_or_exe_parent(id: &ServerId, workdir: &Path, exe: &Path) -> PathBuf {
    if workdir.is_dir() {
        return workdir.to_path_buf();
    }
    warn!(
        "workdir {} does not exist — starting the {} server beside its binary instead",
        workdir.display(), id.label
    );
    exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

/// `child` is the server this call spawned, so its exit ends the wait when it happens;
/// a waiter that spawned nothing has only the deadline.
async fn wait_until_listening(
    id: &ServerId,
    cfg: Bootstrap<'_>,
    deadline: Instant,
    mut child: Option<&mut tokio::process::Child>,
) -> Result<(), String> {
    let log_path = cfg.state_dir.join(id.log_name());
    while Instant::now() < deadline {
        if is_listening(cfg.addr).await {
            return Ok(());
        }
        if let Some(c) = child.as_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            // A child that failed its bind on a port another server holds leaves that
            // server to serve the caller.
            if is_listening(cfg.addr).await {
                return Ok(());
            }
            return Err(format!(
                "the {} server exited before it listened ({status}) — see {}",
                id.label,
                log_path.display()
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    Err(format!(
        "the {} server did not start within {:.0}s — see {}",
        id.label,
        cfg.start_timeout.as_secs_f64(),
        log_path.display()
    ))
}

/// `<NAME>_STATE_DIR`, else a per-user directory named after the server's name.
///
/// Per-user, because another account can block a lock or plant the log in a directory it
/// can write; on Unix [`ensure_started`] also makes the directory owner-only, or refuses
/// one it cannot.
pub fn default_state_dir(id: &ServerId) -> PathBuf {
    state_dir_from(std::env::var(id.state_dir_env()).ok(), &id.state_dir_name())
}

/// The rule of [`default_state_dir`] with the environment already read, so a test can
/// exercise both branches without changing process-wide state.
pub fn state_dir_from(override_var: Option<String>, dir_name: &str) -> PathBuf {
    if let Some(d) = override_var
        && !d.trim().is_empty()
    {
        return PathBuf::from(d);
    }
    per_user_base(cfg!(windows), &|k| std::env::var(k).ok()).join(dir_name)
}

/// The per-user root: `LOCALAPPDATA` on Windows, else `XDG_STATE_HOME`, else
/// `$HOME/.local/state`. Not `XDG_RUNTIME_DIR`, which is cleared at logout, while the lock
/// and the server's log outlast a login session. Whitespace counts as unset, so an empty
/// `HOME` cannot put state in the working directory. With no home named it is the temp
/// directory, per-user on Windows and shared elsewhere, where the server's directory in it
/// is private only because [`ensure_started`] makes it so. Platform and environment are
/// arguments so both arms run in tests on either platform.
fn per_user_base(windows: bool, var: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let read = |k: &str| var(k).filter(|v| !v.trim().is_empty());
    let base = if windows {
        read("LOCALAPPDATA")
    } else {
        read("XDG_STATE_HOME")
            .or_else(|| read("HOME").map(|h| format!("{h}/.local/state")))
    };
    // No home is named: use the temp directory, never `.`.
    base.map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{MIC, STT};

    /// A loopback port bound and not listening for the test's life: a probe of it is
    /// refused, and no parallel test's port-0 bind can draw it, as a dropped listener's can.
    fn held_port() -> (tokio::net::TcpSocket, String) {
        let s = tokio::net::TcpSocket::new_v4().unwrap();
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = s.local_addr().unwrap().to_string();
        (s, addr)
    }

    fn cfg_for<'a>(addr: &'a str, exe: Option<&'a Path>, state: &'a Path) -> Bootstrap<'a> {
        Bootstrap {
            addr,
            exe,
            workdir: Path::new("."),
            envs: &[],
            start_timeout: Duration::from_millis(300),
            state_dir: state,
        }
    }

    #[tokio::test]
    async fn nothing_is_listening_on_a_closed_port_and_something_is_on_an_open_one() {
        assert!(!is_listening("127.0.0.1:1").await);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert!(is_listening(&l.local_addr().unwrap().to_string()).await);
    }

    /// No binary named: nothing is spawned, and the error says what to start.
    #[tokio::test]
    async fn auto_start_disabled_names_the_binary_and_spawns_nothing() {
        let state = std::env::temp_dir().join("server_core_test_state");
        let t = Instant::now();
        let e = ensure_started(&STT, cfg_for("127.0.0.1:1", None, &state)).await.unwrap_err();
        assert!(e.contains("auto-start is disabled"), "{e}");
        assert!(e.contains("no STT server is running"), "the label reaches the reader: {e}");
        assert!(e.contains("--bin stt_server"), "the binary is derived, not spelled: {e}");
        assert!(t.elapsed() < Duration::from_secs(2), "it waited: {:?}", t.elapsed());
    }

    /// A named binary that is missing is reported by its path and its build command.
    #[tokio::test]
    async fn a_missing_binary_is_reported_by_path_and_by_build_command() {
        let state = std::env::temp_dir().join("server_core_test_state");
        let exe = PathBuf::from("definitely/not/a/binary");
        let e = ensure_started(&MIC, cfg_for("127.0.0.1:1", Some(&exe), &state))
            .await
            .unwrap_err();
        assert!(e.contains("definitely"), "{e}");
        assert!(e.contains("no mic server is running"), "{e}");
        assert!(e.contains("--bin mic_server"), "{e}");
    }

    /// The wait is bounded, so a server that never comes up cannot hang its client.
    #[tokio::test]
    async fn waiting_for_a_listener_is_bounded() {
        let state = std::env::temp_dir().join("server_core_test_state");
        let cfg = cfg_for("127.0.0.1:1", None, &state);
        let t0 = Instant::now();
        let r = wait_until_listening(&STT, cfg, Instant::now() + Duration::from_millis(300), None).await;
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("did not start within"));
        assert!(t0.elapsed() < Duration::from_secs(5), "must not hang: {:?}", t0.elapsed());
    }

    /// A wait and not a single probe: a just-spawned server is not listening yet when
    /// the wait begins.
    #[tokio::test]
    async fn a_listener_that_appears_late_is_still_picked_up() {
        let (held, addr) = held_port();
        let state = std::env::temp_dir().join("server_core_test_state");
        let bind = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            held.listen(16)
        });
        let cfg = cfg_for(&addr, None, &state);
        let r = wait_until_listening(&STT, cfg, Instant::now() + Duration::from_secs(5), None).await;
        let _keep = bind.await.unwrap();
        assert!(r.is_ok(), "a server that comes up during the wait must be found: {r:?}");
    }

    /// A missing `workdir` falls back to the binary's directory, so a stale setting
    /// cannot stop the start.
    #[test]
    fn a_missing_workdir_falls_back_to_the_binarys_own_directory() {
        let exe = Path::new(r"C:\m\target\release\stt_server.exe");
        assert_eq!(workdir_or_exe_parent(&STT, Path::new(r"C:\gone"), exe), exe.parent().unwrap());

        let here = crate::module::cwd();
        assert_eq!(workdir_or_exe_parent(&STT, &here, exe), here);
    }

    /// A relative binary resolves from the caller's directory, whatever the workdir. Linux
    /// resolves it from the child's, which looked for `../../app/bin/x` one level too high
    /// and failed with "cannot start". The binary exits at once, so the start reports the
    /// exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_relative_binary_is_found_from_the_callers_directory_not_the_workdir() {
        let root = std::env::temp_dir().join(format!("server_core_relexe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workdir = root.join("w/x/y/z");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let target = ["/bin/true", "/usr/bin/true"].into_iter().find(|p| Path::new(p).is_file()).unwrap();
        std::os::unix::fs::symlink(target, root.join("bin/mic_server")).unwrap();

        // The same file, named relative to this process's working directory.
        let here = crate::module::cwd();
        let mut rel = PathBuf::new();
        for _ in here.components().skip(1) {
            rel.push("..");
        }
        let exe = rel.join(root.join("bin/mic_server").strip_prefix("/").unwrap());
        assert!(exe.is_relative() && exe.is_file(), "{}", exe.display());

        let (_held, addr) = held_port();
        let state = root.join("state");
        let cfg = Bootstrap {
            addr: &addr,
            exe: Some(&exe),
            workdir: &workdir,
            envs: &[],
            start_timeout: Duration::from_secs(30),
            state_dir: &state,
        };
        let e = ensure_started(&MIC, cfg).await.unwrap_err();
        let _ = std::fs::remove_dir_all(&root);
        assert!(!e.contains("cannot start"), "the binary was looked for from the workdir: {e}");
        assert!(e.contains("exited before it listened"), "{e}");
    }

    /// A state directory others can write is owner-only once a start went through it, so
    /// no other account can hold its `start.lock` or plant its log. The binary exits at
    /// once, so the start reports the exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_state_dir_is_private_to_this_account() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("server_core_private_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o777)).unwrap();
        let exe = ["/bin/true", "/usr/bin/true"].into_iter().map(Path::new).find(|p| p.is_file()).unwrap();

        let (_held, addr) = held_port();
        let cfg = Bootstrap { start_timeout: Duration::from_secs(30), ..cfg_for(&addr, Some(exe), &state) };
        let e = ensure_started(&STT, cfg).await.unwrap_err();
        let mode = std::fs::metadata(&state).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&root);
        assert!(e.contains("exited before it listened"), "{e}");
        assert_eq!(mode, 0o700, "the state dir is {mode:o}");
    }

    /// A server that exits before it listens is reported when it exits, with its status
    /// and its log, not after the whole start timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_that_exits_before_it_listens_is_reported_before_the_timeout() {
        let state = std::env::temp_dir().join(format!("server_core_exited_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let exe = ["/bin/false", "/usr/bin/false"].into_iter().map(Path::new).find(|p| p.is_file()).unwrap();

        let (_held, addr) = held_port();
        let timeout = Duration::from_secs(30);
        let cfg = Bootstrap { start_timeout: timeout, ..cfg_for(&addr, Some(exe), &state) };
        let t = Instant::now();
        let e = ensure_started(&STT, cfg).await.unwrap_err();
        let waited = t.elapsed();
        let _ = std::fs::remove_dir_all(&state);
        assert!(e.contains("the STT server exited before it listened (exit status: 1)"), "{e}");
        assert!(e.contains(&format!("{}/stt_server.log", state.display())), "{e}");
        assert!(waited < timeout, "the exit was reported after {waited:?}");
    }

    /// A state directory that is a symlink is refused before the lock is opened, naming the
    /// variable that moves it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_state_dir_is_refused() {
        let root = std::env::temp_dir().join(format!("server_core_symlinked_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("state")).unwrap();
        let exe = ["/bin/true", "/usr/bin/true"].into_iter().map(Path::new).find(|p| p.is_file()).unwrap();

        let e = ensure_started(&STT, cfg_for("127.0.0.1:1", Some(exe), &root.join("state")))
            .await
            .unwrap_err();
        let locked = root.join("real/start.lock").exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(e.contains("symlink") && e.contains("STT_STATE_DIR"), "{e}");
        assert!(!locked, "the lock was opened through the link");
    }

    /// The directory holding `start.lock` and the server's log can be overridden, and is
    /// otherwise per-user.
    #[test]
    fn the_state_dir_is_overridable_and_otherwise_per_user() {
        assert_eq!(
            state_dir_from(Some(r"C:\somewhere\state".into()), "stt_core"),
            PathBuf::from(r"C:\somewhere\state"),
        );
        // A blank setting counts as unset; taken literally it would put the lock in the
        // working directory.
        assert!(state_dir_from(Some("  ".into()), "stt_core").ends_with("stt_core"));
        assert!(state_dir_from(None, "stt_core").ends_with("stt_core"));
        assert!(state_dir_from(None, "stt_core").is_absolute());
        assert!(default_state_dir(&MIC).ends_with("mic_core"));
    }

    /// Both arms, on either platform. Neither reads `XDG_RUNTIME_DIR`.
    #[test]
    fn the_per_user_root_is_localappdata_on_windows_and_xdg_state_elsewhere() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
            }
        };
        let full = env(&[
            ("LOCALAPPDATA", r"C:\Users\x\AppData\Local"),
            ("XDG_STATE_HOME", "/home/x/.state"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("HOME", "/home/x"),
        ]);

        assert_eq!(
            per_user_base(true, &full).join("stt_core"),
            PathBuf::from(r"C:\Users\x\AppData\Local").join("stt_core"),
            "Windows reads LOCALAPPDATA and nothing else",
        );
        assert_eq!(
            per_user_base(false, &full).join("stt_core"),
            PathBuf::from("/home/x/.state").join("stt_core"),
            "XDG_STATE_HOME wins where it is set",
        );

        let home_only = env(&[("XDG_RUNTIME_DIR", "/run/user/1000"), ("HOME", "/home/x")]);
        assert_eq!(
            per_user_base(false, &home_only).join("stt_core"),
            PathBuf::from("/home/x/.local/state/stt_core"),
            "no XDG_STATE_HOME: the spec's default under HOME, never the runtime dir",
        );

        // Whitespace counts as unset on both arms.
        let blank = env(&[("LOCALAPPDATA", " "), ("XDG_STATE_HOME", " "), ("HOME", " ")]);
        assert_eq!(per_user_base(true, &blank), std::env::temp_dir());
        assert_eq!(per_user_base(false, &blank), std::env::temp_dir());

        let nothing = env(&[]);
        assert_eq!(per_user_base(true, &nothing), std::env::temp_dir());
        assert_eq!(per_user_base(false, &nothing), std::env::temp_dir());
    }
}
