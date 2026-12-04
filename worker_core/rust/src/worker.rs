//! One Python worker subprocess on a JSON-lines pipe.

use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{debug, error, warn};

use crate::error::WorkerError;

/// The bound on each line of an answer when the caller states none; past it the worker is
/// treated as wedged. Public so a caller stating its own bound can compare against it.
pub const DEFAULT_WORKER_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// The worker-pipe version this host, the Rust side of the pipe, speaks;
/// [`PythonWorker::hello`] refuses any other.
/// `protocol_matches_the_python_half` holds it to `worker_proto.PROTOCOL`. When to bump:
/// `docs/protocol.md`, section The handshake.
pub const PROTOCOL: u32 = 1;

/// How many chars of a worker's line an error message quotes.
const PREVIEW_CHARS: usize = 200;

/// Counted in chars so the cut cannot land mid-character.
fn preview(line: &str) -> String {
    line.chars().take(PREVIEW_CHARS).collect()
}

/// A single Python subprocess worker.
pub struct PythonWorker {
    child: Child,
    stdin: tokio::process::ChildStdin,
    reader: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    script: String,
    pub(crate) read_timeout: Duration,
}

impl PythonWorker {
    /// Spawn a worker. `envs` is its environment as the caller states it, `PYTHONPATH`
    /// included (see the crate doc); unstated keys are inherited from this process.
    pub fn spawn(python_exe: &str, script_path: &str, envs: &[(&str, &str)]) -> Result<Self, WorkerError> {
        Self::spawn_with_timeout(python_exe, script_path, envs, DEFAULT_WORKER_READ_TIMEOUT)
    }

    /// As [`PythonWorker::spawn`], with `read_timeout` as the bound a read takes when its
    /// caller states none. Public, with [`PythonWorker::hello_within`] and
    /// [`PythonWorker::read_until_done_within`], for `tests/read_bounds.rs`.
    pub fn spawn_with_timeout(
        python_exe: &str,
        script_path: &str,
        envs: &[(&str, &str)],
        read_timeout: Duration,
    ) -> Result<Self, WorkerError> {
        debug!("Spawning worker: {} {}", python_exe, script_path);

        let mut cmd = Command::new(python_exe);
        cmd.arg("-u") // unbuffered stdout
            .arg(script_path)
            // The pipe carries UTF-8 JSON both ways, and Windows would otherwise encode
            // stdout in the system codepage.
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit()) // Python logs visible in server output
            .kill_on_drop(true);
        // Suppresses the window only; the inherited stderr above still works.
        server_core::hide_console(&mut cmd);

        for (k, v) in envs {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn()?;

        let stdin = child.stdin.take().expect("stdin should be piped");
        let stdout = child.stdout.take().expect("stdout should be piped");
        let reader = BufReader::new(stdout).lines();

        Ok(Self {
            child,
            stdin,
            reader,
            script: script_path.to_string(),
            read_timeout,
        })
    }

    /// Read the worker's `hello` under this worker's own bound and refuse a worker this
    /// host cannot speak to; returns the name the worker gave itself, for the log. The
    /// three refusals are `docs/protocol.md`, section The handshake.
    pub async fn hello(&mut self) -> Result<String, WorkerError> {
        self.hello_within(self.read_timeout).await
    }

    /// As [`PythonWorker::hello`], under `timeout`: a caller whose answers are fast has a
    /// tight bound, and an interpreter starting up is slow whatever its answers cost.
    pub async fn hello_within(&mut self, timeout: Duration) -> Result<String, WorkerError> {
        let Some(line) = self.read_line_within(timeout).await? else {
            return Err(WorkerError::Crashed(format!(
                "worker exited before its hello line: {}",
                self.script
            )));
        };
        if line.get("type").and_then(|t| t.as_str()) != Some("hello") {
            return Err(WorkerError::Protocol(format!(
                "first line from {} is not a hello: {}",
                self.script,
                preview(&line.to_string())
            )));
        }
        let stated = line.get("protocol").and_then(|p| p.as_u64()).unwrap_or(0);
        if stated != u64::from(PROTOCOL) {
            return Err(WorkerError::Protocol(format!(
                "{} speaks worker protocol {}, this host speaks {}",
                self.script, stated, PROTOCOL
            )));
        }
        Ok(line.get("worker").and_then(|w| w.as_str()).unwrap_or("").to_string())
    }

    /// Send a JSON request to the worker. Appends newline.
    pub async fn send(&mut self, request: &serde_json::Value) -> Result<(), WorkerError> {
        let mut line = serde_json::to_string(request)
            .map_err(|e| WorkerError::Protocol(e.to_string()))?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await
            .map_err(|e| WorkerError::Crashed(format!("stdin write failed: {}", e)))?;
        self.stdin.flush().await
            .map_err(|e| WorkerError::Crashed(format!("stdin flush failed: {}", e)))?;
        Ok(())
    }

    /// Read the next JSON line from the worker.
    /// Returns None if the worker has exited (EOF).
    pub async fn read_line(&mut self) -> Result<Option<serde_json::Value>, WorkerError> {
        self.read_line_within(self.read_timeout).await
    }

