//! Two documents checked against the files they describe: the Rust version `README.md`
//! names against the `rust-version` in `Cargo.toml`, and the crates
//! `THIRD_PARTY_NOTICES.md` names against `Cargo.lock`.
//!
//! These check what a reader is told. Which other check covers the rest of the notices
//! file is its section "Which half of this file is checked, and by what". No per-crate
//! `LICENSE` copy is checked: with `publish = false`, the root `LICENSE` is the only one.

use std::path::{Path, PathBuf};

/// `<repo>/stt/rust` → `<repo>`.
fn repo_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    assert!(root.join("Cargo.toml").is_file(), "no workspace manifest in {}", root.display());
    root
}

/// `rust-version` out of the root manifest's `[workspace.package]`, parsed as TOML so the
/// key is read from that table and not from wherever the word appears. `None` fails the
/// caller.
fn declared_rust_version(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let doc: toml::Value = text.parse().ok()?;
    let version = doc.get("workspace")?.get("package")?.get("rust-version")?;
    Some(version.as_str()?.to_string())
}

/// Every Rust version a document names. Spaces, `*` and backticks between the word and
/// the number are skipped, for the README's `**Rust 1.92**`. A "Rust" with no number is
/// prose about the language, and a closing period is not part of the number.
fn rust_versions_named(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices("Rust") {
        let tail = &text[at + "Rust".len()..];
        let tail = tail.trim_start_matches([' ', '*', '`']);
        let number: String = tail
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if number.starts_with(|c: char| c.is_ascii_digit()) && number.contains('.') {
            found.push(number.trim_end_matches('.').to_string());
        }
    }
    found
}

/// `README.md` names at least one Rust version, and every one it names is the
/// `rust-version` cargo enforces.
#[test]
fn the_readme_shows_the_rust_version_the_manifest_declares() {
    let root = repo_root();

    let manifest = root.join("Cargo.toml");
    let declared = declared_rust_version(&manifest).unwrap_or_else(|| {
        panic!(
            "no rust-version in {} — that line is the floor this test compares against, \
             so its absence is the failure and not a reason to skip",
            manifest.display()
        )
    });

    let readme_path = root.join("README.md");
    let readme = std::fs::read_to_string(&readme_path)
        .unwrap_or_else(|e| panic!("{}: {e}", readme_path.display()));

    let shown = rust_versions_named(&readme);
    assert!(
        !shown.is_empty(),
        "{} names no Rust version at all: a reader is told nothing about the floor, and \
         this test would otherwise pass by finding nothing to disagree with",
        readme_path.display()
    );
    for version in &shown {
        assert_eq!(
            version, &declared,
            "{} tells a reader Rust {version}, Cargo.toml declares {declared} \
             (every version the README names: {shown:?})",
            readme_path.display()
        );
    }
}

/// `rust_versions_named` tells a version from the language's name.
#[test]
fn prose_about_the_language_is_not_read_as_a_version() {
    assert_eq!(rust_versions_named("* **Rust 1.88** or newer"), ["1.88"]);
    assert_eq!(rust_versions_named("Rust 1.88."), ["1.88"]);
    assert_eq!(rust_versions_named("`Rust 1.88`"), ["1.88"]);
    // Ways README.md uses the word without a version.
    assert!(rust_versions_named("in Rust, in the process that owns the microphone").is_empty());
    assert!(rust_versions_named("Everything else\nis Rust.").is_empty());
    assert!(rust_versions_named("`mic_server` and every client are Rust alone.").is_empty());
    assert!(rust_versions_named("the worker's environment, the Rust API, every knob").is_empty());
    // Two claims that disagree are both reported, so the assertion above names them.
    assert_eq!(
        rust_versions_named("**Rust 1.88** … elsewhere Rust 1.91 …"),
        ["1.88", "1.91"]
    );
}

// ── The notices file, against the lock it describes ─────────────────────────────

