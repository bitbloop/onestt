//! What a process owning one STT worker needs, apart from its transport: the config
//! (`stt_server.toml` and `STT_SERVER__*`), the paths the worker is spawned into, a
//! bring-up (start the worker, read its `hello`, warm the model) that refuses a broken
//! configuration instead of returning empty transcripts, and the bounded shutdown.
//! `stt_server`, `stt_mcp` and `onestt` use it.
//!
//! Behind the `host` feature, so a library consumer that embeds the pipeline links none
//! of it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::{Figment, providers::{Data, Env, Format, Serialized, Toml}};
use serde::{Deserialize, Serialize};
use server_core::{SHUTDOWN_GRACE_S, absolutize};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::config::{SERVER_ID, SttConfig};
use crate::pipeline::SttWorker;
use crate::protocol::MAX_PCM_BYTES;

/// The worker script, relative to the module root, and [`SERVER_ID`]'s marker.
fn worker_rel() -> &'static str {
    SERVER_ID.marker.expect("the stt module is identified by its worker script")
}

// ───────────────────────────── configuration ─────────────────────────────

/// Everything a host is configured with: where to listen, which interpreter runs the
/// worker, where the module is, and the model values. A host with no socket ignores
/// `host` and `port`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// The interpreter that runs `python/worker_stt.py`, with `stt/requirements.txt`
    /// installed. Required, with no compiled default ([`check_interpreter`]):
    /// docs/history.md, section The interpreter that resolved to the wrong Python (2026-08-27).
    pub python_exe: String,
    /// Module root (the directory holding `python/` and `rust/`). Empty = auto-detect.
    pub module_dir: String,
    pub stt: SttConfig,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: SERVER_ID.host.into(),
            port: SERVER_ID.port,
            python_exe: String::new(),
            module_dir: String::new(),
            stt: SttConfig::default(),
        }
    }
}

impl ServerConfig {
    /// Compiled defaults, then `stt_server.toml`, then `STT_SERVER__*`.
    // figment's error is large; this runs once at startup, so it is not boxed.
    #[allow(clippy::result_large_err)]
    pub fn load() -> Result<Self, figment::Error> {
        Self::figment(Toml::file(config_path()))
            .merge(Env::prefixed(&SERVER_ID.env_prefix()).split("__"))
            .extract()
    }

    /// The compiled defaults with one TOML layer over them. figment unions tables key by
    /// key, so a `[stt]` table naming one knob leaves the others at [`SttConfig`]'s values.
    fn figment(toml: Data<Toml>) -> Figment {
        Figment::from(Serialized::defaults(ServerConfig::default())).merge(toml)
    }
}

/// Where `stt_server.toml` is, by [`server_core::config_path`]'s lookup. A consumer calls
/// this and never names `STT_SERVER_CONFIG` itself.
pub fn config_path() -> String {
    server_core::config_path(&SERVER_ID)
}

/// Why a host that spawns the worker cannot start, or `Ok(())`:
/// [`ServerConfig::python_exe`] names nothing, or a path that is not there. The message
/// names both places it is set.
///
/// A value with no separator is a program name for the OS to resolve on PATH, so its
/// existence is not checked; the mock-worker tests spawn one.
///
/// Called before the socket is bound, because a refusal after it opens is the silent
/// failure this prevents. `stt_mcp` spawns no worker; a server it starts checks for itself.
pub fn check_interpreter(python_exe: &str) -> Result<(), String> {
    let refuse = |what: String| {
        Err(format!(
            "{what}: set python_exe in {} or {}PYTHON_EXE in the environment, \
             to an absolute path to the interpreter that has stt/requirements.txt installed",
            config_path(),
            SERVER_ID.env_prefix(),
        ))
    };
    let named = python_exe.trim();
    if named.is_empty() {
        return refuse("python_exe names no interpreter".into());
    }
    let path = Path::new(named);
    let is_path = path.is_absolute() || named.contains('/') || named.contains('\\');
    if is_path && !path.is_file() {
        return refuse(format!("python_exe names {named}, which is not a file"));
    }
    Ok(())
}

