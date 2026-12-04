//! Starting a child without a console window. On Windows a console child of a parent
//! with no console, such as an MCP server, opens one; every spawn site in every crate
//! calls the helper here, and `worker_core` depends on this crate for it alone. A no-op
//! off Windows. `server_core/README.md`, section "No child flashes a console window", has
//! the flag choice and the scan that holds every spawn site to it.

/// Not `DETACHED_PROCESS`, which also detaches the console and takes inherited stderr
/// with it: `worker_core`'s Python logs reach the server over that stderr.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Start this child without a console window. For the async spawns.
pub fn hide_console(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Start this child without a console window. For the blocking spawns.
pub fn hide_console_std(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value is `CREATE_NO_WINDOW` from `processthreadsapi.h`. The compiler cannot
    /// check it, and a wrong value fails silently: the child starts and the window
    /// appears.
    #[test]
    #[cfg(windows)]
    fn the_flag_is_create_no_window() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
        // Not DETACHED_PROCESS (0x8), which would cost inherited stderr.
        assert_ne!(CREATE_NO_WINDOW, 0x0000_0008);
    }

    /// The flag must not make the spawn fail or cut the child's pipes.
    #[tokio::test]
    async fn a_hidden_child_still_runs_and_still_reaches_its_pipes() {
        let mut cmd = tokio::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" });
        if cfg!(windows) {
            cmd.args(["/C", "echo hidden"]);
        } else {
            cmd.args(["-c", "echo hidden"]);
        }
        cmd.stdout(std::process::Stdio::piped());
        hide_console(&mut cmd);

        let out = cmd.output().await.expect("a hidden child still spawns");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("hidden"),
                "the flag suppresses the window, never the output");
    }

    #[test]
    fn the_blocking_helper_applies_to_a_std_command() {
        let mut cmd = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" });
        if cfg!(windows) {
            cmd.args(["/C", "echo hidden"]);
        } else {
            cmd.args(["-c", "echo hidden"]);
        }
        hide_console_std(&mut cmd);
        let out = cmd.output().expect("a hidden child still spawns");
        assert!(String::from_utf8_lossy(&out.stdout).contains("hidden"));
    }

    /// Every workspace source holding `Command::new` also names `hide_console`: a console
    /// window never shows up in a test run. Same file, not adjacent, which catches a new
    /// spawn site without the flag. The crates are the root manifest's `members`, so a
    /// directory is scanned exactly when it is built.
    #[test]
    fn every_file_that_spawns_a_child_hides_its_console() {
        let repo = crate::fixtures::repo_root();

        let crates = workspace_members(&repo.join("Cargo.toml"));
        assert!(!crates.is_empty(),
                "the workspace roster read as {crates:?} — the members list did not parse");
        let mut offenders = Vec::new();
        let mut spawners = 0;
        for crate_dir in &crates {
            let root = repo.join(crate_dir);
            assert!(root.is_dir(), "{} is missing — this scan would silently cover \
                                    nothing instead of failing", root.display());
            for path in rust_sources(&root) {
                let src = std::fs::read_to_string(&path).unwrap_or_default();
                // `Command::new` is the only way either Command type gets built.
                if !src.contains("Command::new") {
                    continue;
                }
                // This module is the helper, and its own tests spawn children.
                if path.ends_with("spawn.rs") {
                    continue;
                }
                spawners += 1;
                if !src.contains("hide_console") {
                    offenders.push(path.strip_prefix(&repo).unwrap_or(&path).display().to_string());
                }
            }
        }
        assert!(offenders.is_empty(),
                "these start a child process without hiding its console window: {offenders:#?}");
        // Test sources count too. The floor sits below the real count, so only a scan
        // that stopped reaching the sources fails it, never a new spawn site.
        assert!(spawners >= 2, "only {spawners} spawn sites found across {crates:?}; \
                                the scan is not reaching them");
    }

    /// The `members` of the workspace at `manifest`, as directories relative to its own.
    ///
    /// A hand-written reader, because a test is no reason to give this crate a TOML
    /// parser. A manifest it cannot parse fails the assertion above with the list it
    /// read.
    fn workspace_members(manifest: &std::path::Path) -> Vec<String> {
        let text = std::fs::read_to_string(manifest).unwrap_or_default();
        // The assignment at column 0, because the comment above the array also uses the
        // word.
        let Some(rest) = text.split_once("\nmembers").map(|(_, r)| r) else { return Vec::new() };
        let Some(list) = rest.split_once('[').and_then(|(_, r)| r.split_once(']')) else {
            return Vec::new();
        };
        list.0.split('"').skip(1).step_by(2).map(str::to_string).collect()
    }

    /// Every `.rs` under a directory, skipping build output.
    fn rust_sources(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if p.file_name().is_some_and(|n| n == "target") {
                        continue;
                    }
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        out
    }
}