/// Every package name in a `Cargo.lock`, in file order with repeats. Parsed as TOML so
/// only `[[package]]` names count; a lock that does not parse gives an empty list, which
/// the caller's floor fails.
fn lock_package_names(lock: &str) -> Vec<String> {
    let Ok(doc) = lock.parse::<toml::Value>() else {
        return Vec::new();
    };
    let Some(packages) = doc.get("package").and_then(toml::Value::as_array) else {
        return Vec::new();
    };
    packages
        .iter()
        .filter_map(|p| Some(p.get("name")?.as_str()?.to_string()))
        .collect()
}

/// Whether `text` names `crate_name` as a whole word: no `[A-Za-z0-9_-]` on either side,
/// or `ort` would be found in `portable-atomic` and `syn` in `sync_wrapper`.
fn document_names(text: &str, crate_name: &str) -> bool {
    fn part_of_a_name(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_' || c == '-'
    }

    let mut from = 0;
    while let Some(hit) = text[from..].find(crate_name) {
        let start = from + hit;
        let end = start + crate_name.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(part_of_a_name) && !after.is_some_and(part_of_a_name) {
            return true;
        }
        // Crate names are ASCII, so the byte after a match's first byte is a boundary.
        from = start + 1;
    }
    false
}

/// Every crate in `Cargo.lock` is named in `THIRD_PARTY_NOTICES.md`, and a failure lists
/// the missing ones. Named, not licensed: `cargo deny check licenses` checks licences.
#[test]
fn the_notices_file_names_every_crate_in_the_lock() {
    let root = repo_root();

    let lock_path = root.join("Cargo.lock");
    let lock = std::fs::read_to_string(&lock_path)
        .unwrap_or_else(|e| panic!("{}: {e}", lock_path.display()));
    let notices_path = root.join("THIRD_PARTY_NOTICES.md");
    let notices = std::fs::read_to_string(&notices_path)
        .unwrap_or_else(|e| panic!("{}: {e}", notices_path.display()));

    let mut crates = lock_package_names(&lock);
    crates.sort();
    crates.dedup();

    // Fails a parse that found nothing. With tokio, axum and ort in it, this workspace
    // cannot resolve fewer than 50 packages.
    assert!(
        crates.len() >= 50,
        "{} parsed as {} package names, which means the reader stopped working rather \
         than that the tree got small",
        lock_path.display(),
        crates.len()
    );

    let missing: Vec<&str> = crates
        .iter()
        .map(String::as_str)
        .filter(|name| !document_names(&notices, name))
        .collect();

    assert!(
        missing.is_empty(),
        "{} names {} of the {} crates in {}, and not these: {missing:?}\n\
         A dependency reached the lock without the notices file learning about it. \
         `cargo deny check bans licenses sources` answers whether its licence is allowed; \
         only this test answers whether a reader is told the crate is there. The fix is \
         the roster under `### Every crate in Cargo.lock`, regenerated with the two \
         commands the `## Rust dependencies` section above it names.",
        notices_path.display(),
        crates.len() - missing.len(),
        crates.len(),
        lock_path.display()
    );
}

/// A name inside a longer word is not a mention.
#[test]
fn a_crate_name_inside_a_word_is_not_a_mention() {
    // The ways the notices file writes a crate name.
    assert!(document_names("| `ryu` | `Apache-2.0 OR BSL-1.0` |", "ryu"));
    assert!(document_names(
        "**Apache-2.0 only** — `cpal`, `rmcp`, `rmcp-macros`, `sync_wrapper`,",
        "rmcp-macros"
    ));
    assert!(document_names("`openssl-probe`, `ort`, `ort-sys`,", "ort"));
    assert!(document_names("take MIT. macOS-only, through `cpal`", "cpal"));
    assert!(document_names("syn", "syn"));

    // Pairs this tree's own lock and notices file hold.
    assert!(!document_names("`pin-project-lite`, `portable-atomic`,", "ort"));
    assert!(!document_names("`wasm-bindgen-macro-support`, `web-sys`", "ort"));
    assert!(!document_names("One binary in `target/` is not a crate", "tar"));
    assert!(!document_names("`sync_wrapper`", "syn"));
    assert!(!document_names("`tokio-tungstenite`", "tokio"));
    assert!(!document_names("`stt_core_extra`", "stt_core"));
    assert!(!document_names("nothing here names it", "cpal"));
}