/// Why a host that spawns the worker cannot start, the other half: no worker script.
///
/// [`Paths::resolve`] falls back to the directory of the config file when no ancestor of
/// the executable holds the marker, and for a binary `cargo install` put outside the
/// checkout no worker script is there. A server bound on that layout answers every
/// utterance with a spawn failure while a client's auto-start reports it up, so it is
/// refused before the socket, like [`check_interpreter`]. The message names the path and
/// both places `module_dir` is set.
///
/// `worker_core/python` is not checked: a worker that cannot import `worker_proto` dies
/// before its `hello`, which the host already refuses, and the mock in
/// `tests/end_to_end_mock.rs` runs with no `worker_core` beside it.
pub fn check_worker_script(paths: &Paths) -> Result<(), String> {
    if paths.worker_script.is_file() {
        return Ok(());
    }
    Err(format!(
        "no worker script at {}: set module_dir in {} or {}MODULE_DIR in the \
         environment, to the checkout's stt/ directory — the one holding {}",
        paths.worker_script.display(),
        config_path(),
        SERVER_ID.env_prefix(),
        worker_rel(),
    ))
}

/// Resolved filesystem layout for one run.
#[derive(Debug, Clone)]
pub struct Paths {
    /// Module root: holds `python/` (and `rust/`).
    pub module_dir: PathBuf,
    /// The directory that must be importable: the `stt_worker` package and the worker
    /// script beside it.
    pub python_dir: PathBuf,
    /// The second importable root, for `worker_proto`: `worker_core/python`, a sibling of
    /// `module_dir` in the repository layout. `worker_core` builds no `PYTHONPATH` itself.
    pub worker_core_python_dir: PathBuf,
    pub worker_script: PathBuf,
}

impl Paths {
    pub fn resolve(cfg: &ServerConfig) -> Self {
        let module_dir = if cfg.module_dir.is_empty() {
            server_core::module_root(&SERVER_ID)
                .unwrap_or_else(|| server_core::module_dir_from_config(&SERVER_ID))
        } else {
            absolutize(Path::new(&cfg.module_dir))
        };
        let python_dir = module_dir.join("python");
        let worker_core_python_dir = module_dir
            .parent()
            .unwrap_or(&module_dir)
            .join("worker_core")
            .join("python");
        Self {
            worker_script: module_dir.join(worker_rel()),
            python_dir,
            worker_core_python_dir,
            module_dir,
        }
    }
}

/// The worker's whole environment: the importable roots, since `PythonWorker::spawn`
/// derives none, and what STT runs, since the worker has no defaults and refuses to start
/// without them.
///
/// No device is passed, and `CUDA_VISIBLE_DEVICES=""` keeps anything the subprocess
/// loads, a future dependency included, off a card another process is budgeting.
///
/// `auto` picks its model against the two bounds this host holds a transcription to: the
/// seconds of audio in one binary frame of [`MAX_PCM_BYTES`] captured at
/// `stt.sample_rate`, the rate `ready` declares, and the seconds a worker's answer is read
/// within before the worker is killed, [`worker_core::DEFAULT_WORKER_READ_TIMEOUT`].
pub fn worker_envs(paths: &Paths, stt: &SttConfig) -> Vec<(String, String)> {
    let pythonpath = std::env::join_paths([&paths.python_dir, &paths.worker_core_python_dir])
        .map(|p| p.to_string_lossy().into_owned())
        // A path holding the OS list separator cannot be joined. With the package root
        // alone, the worker fails loudly on `import worker_proto`.
        .unwrap_or_else(|_| paths.python_dir.to_string_lossy().into_owned());
    let longest_request_s =
        (MAX_PCM_BYTES / size_of::<i16>()) as f64 / f64::from(stt.sample_rate);
    vec![
        ("PYTHONPATH".into(), pythonpath),
        ("CUDA_VISIBLE_DEVICES".into(), String::new()),
        ("STT_MODEL".into(), stt.model.clone()),
        ("STT_COMPUTE_TYPE".into(), stt.compute_type.clone()),
        ("STT_LANGUAGE".into(), stt.language.clone()),
        ("STT_LONGEST_REQUEST_S".into(), longest_request_s.to_string()),
        (
            "STT_ANSWER_WITHIN_S".into(),
            worker_core::DEFAULT_WORKER_READ_TIMEOUT.as_secs_f64().to_string(),
        ),
    ]
}

