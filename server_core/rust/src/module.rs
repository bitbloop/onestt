//! Finding a module's root, config file and built binary from the running executable.
//! No step looks in the working directory: it is the session's or the shell's, and a
//! `python/worker_stt.py` or `stt_server.toml` another party left there would run as
//! the user.
//!
//! Nor does a step take a directory or file another account owns. A binary unpacked under
//! `/tmp` has `/tmp` among its ancestors, where any account can create `stt/` or
//! `audio/`: a module found there runs its worker as the user, and its config sets the
//! address a server binds. So the walk up from the executable ends at the first directory
//! `is_trusted` refuses, and a module root, a config file and a server binary are each
//! taken only when every entry from the directory they were found in down to them passes
//! it. A path a setting names (`<NAME>_SERVER_CONFIG`, `module_dir`,
//! `<NAME>_SERVER_EXE`) is taken as named: whoever set it chose it. `docs/history.md`,
//! section "The probe takes nothing another account owns (2026-12-03)", has a run of the
//! same binaries before and after, against another account's `/tmp/stt` and `/tmp/audio`.

use std::path::{Component, Path, PathBuf};

use crate::ServerId;

/// The working directory, or an empty path if the OS will not say.
pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

/// Absolute, `..`-free form of `p`, without `std::fs::canonicalize`.
///
/// `canonicalize` returns a `\\?\`-prefixed path on Windows, and the prefix would reach a
/// worker's `PYTHONPATH` and every log line naming the path. This is purely lexical, so
/// the path need not exist, which the error naming a binary still to be built relies on.
pub fn absolutize(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { cwd().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => { out.pop(); }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Directories that might be the module root, in the order they are tried: each ancestor
/// of the executable and `<module>` inside it, since the workspace builds into
/// `<checkout>/target/<profile>/`. [`looks_like_root`] picks one, and the walk ends at
/// the first ancestor `is_trusted` refuses.
///
/// `_cwd` is not read; it stays so the public signature does not change.
pub fn candidates(id: &ServerId, _cwd: &Path, exe: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(exe) = exe {
        for dir in exe.ancestors().skip(1) {
            out.push(dir.to_path_buf());
            out.push(dir.join(id.module));
        }
    }
    out
}

/// [`candidates`] up to the first ancestor of `exe` that `trusted` refuses: a checkout the
/// executable was built in lies below that directory, and what sits in it, as `/tmp/stt`
/// beside an archive unpacked into `/tmp`, is another account's to place.
fn walk(id: &ServerId, exe: Option<&Path>, trusted: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = candidates(id, Path::new(""), exe);
    if let Some(exe) = exe
        && let Some(end) = out.iter().position(|c| exe.starts_with(c) && !trusted(c))
    {
        out.truncate(end);
    }
    out
}

/// Is `dir` this module's root? Its marker is there, and `dir` and every entry down to
/// the marker pass `is_trusted`.
pub fn looks_like_root(id: &ServerId, dir: &Path) -> bool {
    holds_marker(id, dir, &is_trusted)
}

/// [`looks_like_root`] with the judgement an argument.
fn holds_marker(id: &ServerId, dir: &Path, trusted: &dyn Fn(&Path) -> bool) -> bool {
    let marker = match id.marker {
        Some(m) => dir.join(m),
        None => dir.join(id.config_name()),
    };
    marker.is_file() && trusted_down(dir, &marker, trusted)
}

/// `dir` and every entry from it down to `path` inside it.
fn trusted_down(dir: &Path, path: &Path, trusted: &dyn Fn(&Path) -> bool) -> bool {
    path.ancestors().take_while(|p| p.starts_with(dir)).all(|p| trusted(p))
}

/// The module's root directory, absolute — or `None` if no candidate holds its marker
/// before the walk ends.
pub fn module_root(id: &ServerId) -> Option<PathBuf> {
    root_from(id, std::env::current_exe().ok().as_deref(), &is_trusted)
}

/// [`module_root`] with the executable and the judgement arguments.
fn root_from(id: &ServerId, exe: Option<&Path>, trusted: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    walk(id, exe, trusted)
        .into_iter()
        .find(|c| holds_marker(id, c, trusted))
        .map(|c| absolutize(&c))
}

/// Where the module's config file is: `<NAME>_SERVER_CONFIG`, else the copy in the
/// module root the walk over [`candidates`] finds, else the file name beside the running
/// executable, else beside the filesystem root. No step looks in the working directory,
/// and a blank variable counts as unset.
///
/// The copy in the root counts only when `is_trusted` passes it, and the name beside the
/// executable only when its directory passes and the file is absent or passes; otherwise
/// the name beside the filesystem root, where on Unix only root can create a file, is the
/// answer, as where the OS names no executable.
///
/// The last step is absolute because figment searches the working directory and each of
/// its parents for a relative name; an absent absolute file is an empty layer, so the
/// compiled defaults and the env overrides still apply.
pub fn config_path(id: &ServerId) -> String {
    if let Ok(p) = std::env::var(id.config_env())
        && !p.trim().is_empty()
    {
        return p;
    }
    config_from(id, std::env::current_exe().ok().as_deref(), &is_trusted)
}

/// [`config_path`] past its variable, with the executable and the judgement arguments.
fn config_from(id: &ServerId, exe: Option<&Path>, trusted: &dyn Fn(&Path) -> bool) -> String {
    let name = id.config_name();
    let dir = walk(id, exe, trusted)
        .into_iter()
        .find(|c| {
            let file = c.join(&name);
            holds_marker(id, c, trusted) && file.is_file() && trusted(&file)
        })
        .or_else(|| {
            exe.and_then(Path::parent)
                .filter(|dir| {
                    let file = dir.join(&name);
                    trusted(dir) && (!file.exists() || trusted(&file))
                })
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from("/"));
    absolutize(&dir).join(&name).to_string_lossy().into_owned()
}

/// The directory holding the file [`config_path`] resolved. Unlike [`module_root`] it
/// follows a config named by `<NAME>_SERVER_CONFIG`, which is how a process finds a
/// module it is not part of. Like [`config_path`], it looks in no working directory.
pub fn module_dir_from_config(id: &ServerId) -> PathBuf {
    let config = absolutize(Path::new(&config_path(id)));
    config.parent().unwrap_or(&config).to_path_buf()
}

/// The profile a binary was built in: the name of its parent directory, which is
/// `release` or `debug` for anything cargo produced.
fn exe_profile(exe: &Path) -> Option<String> {
    exe.parent().and_then(Path::file_name).map(|s| s.to_string_lossy().into_owned())
}

/// A module's built server binary: the path `named`, else the binary beside `exe` (one
/// workspace, one `target/`, or binaries copied out together), else
/// `<checkout>/target/<profile>/` through `module_dir`'s parent, `exe`'s profile first.
/// A probed binary counts only when `is_trusted` passes every entry from `exe`'s
/// directory, or from the checkout, down to it: a client starts what it finds.
///
/// Profile order matters where both are built: a debug binary starting a release server,
/// or the reverse, passes a live check against code that is not under test. `named` is
/// taken even when absent, so the client's error names what to build; `None` means
/// nothing is built and the caller turns auto-start off.
pub fn server_exe(
    id: &ServerId,
    module_dir: &Path,
    named: Option<String>,
    exe: Option<&Path>,
) -> Option<PathBuf> {
    exe_from(id, module_dir, named, exe, &is_trusted)
}

/// [`server_exe`] with the judgement an argument.
fn exe_from(
    id: &ServerId,
    module_dir: &Path,
    named: Option<String>,
    exe: Option<&Path>,
    trusted: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(p) = named
        && !p.trim().is_empty()
    {
        return Some(PathBuf::from(p));
    }
    let name = id.binary_file();
    let mut profiles = ["release", "debug"];
    if let Some(p) = exe.and_then(exe_profile)
        && let Some(i) = profiles.iter().position(|x| *x == p)
    {
        profiles.swap(0, i);
    }
    let beside = exe.and_then(Path::parent).map(|dir| (dir.to_path_buf(), dir.join(&name)));
    let checkout = module_dir.parent().map(Path::to_path_buf);
    beside
        .into_iter()
        .chain(profiles.iter().filter_map(|profile| {
            checkout.as_ref().map(|root| (root.clone(), root.join("target").join(profile).join(&name)))
        }))
        .find(|(from, c)| c.is_file() && trusted_down(from, c, trusted))
        .map(|(_, c)| c)
}

/// May the probe take this entry: one the running account owns, or one root owns with
/// neither the group nor the other write bit set, whoever runs. `/tmp` is root's and
/// every account writes into it, so it is refused; `/`, `/home` and `/usr/local/bin` are
/// not. An entry whose owner cannot be read is not taken. The entry is the one the OS
/// opens, links followed.
#[cfg(unix)]
fn is_trusted(entry: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    std::fs::metadata(entry).is_ok_and(|m| owner_trusted(m.uid(), m.mode(), euid))
}

/// The Unix rule of `is_trusted` over an entry's owner and mode and the effective uid.
/// Root's entries count by their mode even when root runs, since a root-owned directory
/// others can write into is theirs to plant in.
#[cfg(unix)]
fn owner_trusted(owner: u32, mode: u32, euid: u32) -> bool {
    if owner == 0 {
        mode & u32::from(libc::S_IWGRP | libc::S_IWOTH) == 0
    } else {
        owner == euid
    }
}

/// May the probe take this entry: its owner SID is this process's user, LocalSystem or
/// BUILTIN\Administrators, the owners an elevated or a service account's files carry, as
/// git's directory-ownership check judges a repository. Windows has no write bits beside
/// the owner, so the owner decides; `C:\`, which TrustedInstaller owns, ends the walk. An
/// entry whose owner cannot be read, or records none of the three, is not taken, so a FAT
/// volume, which keeps no owner, yields nothing to the probe.
#[cfg(windows)]
fn is_trusted(entry: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        IsValidSid, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };

    let wide: Vec<u16> = entry.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `wide` is NUL-terminated and outlives the call; the out-pointers are live
    // locals, and the three lists not asked for are null.
    let read = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if read != ERROR_SUCCESS {
        return false;
    }
    // SAFETY: `owner` is null or points into `descriptor`, which is freed after this.
    let trusted = !owner.is_null()
        && unsafe {
            IsValidSid(owner) != 0
                && (IsWellKnownSid(owner, WinLocalSystemSid) != 0
                    || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
                    || is_process_user(owner))
        };
    // SAFETY: GetNamedSecurityInfoW allocated `descriptor` for the caller to free, once.
    unsafe { LocalFree(descriptor) };
    trusted
}

/// Is `sid` the user this process's token runs as.
#[cfg(windows)]
fn is_process_user(sid: windows_sys::Win32::Security::PSID) -> bool {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo-handle GetCurrentProcess returns is always valid; `token` is a
    // live local.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut len = 0u32;
    // SAFETY: a null buffer of length 0 asks for the length alone; the call then fails
    // by design.
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len) };
    // u64s, so the buffer is aligned for the TOKEN_USER at its start.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `len` bytes.
    let read = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } != 0;
    // SAFETY: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) };
    // SAFETY: a successful read put a TOKEN_USER at the start of `buf`, its SID pointing
    // into `buf`, which lives to the end of the call.
    read && unsafe { EqualSid(sid, (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{MIC as NO_MARKER, STT as WITH_MARKER, repo_root as repo};

    #[test]
    fn absolutize_removes_dotdot_and_leaves_no_unc_prefix() {
        let here = cwd();
        let p = absolutize(Path::new("../stt/python"));
        assert!(p.is_absolute());
        assert!(!p.to_string_lossy().starts_with(r"\\?\"),
                "canonicalize's UNC prefix would reach PYTHONPATH and every log line: {}",
                p.display());
        assert!(!p.to_string_lossy().contains(".."), "{}", p.display());
        assert_eq!(p, here.parent().unwrap().join("stt").join("python"));
    }

    /// Rooted at the temp directory because that is absolute on every platform: on Linux
    /// `C:\a` is one relative component, and absolutize puts the cwd in front.
    #[test]
    fn absolutize_keeps_an_absolute_path_absolute() {
        let root = std::env::temp_dir();
        assert_eq!(absolutize(&root.join("a").join("b").join("..").join("c")),
                   root.join("a").join("c"));
    }

    /// The executable's ancestors and `<module>` in each, nearest first, and nothing off
    /// the working directory. `<ancestor>/<module>` finds a binary in the workspace
    /// `target/`, the ancestor itself one built inside the module. Rooted at the temp
    /// directory, as above.
    #[test]
    fn candidates_are_the_executables_ancestors_and_never_the_cwd() {
        let work = std::env::temp_dir().join("work");
        let repo = std::env::temp_dir().join("repo");
        let release = repo.join("target").join("release");
        let c = candidates(&WITH_MARKER, &work, Some(&release.join("stt_server.exe")));
        assert_eq!(c[..2], [release.clone(), release.join("stt")]);
        assert!(c.contains(&repo.join("stt")),
                "the module is the child of its own name under the checkout root: {c:?}");
        assert!(c.iter().all(|d| !d.starts_with(&work)), "the cwd is a candidate: {c:?}");

        let inside = repo.join("stt").join("rust").join("target").join("release").join("stt_server.exe");
        let c = candidates(&WITH_MARKER, &work, Some(&inside));
        assert!(c.contains(&repo.join("stt")),
                "and the module is an ancestor when the binary was built inside it: {c:?}");
    }

    /// A working directory with the module's marker and TOML in itself, its parent and its
    /// `stt/` contributes nothing: another party can leave those files in a directory the
    /// user runs in.
    #[test]
    fn a_foreign_cwd_resolves_nothing_without_the_executable() {
        let root = scratch("planted_cwd");
        let work = root.join("work");
        for dir in [root.clone(), work.clone(), work.join("stt")] {
            touch(&dir.join(WITH_MARKER.marker.unwrap()));
            touch(&dir.join(WITH_MARKER.config_name()));
            assert!(looks_like_root(&WITH_MARKER, &dir), "{}", dir.display());
        }
        let found = candidates(&WITH_MARKER, &work, None)
            .into_iter()
            .find(|c| looks_like_root(&WITH_MARKER, c));
        assert!(found.is_none(), "{found:?}");
    }

    /// With no `<NAME>_SERVER_CONFIG` and no module root, the config is the file name
    /// beside the running executable: absolute, so figment opens it and searches no
    /// directory for it.
    #[test]
    fn a_config_found_nowhere_is_an_absolute_path_beside_the_executable() {
        let nowhere = ServerId {
            module: "server_core_no_such_module",
            name: "server_core_no_such_module",
            ..NO_MARKER
        };
        let exe = std::env::current_exe().expect("the test binary has a path");
        let path = PathBuf::from(config_path(&nowhere));
        assert!(path.is_absolute(), "{}", path.display());
        assert_eq!(path, exe.parent().unwrap().join("server_core_no_such_module_server.toml"));
        assert!(!path.is_file(), "{}", path.display());
        assert_eq!(module_dir_from_config(&nowhere), exe.parent().unwrap());
    }

    /// A module with a Python half is identified by its worker script: a directory
    /// holding only a TOML of the right name is not the root.
    #[test]
    fn a_marker_is_what_proves_a_directory_is_the_root() {
        let empty = std::env::temp_dir().join("server_core_not_a_module");
        assert!(!looks_like_root(&WITH_MARKER, &empty));
        assert!(!looks_like_root(&NO_MARKER, &empty));

        assert!(looks_like_root(&WITH_MARKER, &repo().join("stt")),
                "{}", repo().join("stt").display());
        assert!(looks_like_root(&NO_MARKER, &repo().join("audio")),
                "{}", repo().join("audio").display());
        assert!(!looks_like_root(&WITH_MARKER, &repo().join("audio")),
                "the audio module holds no STT worker script");
    }

    /// The module is the directory holding the file `config_path` resolved, so one
    /// process can aim at another module by naming its config, as an MCP server does for
    /// the audio module.
    #[test]
    fn the_config_file_locates_the_module_that_owns_it() {
        let dir = module_dir_from_config(&NO_MARKER);
        assert!(dir.is_absolute(), "{}", dir.display());
        assert_eq!(dir, repo().join("audio"));
        assert!(dir.join(NO_MARKER.config_name()).is_file(), "{}", dir.display());
    }

    /// `None` means nothing is built anywhere and auto-start is off. A named path wins
    /// over the probe and is taken even when it is absent.
    #[test]
    fn the_binary_is_named_by_env_or_probed_under_the_checkout() {
        let empty = std::env::temp_dir().join("server_core_no_such_module");
        assert!(server_exe(&NO_MARKER, &empty, None, None).is_none());
        assert!(server_exe(&NO_MARKER, &empty, Some("  ".into()), None).is_none(),
                "an empty setting is not a path");

        let named = r"C:\somewhere\mic_server.exe";
        assert_eq!(server_exe(&NO_MARKER, &empty, Some(named.into()), None),
                   Some(PathBuf::from(named)));
    }

    /// The probe looks beside the running binary first and in the checkout's
    /// `target/<profile>/` after. A debug binary prefers the debug server when both
    /// exist, and a release binary the release server.
    #[test]
    fn the_probe_looks_beside_the_running_binary_then_under_the_checkout() {
        let root = scratch("probe");
        let module = root.join("audio");
        let profile_exe = |p: &str| root.join("target").join(p).join(NO_MARKER.binary_file());
        touch(&profile_exe("release"));
        touch(&profile_exe("debug"));

        // A binary beside this one wins over anything under the checkout.
        let beside = root.join("elsewhere").join(NO_MARKER.binary_file());
        touch(&beside);
        let ours = root.join("elsewhere").join("stt_mcp.exe");
        assert_eq!(server_exe(&NO_MARKER, &module, None, Some(&ours)), Some(beside));

        // Nothing beside us: the checkout's target, in our own profile first.
        let foreign = |p: &str| root.join("consumer").join(p).join("consumer.exe");
        assert_eq!(server_exe(&NO_MARKER, &module, None, Some(&foreign("debug"))),
                   Some(profile_exe("debug")));
        assert_eq!(server_exe(&NO_MARKER, &module, None, Some(&foreign("release"))),
                   Some(profile_exe("release")));
        assert_eq!(server_exe(&NO_MARKER, &module, None, None), Some(profile_exe("release")),
                   "with no executable to speak for a profile, release is the default order");
    }

    /// The module nearest the executable is passed over when another account owns it, a
    /// directory on the way to its marker, or the marker, and the walk goes on to the
    /// next. Over the same layout with every entry trusted, the nearest is taken.
    #[test]
    fn a_module_another_account_owns_is_passed_over() {
        let root = scratch("foreign_module");
        let exe = root.join("target").join("release").join(WITH_MARKER.binary_file());
        let marker = WITH_MARKER.marker.unwrap();
        let near = root.join("target").join("stt");
        let far = root.join("stt");
        touch(&near.join(marker));
        touch(&far.join(marker));

        assert_eq!(root_from(&WITH_MARKER, Some(&exe), &trusting(&root, &[])), Some(near.clone()));
        for planted in [near.clone(), near.join("python"), near.join(marker)] {
            let found = root_from(&WITH_MARKER, Some(&exe), &trusting(&root, &[planted.clone()]));
            assert_eq!(found, Some(far.clone()), "{} is another account's", planted.display());
        }
    }

    /// The walk ends at the first ancestor another account owns: a module above it is not
    /// looked at, one the user owns included. With that directory trusted, the module is
    /// found.
    #[test]
    fn the_walk_ends_at_the_first_directory_another_account_can_write() {
        let root = scratch("walk_ends");
        let shared = root.join("shared");
        let exe = shared.join("unpacked").join(NO_MARKER.binary_file());
        let module = root.join("audio");
        touch(&module.join(NO_MARKER.config_name()));

        assert_eq!(root_from(&NO_MARKER, Some(&exe), &trusting(&root, &[])), Some(module));
        assert_eq!(root_from(&NO_MARKER, Some(&exe), &trusting(&root, &[shared.clone()])), None,
                   "the walk went past {}", shared.display());
    }

    /// A config another account owns is not the one a server reads: the module root's copy
    /// gives way to the file beside the executable, and that file, or the executable's
    /// directory, to the name beside the filesystem root. With every entry trusted, the
    /// root's copy is read.
    #[test]
    fn a_config_another_account_owns_is_not_read() {
        let root = scratch("foreign_config");
        let release = root.join("target").join("release");
        let exe = release.join(WITH_MARKER.binary_file());
        let module = root.join("stt");
        let name = WITH_MARKER.config_name();
        touch(&module.join(WITH_MARKER.marker.unwrap()));
        touch(&module.join(&name));
        touch(&release.join(&name));
        let config = |foreign: &[PathBuf]| {
            PathBuf::from(config_from(&WITH_MARKER, Some(&exe), &trusting(&root, foreign)))
        };
        let filesystem_root = absolutize(Path::new("/")).join(&name);

        assert_eq!(config(&[]), module.join(&name));
        assert_eq!(config(&[module.join(&name)]), release.join(&name), "the root's copy");
        assert_eq!(config(&[module.join(&name), release.join(&name)]), filesystem_root,
                   "and the copy beside the executable");
        assert_eq!(config(&[release.clone()]), filesystem_root, "the executable's directory");
    }

    /// A client starts the server binary it finds, so one another account owns, or one in
    /// a directory it owns, is not found: beside the executable gives way to the
    /// checkout's `target/`, and that to nothing. With every entry trusted, the binary
    /// beside the executable is taken.
    #[test]
    fn a_server_binary_another_account_owns_is_not_taken() {
        let root = scratch("foreign_binary");
        let module = root.join("audio");
        let name = NO_MARKER.binary_file();
        let ours = root.join("elsewhere").join("stt_mcp");
        let beside = root.join("elsewhere").join(&name);
        let built = root.join("target").join("release").join(&name);
        touch(&beside);
        touch(&built);
        let found = |foreign: &[PathBuf]| {
            exe_from(&NO_MARKER, &module, None, Some(&ours), &trusting(&root, foreign))
        };

        assert_eq!(found(&[]), Some(beside.clone()));
        assert_eq!(found(&[beside.clone()]), Some(built.clone()), "beside the executable");
        assert_eq!(found(&[root.join("elsewhere")]), Some(built.clone()),
                   "the executable's directory");
        assert_eq!(found(&[beside.clone(), built.clone()]), None, "and under the checkout");
        assert_eq!(found(&[beside, root.join("target")]), None, "the checkout's target/");
    }

    /// The Unix rule over literal owners and modes. Root's entries count by their mode
    /// even when root runs, so `/tmp`, root's with mode 1777, is refused to every account.
    /// The running account's own entry counts whatever its mode: what others put in it is
    /// theirs, and judged on its own.
    #[cfg(unix)]
    #[test]
    fn root_counts_only_without_group_or_other_write() {
        const DIR: u32 = 0o040_000;
        const FILE: u32 = 0o100_000;
        for euid in [1000, 0] {
            assert!(owner_trusted(0, DIR | 0o755, euid), "/ as uid {euid}");
            assert!(owner_trusted(0, FILE | 0o644, euid), "a root file as uid {euid}");
            assert!(!owner_trusted(0, DIR | 0o1777, euid), "/tmp as uid {euid}");
            assert!(!owner_trusted(0, DIR | 0o775, euid), "group write as uid {euid}");
            assert!(!owner_trusted(0, DIR | 0o757, euid), "other write as uid {euid}");
        }
        assert!(owner_trusted(1000, DIR | 0o755, 1000), "the running account's own");
        assert!(owner_trusted(1000, DIR | 0o777, 1000), "its own, whatever the mode");
        assert!(!owner_trusted(1001, DIR | 0o755, 1000), "another account's");
        assert!(!owner_trusted(1000, DIR | 0o755, 0), "an account's, to root");
    }

    /// On the real filesystem: `/tmp`, root's and every account's to write into, is
    /// refused, and `/` and a directory this test made are taken.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_shared_temp_directory_is_not_trusted() {
        use std::os::unix::fs::MetadataExt;
        let tmp = std::fs::metadata("/tmp").expect("/tmp exists");
        assert!(tmp.uid() == 0 && tmp.mode() & 0o1777 == 0o1777,
                "this host's /tmp is not root's with mode 1777: owner {} mode {:o}",
                tmp.uid(), tmp.mode());
        assert!(!is_trusted(Path::new("/tmp")));
        assert!(is_trusted(Path::new("/")));
        let own = scratch("trusted_here");
        assert!(is_trusted(&own), "{}", own.display());
        assert!(!is_trusted(&own.join("absent")), "an entry with no owner to read");
    }

    /// A judgement that trusts the entries under `root` but `foreign`, which another
    /// account owns, and nothing above `root`, as a shared temp directory is not.
    fn trusting<'a>(root: &'a Path, foreign: &'a [PathBuf]) -> impl Fn(&Path) -> bool + 'a {
        move |p| p.starts_with(root) && !foreign.iter().any(|f| f == p)
    }

    /// A checkout root under the temp directory, named after the test that asked for it
    /// so two of them never collide.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("server_core_exe_probe_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temporary checkout root");
        dir
    }

    /// An empty file at `path`, parents included.
    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the fixture's parent directory");
        }
        std::fs::write(path, b"").expect("the fixture file");
    }
}
