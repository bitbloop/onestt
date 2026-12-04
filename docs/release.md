# Releasing

One artefact leaves this repository, one way: the four binaries, built on a tag.

There is no crates.io publish and no PyPI upload. `Cargo.toml` sets `publish = false` and
the four crates depend on each other by `path`, which no registry accepts; the two Python
distributions (`stt-worker`, `worker-proto`) are not built for an index. The product is the
repository: the install routes are `git clone` and `cargo install --path`, both in
[README.md](../README.md#install), and the archive a tag builds is for someone who would
rather not compile.

Every step below except the upload was run from a checkout, on Windows and on Linux in an
ubuntu:24.04 container, and since `ort` 2.0.0-rc.15 the Linux leg again (*The local
equivalent of every `run:` line*). The upload needs a GitHub release to attach to; the
whole workflow, upload included, ran on GitHub's two runners for `v1.0.1` and with rc.15.

## What a tag does

```bash
git tag v1.0.0
git push origin v1.0.0
```

`.github/workflows/release.yml` triggers on `v[0-9]+.*` and on nothing else, builds on
`ubuntu-latest` and `windows-latest` with `fail-fast: false`, and attaches **one archive per
platform** to the GitHub release:

| | |
|---|---|
| `onestt-<tag>-x86_64-pc-windows-msvc.zip` | `stt_server.exe`, `stt_mcp.exe`, `onestt.exe`, `mic_server.exe`, **`DirectML.dll`**, `LICENSE`, `README.md`, `THIRD_PARTY_NOTICES.md` |
| `onestt-<tag>-x86_64-unknown-linux-gnu.tar.gz` | the same four binaries and the same three documents, with no sidecar (see *What the Linux archive needs*) |

with a `.sha256` beside each. Everything sits inside one leading directory named after the
archive, so unpacking leaves one directory, not loose files. The target triple in the name
is the runner's own (`rustc -vV`), not a constant.

The four binaries ship together because the two clients start or reach the servers beside
them: `onestt` on a cold machine starts the `stt_server` beside it and exits `3` if it
cannot, and `stt_mcp` is a client of both servers.

**What the archive does not carry.** No `stt_server.toml`, no `mic_server.toml`, no
`python/worker_stt.py`, no `stt/requirements.txt`. Measured on the archive built by hand
from these steps, unpacked outside any checkout, on both platforms:

* `mic_server` works as it stands. With no TOML beside it, it logs `config` and the
  path beside the binary where one would be, and runs on the module's compiled defaults,
  which is what the shipped `audio/mic_server.toml` gives anyway, since it overrides
  nothing. On Linux it also needs the machine's ALSA library; *What the Linux archive
  needs* has what happens without it.
* `stt_server` **refuses**, naming the file it looked for:
  `no worker script at …\python/worker_stt.py: set module_dir in …\stt_server.toml or
  STT_SERVER__MODULE_DIR in the environment, to the checkout's stt/ directory — the one
  holding python/worker_stt.py`, with `/` for the `\` on Linux. An installed `stt_server`
  refuses the same way, for the same reason, and [README.md](../README.md#install) states
  it. The archive is the four binaries; the worker comes from a checkout.
* `onestt --version` answers `onestt 1.0.2`.

**What the Windows archive assumes about the machine.** All four executables import
`VCRUNTIME140.dll`, and `mic_server.exe` also imports `MSVCP140.dll`, `MSVCP140_1.dll` and
`VCRUNTIME140_1.dll`: the MSVC redistributable, which is not in the archive and is not this
tree's to ship. A machine with a recent Visual Studio, a game or a Python build has it; a
bare Windows install may not, and the failure is a loader failure with no log, as
[docs/history.md](history.md#gotchas) describes for a missing `DirectML.dll`. This is read
from the import tables; it has not been tried on such a machine.

## The local equivalent of every `run:` line

Every `run:` line in `release.yml` has been run outside a runner, with the two variables a
runner supplies, `GITHUB_REF_NAME` and `RUNNER_OS`, set by hand: the Windows leg's on the
machine that wrote the file, before it was written, and the Linux leg's in the ubuntu:24.04
container on 2026-11-07. `ci.yml`'s header says the same of its own `run:` lines.
`--locked` joined the two builds on 2026-11-21, and both ran with it on Linux, in an Ubuntu
24.04 container with Rust 1.99.1, leaving `Cargo.lock` as it was; the lock is one file for
both platforms, and the Windows builds first ran with the flag on `windows-latest`, for
`v1.0.1`. With `ort` 2.0.0-rc.15,
on 2026-12-04, the Linux leg's lines ran again as written, from both builds to the
checksum, in `rust:1-trixie` with `libasound2-dev` on Rust 1.100.0, and the unpacked
`mic_server` started, listened and stopped on `SIGTERM` with exit 0. The same day, on
`windows-latest` with Rust 1.100.1, the Windows leg's lines ran from both builds to the
upload, staging `mic_server.exe` at 28,740,096 bytes beside `DirectML.dll` at 18,527,776.

The lines below are the workflow's, in order, for either leg from the checkout's root in
Bash (Git Bash on Windows). On a clean Ubuntu the Linux leg also needs what
[README.md](../README.md#requirements) names to build `mic_server`, which the runner's image
already holds:

```bash
# what a runner supplies
GITHUB_REF_NAME=v1.0.0
RUNNER_OS=Linux                      # Windows on the Windows leg

# the two release builds
cargo build --release --locked --features server,mcp,cli --manifest-path stt/rust/Cargo.toml
cargo build --release --locked --features server --bin mic_server --manifest-path audio/rust/Cargo.toml

# what ort left beside them
ls -l target/release | grep -v '\.d$' | grep -v '\.pdb$'

# stage: four binaries, the sidecar on Windows, three documents
tag="${GITHUB_REF_NAME}"
target="$(rustc -vV | sed -n 's/^host: //p')"
STAGE_DIR="onestt-${tag}-${target}"
ext=""
[ "$RUNNER_OS" = "Windows" ] && ext=".exe"
mkdir -p "$STAGE_DIR"
for b in stt_server stt_mcp onestt mic_server; do
  cp "target/release/${b}${ext}" "$STAGE_DIR/"
done
if [ "$RUNNER_OS" = "Windows" ]; then
  cp target/release/DirectML.dll "$STAGE_DIR/"
fi
cp LICENSE README.md THIRD_PARTY_NOTICES.md "$STAGE_DIR/"
ls -l "$STAGE_DIR"

# pack and checksum
if [ "$RUNNER_OS" = "Windows" ]; then
  ARCHIVE="${STAGE_DIR}.zip"
  powershell -NoProfile -Command "Compress-Archive -Path '${STAGE_DIR}' -DestinationPath '${ARCHIVE}' -CompressionLevel Optimal"
else
  ARCHIVE="${STAGE_DIR}.tar.gz"
  tar czf "$ARCHIVE" "$STAGE_DIR"
fi
sha256sum "$ARCHIVE" > "${ARCHIVE}.sha256"
cat "${ARCHIVE}.sha256"
```

`--manifest-path` is needed because the workspace root is virtual, so a build there
selects all four members and applies `--features` to each. `audio_core` is then built with
its default `capture`, and that is the `audio_core` `stt_core` links, so `cpal` comes in.
There are two build invocations for the reason the gate, the eleven test commands CI runs,
has ten Rust invocations and not one
([CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green)): one build would unify
`audio_core`'s `capture` into the `audio_core` that `stt_mcp` links.

`Compress-Archive` and not `7z`, because it is the zip writer on both the Windows runner and
the machine these lines were run on; `sha256sum` and not `certutil`, because it is in Git
Bash and in coreutils, so one line serves both legs.

The staged directory and the archive land at the root of the checkout, where the workflow
stages them; `.gitignore` has a line for `onestt-v*` so a local run leaves no untracked
files.

**The sha256 identifies a build, not a source tree.** A zip carries timestamps, so two runs
of these lines over the same commit produce two archives with different hashes (measured
twice, minutes apart). The checksum is for checking a download, not a reproducibility
claim.

## Why the archive is written by hand and not by an action

`taiki-e/upload-rust-binary-action` does this job for a single package. It does not fit
this tree, for two reasons:

1. **Two packages, two manifests, two feature sets.** Three binaries are `stt_core`'s and
   the fourth is `audio_core`'s. The action takes one `manifest-path` and one `features`
   list per invocation, so it would need two invocations and produce two archives per
   platform, where one archive per platform is the goal.
2. **`DirectML.dll` is not a file of this repository.** `ort-sys` links onnxruntime
   statically and DirectML dynamically, and its build script places that library in
   `target/release/` from ort's download cache, as a symlink where the build may create
   one and a copy where it may not. The action's `include:` names files of the checkout.

So the archive is built by `run:` lines, which have local equivalents, and only the upload
is an action (`softprops/action-gh-release`).

## What the Linux archive needs

No sidecar. `release.yml`'s Linux lines (both builds, the listing, the staging and the
pack) ran on 2026-12-04, with `ort` 2.0.0-rc.15, in `rust:1-trixie` holding what the
workflow's steps install (stable Rust 1.100.0, `libasound2-dev`), and the listing step
printed these files (mode, size, name) beside the `build`, `examples` and `incremental`
directories; Cargo 1.100 leaves no `deps` there:

```
-rw-r--r--  2909686 libstt_core.rlib
-rwxr-xr-x 37457440 mic_server
-rwxr-xr-x  5642632 onestt
-rwxr-xr-x  8023824 stt_mcp
-rwxr-xr-x  5123088 stt_server
```

No shared object, as `ort-sys` predicts: it emits
`cargo:rustc-link-lib=static=onnxruntime` on both targets, so the runtime is inside
`mic_server`. For `x86_64-pc-windows-msvc`, `ort-sys` 2.0.0-rc.15's build script asks for
`DirectML`, `D3D12`, `DXGI`, `DXCORE`, `dxguid` and `shell32`, read from its output on
2026-12-04 (rc.10 asked for the same without `shell32`), and DirectML is the one of them
shipped beside the binary. So the staging step has no Linux line, and the Windows sidecar
is the only one; [docs/history.md](history.md#gotchas) has why it ships beside
`mic_server.exe`, and
[the 2026-12-04 section](history.md#silero-on-ort-200-rc15-for-cargo-1100s-build-directory-2026-12-04)
has the 1.0.0 tree's `mic_server` beside this one, built in the same container.

What the Linux binaries need from the machine, read with `readelf -d` and `objdump -T` and
run from the unpacked archive:

* **`mic_server` needs ALSA's runtime library, `libasound.so.2`** (`libasound2t64` on
  Ubuntu 24.04, `libasound2` before it), and `libstdc++.so.6`. It is the Linux counterpart
  of the MSVC redistributable above: a library of the machine, not this tree's to ship. A
  bare `ubuntu:24.04` image has libstdc++ and no ALSA, and there the loader refuses before
  `main`: `error while loading shared libraries: libasound.so.2: cannot open shared object
  file`, exit 127. With the library present, the unpacked `mic_server` logs `config` and
  the path of `mic_server.toml` beside it, binds, and stops on `SIGTERM` with its sessions
  closed.
* **The three `stt_core` binaries need libc, libm, libgcc_s and the loader alone**, which
  every glibc system has.
* **glibc 2.34 or newer**, the newest version any of the four requires. The three
  `stt_core` binaries also hold weak references to 2.39 (`pidfd_spawnp` and
  `pidfd_getpid`, which Rust's standard library links weakly): on Debian 12, glibc 2.36,
  they run, after the loader prints one line to stderr, ``weak version `GLIBC_2.39' not
  found``. No glibc older than 2.34 was run; that floor is read from the version table.

The libraries are the 2026-12-04 build's, and `mic_server`'s is the list the 1.0.0 tree's
gives; the glibc floor was read from the 2026-11-07 build, in ubuntu:24.04 before rc.15,
and not read again. A tag builds on the runner's image, whose glibc and toolchain may
differ, and the listing step prints that build's own result.

## The licence gate

Two checks and one person cover the three parts of `THIRD_PARTY_NOTICES.md`, and a third
check covers the Rust floor `README.md` states. The table in the notices file is the
authority for that file; in short:

| half | held by |
|---|---|
| Rust licences are allow-listed | `cargo deny check bans licenses sources` over `deny.toml`, run by `.github/workflows/deny.yml` |
| the notices file names every crate in `Cargo.lock` | `the_notices_file_names_every_crate_in_the_lock` in `stt/rust/tests/published_promises.rs` |
| [README.md](../README.md#requirements) states the Rust floor the manifest publishes | `the_readme_shows_the_rust_version_the_manifest_declares` in `stt/rust/tests/published_promises.rs` |
| the Python packages, the ONNX Runtime this build downloads and the two model licences | a person, because no Rust tool reads a `pip` environment |

Locally, the first is one command with a cargo-deny on PATH:

```bash
cargo deny check bans licenses sources
```

It is not in `ci.yml` because it checks the dependency graph, not the code, and GitHub's
path filters apply to a whole workflow, not to a job.

## Before a tag

* The eleven gate commands green: [CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green)
  has them, and CI runs the same eleven on both platforms.
* `cargo deny check bans licenses sources` green.
* If `Cargo.lock` moved, the roster in `THIRD_PARTY_NOTICES.md` regenerated. The test above
  names any crate it misses.
* `CHANGELOG.md` has the version with a date instead of `unreleased`.
* The `version` in `stt/rust/Cargo.toml` **and** in `audio/rust/Cargo.toml` agrees with the
  tag, which is `v` plus that version. Nothing checks this. The two are set per package,
  not inherited from `[workspace.package]`; if they ever differ, the tag is the
  repository's version.
* The archive built by hand from the lines above, unpacked outside the checkout, and
  `mic_server` started from it: the one check that the shipped archive runs away from
  the machine that built it.
* The documented steps typed on a clean machine:
  [docs/history.md](history.md#every-documented-step-typed-on-a-clean-machine-2026-12-03)
  has the last run, every line with its exit code and output, and the three it could not
  type: the clone from `https://github.com/bitbloop/onestt`, which answered 404 before the
  repository was published; the Windows legs, which are CI's `windows-latest` runs of
  `ci.yml` and `release.yml`; and every step that needs a capture device.