// ───────────────────────────── host state ─────────────────────────────

/// One process's STT host: the resolved configuration and the one worker it parks.
pub struct SttHost {
    pub stt: SttConfig,
    pub paths: Paths,
    pub python_exe: String,
    /// The one STT worker, parked here between requests. Its lock is the request queue:
    /// one worker, one transcription at a time.
    pub worker: Mutex<Option<SttWorker>>,
}

impl SttHost {
    pub fn new(cfg: &ServerConfig) -> Self {
        Self {
            stt: cfg.stt.clone(),
            paths: Paths::resolve(cfg),
            python_exe: cfg.python_exe.clone(),
            worker: Mutex::new(None),
        }
    }

    pub fn build_worker(&self) -> SttWorker {
        SttWorker::new(
            &self.python_exe,
            &self.paths.worker_script.to_string_lossy(),
            worker_envs(&self.paths, &self.stt),
        )
    }
}

/// Start a worker process and load its model, or refuse.
///
/// The warmup is the check: a worker whose model failed to build answers every
/// `transcribe` with `ok: false`, and its warmup the same, so it is refused here once
/// rather than at each request. It also brings the transcriber's placement check (asked
/// for cpu, landed on cpu) to this side. A worker that cannot warm up is stopped, not
/// parked.
///
/// `start` has already read the `hello` and refused a worker that died on the way up or
/// speaks another protocol version. `tag` labels the log lines, so a restart can be told
/// from a boot.
pub async fn bring_up(state: &SttHost, worker: &mut SttWorker, tag: &str) -> bool {
    let t0 = std::time::Instant::now();
    // Checked again here: a respawn after a crash does not pass through `main`, and an
    // interpreter deleted while the server ran is refused like one never named.
    if let Err(e) = check_interpreter(&state.python_exe) {
        error!("[{}] {}", tag, e);
        return false;
    }
    if let Err(e) = worker.start().await {
        error!("[{}] worker failed to start: {}", tag, e);
        return false;
    }
    info!("[{}] loading {} on cpu ({})...",
          tag, state.stt.model, state.stt.compute_type);
    if let Err(e) = worker.warmup().await {
        error!("[{}] STT unavailable: {}", tag, e);
        worker.shutdown().await;
        return false;
    }
    info!("[{}] ready in {:.1}s", tag, t0.elapsed().as_secs_f64());
    true
}

/// Take the parked worker, ready to transcribe: process alive, model loaded.
///
/// An empty slot (first request, failed bring-up) and a dead process both go through
/// [`bring_up`], not `ManagedWorker`'s implicit respawn, which returns a worker with no
/// model loaded and runs no warmup: the request would pay the load under
/// [`worker_core::DEFAULT_WORKER_READ_TIMEOUT`], or get an error where the config is
/// broken.
///
/// `Err` is a message the caller reports in its own vocabulary. On `Ok` the worker is
/// out of the slot and the caller puts it back.
pub async fn take_ready_worker(
    state: &SttHost,
    slot: &mut Option<SttWorker>,
    tag: &str,
) -> Result<SttWorker, String> {
    let mut parked = slot.take();
    let alive = parked.as_mut().is_some_and(|w| w.is_running());
    match parked {
        Some(w) if alive => Ok(w),
        other => {
            let restart = other.is_some();
            if restart {
                warn!("[{}] worker process is gone — restarting it", tag);
            } else {
                warn!("[{}] no warm worker — starting one now", tag);
            }
            let mut w = other.unwrap_or_else(|| state.build_worker());
            if bring_up(state, &mut w, if restart { "Restart" } else { "Start" }).await {
                Ok(w)
            } else {
                Err("STT unavailable — see the server's log".into())
            }
        }
    }
}