    /// Read the next JSON line under `timeout` instead of this worker's own bound, for
    /// this read only. A `tokio::time::timeout` around `read_line` can only tighten the
    /// bound, since the inner one fires first, so a looser bound has to reach the read.
    pub async fn read_line_within(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<serde_json::Value>, WorkerError> {
        match tokio::time::timeout(timeout, self.reader.next_line()).await {
            Ok(result) => Self::parse_line_result(result, &self.script),
            Err(_) => Err(self.timed_out(timeout)),
        }
    }

    /// As [`PythonWorker::read_line`], returning `Cancelled` within one 100 ms slice of
    /// `cancel` being raised. `Lines::next_line` is cancel-safe, so a line arriving as a
    /// slice ends is read by the next slice, not lost.
    pub async fn read_line_cancellable(
        &mut self,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<serde_json::Value>, WorkerError> {
        let deadline = tokio::time::Instant::now() + self.read_timeout;
        loop {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(WorkerError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(self.timed_out(self.read_timeout));
            }
            let poll = Duration::from_millis(100).min(remaining);
            match tokio::time::timeout(poll, self.reader.next_line()).await {
                Ok(result) => return Self::parse_line_result(result, &self.script),
                Err(_) => continue,
            }
        }
    }

    /// The error of a read that ran out its `bound`, logged here for both read loops.
    fn timed_out(&self, bound: Duration) -> WorkerError {
        error!("Worker read timed out after {}s: {}", bound.as_secs(), self.script);
        WorkerError::Timeout
    }

    fn parse_line_result(
        result: Result<Option<String>, std::io::Error>,
        script: &str,
    ) -> Result<Option<serde_json::Value>, WorkerError> {
        match result {
            Ok(Some(line)) => {
                let value: serde_json::Value = serde_json::from_str(&line)
                    .map_err(|e| WorkerError::Protocol(
                        format!("invalid JSON from worker: {} — line: {}", e, preview(&line))
                    ))?;
                Ok(Some(value))
            }
            Ok(None) => {
                warn!("Worker EOF: {}", script);
                Ok(None)
            }
            Err(e) => {
                error!("Worker read error: {}", e);
                Err(WorkerError::Crashed(format!("stdout read failed: {}", e)))
            }
        }
    }

    /// Read an answer's lines up to and including its `done` line.
    pub async fn read_until_done(&mut self) -> Result<Vec<serde_json::Value>, WorkerError> {
        self.read_until_done_within(self.read_timeout).await
    }

    /// As [`PythonWorker::read_until_done`], with every line of this answer read under
    /// `timeout`; [`PythonWorker::read_line_within`] says why.
    pub async fn read_until_done_within(
        &mut self,
        timeout: Duration,
    ) -> Result<Vec<serde_json::Value>, WorkerError> {
        let mut responses = Vec::new();
        loop {
            match self.read_line_within(timeout).await? {
                Some(value) => {
                    let is_done = value.get("type")
                        .and_then(|t| t.as_str())
                        .is_some_and(|t| t == "done");
                    responses.push(value);
                    if is_done {
                        return Ok(responses);
                    }
                }
                None => {
                    return Err(WorkerError::Crashed(
                        "worker exited before sending done".into()
                    ));
                }
            }
        }
    }

    /// Check if the worker process is still alive.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Kill the worker process.
    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{PREVIEW_CHARS, preview};

    // A byte cut would land mid-character on non-ASCII garbage and panic.
    #[test]
    fn preview_cuts_multibyte_without_panicking() {
        // 3 bytes a char, so char boundaries fall only at multiples of 3
        let line = "☕".repeat(PREVIEW_CHARS + 100);
        let out = preview(&line);
        assert_eq!(out.chars().count(), PREVIEW_CHARS);
        assert!(line.starts_with(&out));
    }

    #[test]
    fn preview_leaves_a_short_line_alone() {
        assert_eq!(preview("{\"type\":\"done\"}"), "{\"type\":\"done\"}");
    }

    /// `worker_proto.PROTOCOL` is the number a worker declares and [`super::PROTOCOL`] is
    /// the number this host accepts, so a bump on one side alone is a host that refuses
    /// every worker it has.
    #[test]
    fn protocol_matches_the_python_half() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("python")
            .join("worker_proto.py");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let stated = src
            .lines()
            .find_map(|l| l.strip_prefix("PROTOCOL = "))
            .unwrap_or_else(|| panic!("no `PROTOCOL = ` line in {}", path.display()))
            .trim()
            .parse::<u32>()
            .expect("the Python protocol version is a number");
        assert_eq!(
            stated,
            super::PROTOCOL,
            "worker_proto.PROTOCOL and the Rust PROTOCOL disagree"
        );
    }

    /// The mocks write their `hello` by hand: importing `worker_proto` needs the
    /// `PYTHONPATH` `tests/spawn_env.rs` proves absent, and rebinds `sys.stdout`. A bump
    /// that stops at the two constants fails here, naming the file.
    #[test]
    fn the_mocks_announce_the_protocol_this_host_accepts() {
        let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");

        let crash = tests.join("mock_worker_crash.py");
        let stated = number_after(&crash, "\"protocol\":");
        assert_eq!(stated, super::PROTOCOL, "{} is stale", crash.display());

        // The env mock declares whatever `MOCK_HELLO` says, so its default must agree.
        let env = tests.join("mock_worker_env.py");
        let stated = number_after(&env, "os.environ.get(\"MOCK_HELLO\", \"");
        assert_eq!(stated, super::PROTOCOL, "{} is stale", env.display());
    }

    /// The number written right after the first `marker` in the file at `path`.
    fn number_after(path: &std::path::Path, marker: &str) -> u32 {
        let src = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let at = src
            .find(marker)
            .unwrap_or_else(|| panic!("no `{marker}` in {}", path.display()))
            + marker.len();
        src[at..]
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|d| d.parse().ok())
            .unwrap_or_else(|| panic!("no number after `{marker}` in {}", path.display()))
    }
}