/// Stop the worker process before this one exits.
///
/// Bounded by `SHUTDOWN_GRACE_S`, because a transcription in flight holds the slot.
/// Leaving without stopping it is survivable: the task holding the worker is dropped as
/// the process exits, and the worker's child is killed on drop mid-transcription. This
/// is the path that lets the transcription end first.
pub async fn stop_worker(state: &SttHost) {
    match tokio::time::timeout(Duration::from_secs(SHUTDOWN_GRACE_S), state.worker.lock()).await {
        Ok(mut slot) => match slot.take() {
            Some(mut w) => {
                w.shutdown().await;
                info!("[Shutdown] worker stopped");
            }
            None => info!("[Shutdown] no worker to stop"),
        },
        Err(_) => warn!("[Shutdown] a transcription still holds the worker after {}s \
                         — exiting without stopping it", SHUTDOWN_GRACE_S),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout the worker is spawned into. `worker_stt.py` imports from both roots, so
    /// a missing one is an ImportError at startup. The root is under the temp directory
    /// because `C:\somewhere` is a relative name on Linux.
    #[test]
    fn paths_resolve_the_module_layout_from_an_explicit_root() {
        let root = std::env::temp_dir().join("somewhere");
        let cfg = ServerConfig {
            module_dir: root.join("stt").to_string_lossy().into(),
            ..ServerConfig::default()
        };
        let p = Paths::resolve(&cfg);
        assert_eq!(p.python_dir, root.join("stt").join("python"));
        assert_eq!(p.worker_core_python_dir, root.join("worker_core").join("python"));
        assert_eq!(p.worker_script, root.join("stt").join(worker_rel()));
        assert!(p.worker_script.starts_with(&p.python_dir));
    }

    #[test]
    fn the_real_module_root_is_found_by_probing() {
        // The test binary is under the checkout's `target/`, so an ancestor of it holds `stt/`.
        let p = Paths::resolve(&ServerConfig::default());
        assert!(p.worker_script.is_file(), "probe missed the worker: {}", p.worker_script.display());
        assert!(p.worker_core_python_dir.join("worker_proto.py").is_file(),
                "{}", p.worker_core_python_dir.display());
        assert!(p.python_dir.join("stt_worker/__init__.py").is_file(), "{}", p.python_dir.display());
    }

    /// The probe is `server_core`'s and tested there; here, this module's identity
    /// resolves to this module by its marker, with the config file beside it.
    #[test]
    fn this_modules_identity_resolves_to_this_module() {
        let root = server_core::module_root(&SERVER_ID).expect("the stt module is findable");
        assert!(root.join(worker_rel()).is_file(), "{}", root.display());
        assert!(root.join(SERVER_ID.config_name()).is_file(),
                "the config travels with the module: {}", root.display());
        assert_eq!(root, Paths::resolve(&ServerConfig::default()).module_dir);
        // The marker decides: the audio module beside this one holds a server TOML too.
        assert!(!server_core::module::looks_like_root(
                    &SERVER_ID, &root.parent().unwrap().join("audio")));
    }

    /// The worker has no defaults, so everything it needs is set here.
    #[test]
    fn the_host_env_states_pythonpath_and_what_stt_runs() {
        let root = std::env::temp_dir().join("m");
        let cfg = ServerConfig {
            module_dir: root.join("stt").to_string_lossy().into(),
            ..ServerConfig::default()
        };
        let envs = worker_envs(&Paths::resolve(&cfg), &cfg.stt);
        let get = |k: &str| envs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let pythonpath = get("PYTHONPATH").expect("the host states PYTHONPATH");
        let roots: Vec<_> = std::env::split_paths(&pythonpath).collect();
        assert_eq!(roots, vec![
            root.join("stt").join("python"),
            root.join("worker_core").join("python"),
        ], "both importable roots, package first: {pythonpath}");
        assert_eq!(get("STT_MODEL"), Some("auto".into()));
        assert_eq!(get("STT_COMPUTE_TYPE"), Some("int8".into()));
        assert_eq!(get("STT_LANGUAGE"), Some("en".into()));
        // 16 MiB of int16 at 16 kHz, and worker_core's 120 s read bound.
        assert_eq!(get("STT_LONGEST_REQUEST_S"), Some("524.288".into()));
        assert_eq!(get("STT_ANSWER_WITHIN_S"), Some("120".into()));
    }

    /// The longest request is one frame at the rate the server declares, so a server
    /// declaring 8 kHz tells the pick twice the audio.
    #[test]
    fn the_longest_request_is_one_frame_at_the_declared_rate() {
        let stt = SttConfig { sample_rate: 8000, ..SttConfig::default() };
        let envs = worker_envs(&Paths::resolve(&ServerConfig::default()), &stt);
        assert!(envs.contains(&("STT_LONGEST_REQUEST_S".into(), "1048.576".into())), "{envs:?}");
    }

    /// STT is CPU-only on both sides of the boundary: this side names no device and hides
    /// every card from the subprocess.
    #[test]
    fn the_worker_is_given_no_device_and_cannot_see_a_card() {
        let envs = worker_envs(&Paths::resolve(&ServerConfig::default()), &SttConfig::default());
        assert!(!envs.iter().any(|(k, _)| k == "STT_DEVICE"),
                "a device the caller states is a device the caller can get wrong");
        assert_eq!(
            envs.iter().find(|(k, _)| k == "CUDA_VISIBLE_DEVICES").map(|(_, v)| v.as_str()),
            Some(""),
            "the worker must not be able to see a card another process is budgeting",
        );
    }

    /// A config that names no knob runs the module's values.
    #[test]
    fn an_empty_config_is_exactly_the_module_defaults() {
        let cfg: ServerConfig = ServerConfig::figment(Toml::string(""))
            .extract()
            .expect("an empty config parses");
        assert_eq!(cfg.stt, SttConfig::default());
    }

    /// No interpreter is compiled in, and a host that spawns the worker refuses to start
    /// without one. Both halves are asserted because they are one decision: an empty
    /// default is safe only if something refuses it.
    ///
    /// The clients set no interpreter either, or the singleton would take whichever
    /// client happened to start it.
    #[test]
    fn no_interpreter_is_compiled_in_and_a_spawning_host_refuses_to_guess_one() {
        assert_eq!(ServerConfig::default().python_exe, "",
                   "a path to one machine's interpreter must not ship in the binary");

        let e = check_interpreter(&ServerConfig::default().python_exe).expect_err("must refuse");
        assert!(e.contains("python_exe"), "the setting has to be named: {e}");
        assert!(e.contains("STT_SERVER__PYTHON_EXE"), "and the env source: {e}");
        assert!(e.contains(&config_path()), "and the file source: {e}");
        assert_eq!(e.lines().count(), 1, "one line, for one stderr line: {e}");
    }

    /// A blank value (a launcher's quoting accident) and a missing file (an environment
    /// renamed or never created) are refused at startup, not on the first transcription.
    #[test]
    fn a_named_interpreter_passes_and_a_blank_or_missing_one_does_not() {
        // A bare program name is the OS's to resolve on PATH. The mock-worker tests spawn
        // this one.
        assert!(check_interpreter("python").is_ok());
        assert!(check_interpreter("   ").is_err());

        let gone = std::env::temp_dir().join("no_such_env").join("python.exe");
        let e = check_interpreter(&gone.to_string_lossy()).expect_err("must refuse");
        assert!(e.contains(&gone.display().to_string()), "the value it got: {e}");
        assert!(e.contains("STT_SERVER__PYTHON_EXE") && e.contains(&config_path()),
                "both places it can be set: {e}");
        assert_eq!(e.lines().count(), 1, "one line, for one stderr line: {e}");

        // A file that exists, named by an absolute path, passes; the test binary is one.
        let real = std::env::current_exe().expect("the test binary has a path");
        assert!(check_interpreter(&real.to_string_lossy()).is_ok());
    }

    /// The installed binary: `cargo install --path stt/rust` puts `stt_server` where no
    /// checkout is beneath it, and the directory it falls back to holds no worker script.
    #[test]
    fn a_module_directory_with_no_worker_in_it_is_refused_before_the_socket() {
        let elsewhere = std::env::temp_dir().join("no_such_checkout").join("stt");
        let cfg = ServerConfig { module_dir: elsewhere.to_string_lossy().into(), ..Default::default() };
        let paths = Paths::resolve(&cfg);

        let e = check_worker_script(&paths).expect_err("must refuse");
        assert!(e.contains(&paths.worker_script.display().to_string()),
                "the path it looked for: {e}");
        assert!(e.contains(worker_rel()), "the marker that identifies the module: {e}");
        assert!(e.contains("STT_SERVER__MODULE_DIR"), "the env source: {e}");
        assert!(e.contains(&config_path()), "and the file source: {e}");
        assert_eq!(e.lines().count(), 1, "one line, for one stderr line: {e}");

        // The real checkout passes, through the same probe a launcher gets.
        check_worker_script(&Paths::resolve(&ServerConfig::default()))
            .expect("this checkout holds its own worker");
    }

    /// One `[stt]` key per knob, through the chain `load` runs: each reaches its own field
    /// and leaves the other three at the module's values.
    #[test]
    fn every_override_reaches_the_knob_it_names() {
        let d = SttConfig::default();
        let cases = [
            (r#"model = "large-v3-turbo""#, SttConfig { model: "large-v3-turbo".into(), ..d.clone() }),
            // The first rung of `auto`'s ladder (its candidate models in order), named, is
            // that model and no pick: nothing is timed to choose the model `auto` keeps.
            (r#"model = "medium.en""#, SttConfig { model: "medium.en".into(), ..d.clone() }),
            (r#"compute_type = "int8_float32""#, SttConfig { compute_type: "int8_float32".into(), ..d.clone() }),
            (r#"language = "de""#, SttConfig { language: "de".into(), ..d.clone() }),
            ("sample_rate = 8000", SttConfig { sample_rate: 8000, ..d.clone() }),
        ];
        for (key, want) in cases {
            let cfg: ServerConfig = ServerConfig::figment(Toml::string(&format!("[stt]\n{key}")))
                .extract()
                .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(cfg.stt, want, "{key}");
            // An override reaches the worker, not just the struct.
            let envs = worker_envs(&Paths::resolve(&cfg), &cfg.stt);
            assert!(envs.contains(&("STT_MODEL".into(), want.model.clone())), "{key}");
            assert!(envs.contains(&("STT_COMPUTE_TYPE".into(), want.compute_type.clone())), "{key}");
            assert!(envs.contains(&("STT_LANGUAGE".into(), want.language.clone())), "{key}");
        }
    }

    /// The shipped TOML parses and sets no model value: everything under `[stt]` is
    /// commented out, so the values stay the module's.
    #[test]
    fn the_shipped_toml_parses_and_leaves_the_model_values_to_the_module() {
        let toml = Paths::resolve(&ServerConfig::default())
            .module_dir
            .join(SERVER_ID.config_name());
        assert!(toml.is_file(), "missing {}", toml.display());
        let cfg: ServerConfig = ServerConfig::figment(Toml::file(&toml))
            .extract()
            .expect("stt_server.toml must parse");
        let d = ServerConfig::default();
        assert_eq!(cfg.host, d.host);
        assert_eq!(cfg.port, d.port);
        assert_eq!(cfg.stt, SttConfig::default(),
                   "a value set in the TOML is a second place it can drift");
    }
}
