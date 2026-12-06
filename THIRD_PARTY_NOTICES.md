# Third-party notices

This project is MIT (see [LICENSE](LICENSE)). One file here is vendored, the Silero VAD
model `audio/rust/src/silero_vad.onnx` (see "Model terms"); `cargo` and `pip` fetch every
dependency, and a build downloads a prebuilt ONNX Runtime. This file names what each
brings in and under which licence.

In short:

- **The Rust side is MIT / Apache-2.0**, with the exceptions listed below, none of them
  copyleft.
- **The Python side is small and permissive**, and has no torch. `stt/requirements.txt`
  resolves to 24 distributions and about 415 MB of `site-packages`, pip's own 13 MB not
  counted, measured in a fresh venv on Linux x86_64 with Python 3.12 on 2026-12-03.
- **The repository holds one of the two models**, and both are MIT. Whisper is
  downloaded; Silero's `silero_vad.onnx` is in `audio/rust/src/`, and `mic_server` embeds
  it, so the archive a tag builds ships it too.
- **The ONNX Runtime download is not a crate**, so no Rust tool sees it; on Windows it puts
  `DirectML.dll` beside the executables. See "The ONNX Runtime, which is not a crate".

## Which half of this file is checked, and by what

| what | who holds it | where |
|---|---|---|
| **Rust licences** — every crate resolves to an allow-listed SPDX expression | `cargo deny check bans licenses sources` | `deny.toml`, run by `.github/workflows/deny.yml` |
| **Rust coverage** — that this file names every crate in `Cargo.lock` | a test, failing by name | `stt/rust/tests/published_promises.rs::the_notices_file_names_every_crate_in_the_lock`, run by every `cargo test -p stt_core` the gate (the eleven test commands CI runs) names |
| **The Python packages, the ONNX Runtime download and the model terms** | a person | no Rust tool reads a `pip` environment, a build-time download or a model card |

The coverage test asks only whether each name in the lock appears in this file; it does
not check a licence or regenerate the roster. Neither check answers whether the licence a
crate declares is the one its source carries: this file records what `cargo metadata`
reads from the published manifests.

## Rust dependencies

Measured from the tree's `Cargo.lock` when this file was written:

```
cargo tree --all-features -e normal --prefix none      # 168 crate versions linked, on Windows
cargo metadata --all-features --format-version 1       # their `license` fields
```

The 168 and the table below are the Windows target's, which `--target
x86_64-pc-windows-msvc` gives from any host. On Linux x86_64 the same `cargo tree` links
161 versions under 154 names (measured 2026-12-06): the fifteen `windows*` versions drop
out and eight Linux crates, `alsa` and `rustix` among them, come in.

| crates | licence |
|---|---|
| 105 | `MIT OR Apache-2.0` |
| 38 | `MIT` |
| 6 | `Apache-2.0 OR MIT` (the same pair, written the other way round) |
| 5 | `Apache-2.0` |
| 4 | `MIT/Apache-2.0` (the same pair, old syntax) |
| 3 | `Unlicense OR MIT` |
| 2 | `(MIT OR Apache-2.0) AND Unicode-3.0` |
| 1 | `Apache-2.0/MIT` |
| 1 | `Apache-2.0 OR BSL-1.0` |
| 1 | `BSD-2-Clause OR Apache-2.0 OR MIT` |
| 1 | `MIT AND BSD-3-Clause` |
| 1 | `Zlib OR Apache-2.0 OR MIT` |

The count is of crate *versions*, which is what a licence attaches to: eight names
(`base64`, `block-buffer`, `cpufeatures`, `crypto-common`, `digest`, `getrandom`, `syn`,
`windows-sys`) are linked at two versions each, so 168 versions are 160 names. Four of
them are this repository's own crates and are covered by `LICENSE`.

### Every crate whose licence is not the plain `MIT OR Apache-2.0` pair

**Apache-2.0 only** — `cpal`, `rmcp`, `rmcp-macros`, `sync_wrapper`,
`unicode-general-category`, and two build dependencies off the linked list: `lzma-rust2`,
which unpacks the ONNX Runtime archive, and on Linux `openssl`.
Apache-2.0 asks that a `NOTICE` file, where one is present, travel with a redistribution.
A source distribution of this project redistributes none of these crates; a binary
distribution should carry their text from the versions `Cargo.lock` pins.

**Other combinations**

| crate | licence | note |
|---|---|---|
| `ryu` | `Apache-2.0 OR BSL-1.0` | Boost Software Licence as the alternative |
| `zerocopy`, `zerocopy-derive` | `BSD-2-Clause OR Apache-2.0 OR MIT` | take MIT |
| `num_enum`, `num_enum_derive` | `BSD-3-Clause OR MIT OR Apache-2.0` | take MIT |
| `mach2` | `BSD-2-Clause OR MIT OR Apache-2.0` | take MIT |
| `aho-corasick`, `byteorder`, `jiff`, `jiff-core`, `jiff-static`, `memchr`, `winapi-util` | `Unlicense OR MIT` | take MIT |
| `same-file`, `walkdir` | `Unlicense/MIT` | the same, old syntax |
| `r-efi` | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | take MIT. The one copyleft alternative anywhere in the graph, and it is an alternative |
| `matchit` | `MIT AND BSD-3-Clause` | both apply; the BSD-3 part is the router table it was derived from |
| `unicode-ident`, `unicode-normalization` | `(MIT OR Apache-2.0) AND Unicode-3.0` | the Unicode data tables carry Unicode's own terms |
| `hmac-sha256` | `ISC` | no alternative offered; a permissive licence of MIT's kind. A build dependency of `ort-sys`, which checks a downloaded archive's hash |
| `webpki-root-certs` | `CDLA-Permissive-2.0` | a bundle of root certificates, so data rather than code. Same origin: `ort-sys` fetches over TLS |
| `bytemuck`, `dispatch2`, `objc2-audio-toolbox`, `objc2-avf-audio`, `objc2-core-audio`, `objc2-core-audio-types`, `objc2-core-foundation` | `Zlib OR Apache-2.0 OR MIT` | take MIT. macOS-only, through `cpal` |
| `tinyvec` | `Zlib OR Apache-2.0 OR MIT` | take MIT |
| `linux-raw-sys`, `rustix`, `wasi`, `wasip2`, `wit-bindgen` | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | take MIT |

The two commands above regenerate this section and the roster below after a dependency
change.

### Every crate in `Cargo.lock`

This list is what `Cargo.lock` **resolves**, 291 versions under 267 names, which is more
than the linked counts above: a lock carries every platform's crates (`objc2-*` and
`coreaudio-rs` for macOS, `ndk` and `jni` for Android, `wasm-bindgen` for the web), the
build dependencies that fetch, check and unpack the ONNX Runtime (`ureq`, `native-tls`,
`openssl`, `hmac-sha256`, `lzma-rust2`), and the dev-dependencies (`regex`, `walkdir`)
that never reach a shipped binary. The roster follows the lock because a dependency change
edits the lock, and a crate that builds only on another platform still has a licence.
Four of the names below are this repository's own crates and are covered by `LICENSE`.

Grouped by the `license` field each package's own manifest declares, keyed by the names in
the lock:

**`MIT OR Apache-2.0`** (143)

> `anstyle`, `base64`, `bitflags`, `block-buffer`, `bumpalo`, `cc`, `cfg-if`, `chrono`, `clap`, `clap_builder`, `clap_derive`, `clap_lex`, `core-foundation`, `core-foundation-sys`, `cpufeatures`, `crossbeam-utils`, `crypto-common`, `dasp_sample`, `digest`, `dyn-clone`, `errno`, `figment`, `find-msvc-tools`, `form_urlencoded`, `fs4`, `futures`, `futures-channel`, `futures-core`, `futures-executor`, `futures-io`, `futures-macro`, `futures-sink`, `futures-task`, `futures-util`, `getrandom`, `hashbrown`, `heck`, `http`, `httparse`, `httpdate`, `hybrid-array`, `itoa`, `jni-sys`, `jni-sys-macros`, `js-sys`, `lazy_static`, `libc`, `lock_api`, `log`, `mime`, `native-tls`, `ndarray`, `ndk`, `ndk-context`, `ndk-sys`, `num-complex`, `num-derive`, `num-integer`, `num-traits`, `once_cell`, `openssl-probe`, `ort`, `ort-sys`, `parking_lot`, `parking_lot_core`, `pastey`, `pear`, `pear_codegen`, `percent-encoding`, `pkg-config`, `ppv-lite86`, `proc-macro-crate`, `proc-macro2`, `quote`, `rand`, `rand_chacha`, `rand_core`, `ref-cast`, `ref-cast-impl`, `regex-automata`, `regex-syntax`, `rustls-pki-types`, `rustversion`, `scopeguard`, `security-framework`, `security-framework-sys`, `serde`, `serde_core`, `serde_derive`, `serde_derive_internals`, `serde_json`, `serde_path_to_error`, `serde_spanned`, `sha1`, `sha2`, `shlex`, `signal-hook-registry`, `smallvec`, `socket2`, `syn`, `tempfile`, `thiserror`, `thiserror-impl`, `thread_local`, `toml`, `toml_datetime`, `toml_edit`, `toml_parser`, `toml_write`, `tungstenite`, `typenum`, `uncased`, `ureq`, `ureq-proto`, `utf8-zero`, `wasm-bindgen`, `wasm-bindgen-futures`, `wasm-bindgen-macro`, `wasm-bindgen-macro-support`, `wasm-bindgen-shared`, `web-sys`, `windows`, `windows-collections`, `windows-core`, `windows-future`, `windows-implement`, `windows-interface`, `windows-link`, `windows-numerics`, `windows-result`, `windows-strings`, `windows-sys`, `windows-targets`, `windows-threading`, `windows_aarch64_gnullvm`, `windows_aarch64_msvc`, `windows_i686_gnu`, `windows_i686_gnullvm`, `windows_i686_msvc`, `windows_x86_64_gnu`, `windows_x86_64_gnullvm`, `windows_x86_64_msvc`, `yansi`

**`MIT`** (48)

> `alsa-sys`, `audio_core`, `axum`, `axum-core`, `block2`, `bytes`, `combine`, `darling`, `darling_core`, `darling_macro`, `data-encoding`, `generic-array`, `http-body`, `http-body-util`, `hyper`, `hyper-util`, `matchers`, `mio`, `nu-ansi-term`, `objc2`, `objc2-encode`, `objc2-foundation`, `onestt_server_core`, `onestt_worker_core`, `openssl-sys`, `redox_syscall`, `schannel`, `schemars`, `schemars_derive`, `sharded-slab`, `slab`, `strsim`, `stt_core`, `tokio`, `tokio-macros`, `tokio-tungstenite`, `tokio-util`, `tower`, `tower-layer`, `tower-service`, `tracing`, `tracing-attributes`, `tracing-core`, `tracing-log`, `tracing-subscriber`, `valuable`, `winnow`, `zmij`

**`MIT/Apache-2.0`** (17)

> `coreaudio-rs`, `foreign-types`, `foreign-types-shared`, `ident_case`, `jni`, `matrixmultiply`, `openssl-macros`, `proc-macro2-diagnostics`, `rawpointer`, `ringbuf`, `serde_urlencoded`, `socks`, `vcpkg`, `version_check`, `winapi`, `winapi-i686-pc-windows-gnu`, `winapi-x86_64-pc-windows-gnu`

**`Apache-2.0 OR MIT`** (14)

> `atomic-waker`, `autocfg`, `base64ct`, `const-oid`, `der`, `equivalent`, `fastrand`, `indexmap`, `pem-rfc7468`, `pin-project-lite`, `portable-atomic`, `portable-atomic-util`, `uuid`, `zeroize`

**`Zlib OR Apache-2.0 OR MIT`** (8)

> `bytemuck`, `dispatch2`, `objc2-audio-toolbox`, `objc2-avf-audio`, `objc2-core-audio`, `objc2-core-audio-types`, `objc2-core-foundation`, `tinyvec`

**`Apache-2.0`** (7)

> `cpal`, `lzma-rust2`, `openssl`, `rmcp`, `rmcp-macros`, `sync_wrapper`, `unicode-general-category`

**`Unlicense OR MIT`** (7)

> `aho-corasick`, `byteorder`, `jiff`, `jiff-core`, `jiff-static`, `memchr`, `winapi-util`

**`Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT`** (5)

> `linux-raw-sys`, `rustix`, `wasi`, `wasip2`, `wit-bindgen`

**`Apache-2.0/MIT`** (4)

> `alsa`, `atomic`, `cesu8`, `inlinable_string`

**`(MIT OR Apache-2.0) AND Unicode-3.0`** (2)

> `unicode-ident`, `unicode-normalization`

**`BSD-2-Clause OR Apache-2.0 OR MIT`** (2)

> `zerocopy`, `zerocopy-derive`

**`BSD-3-Clause OR MIT OR Apache-2.0`** (2)

> `num_enum`, `num_enum_derive`

**`Unlicense/MIT`** (2)

> `same-file`, `walkdir`

**`Apache-2.0 OR BSL-1.0`** (1)

> `ryu`

**`BSD-2-Clause OR MIT OR Apache-2.0`** (1)

> `mach2`

**`CDLA-Permissive-2.0`** (1)

> `webpki-root-certs`

**`ISC`** (1)

> `hmac-sha256`

**`MIT AND BSD-3-Clause`** (1)

> `matchit`

**`MIT OR Apache-2.0 OR LGPL-2.1-or-later`** (1)

> `r-efi`

## The ONNX Runtime, which is not a crate

`audio_core` runs Silero through `ort`, and `ort-sys` 2.0.0-rc.15 **downloads a prebuilt
ONNX Runtime, 1.31.0, while building**. `deny.toml` cannot see it: it is an archive a
build script fetches, not a package with a manifest.

On Windows the cache is `%LOCALAPPDATA%\ort.pyke.io\dfbin\<target triple>\<hash>\`, the
archive unpacked flat. That archive for `x86_64-pc-windows-msvc`, downloaded and listed on
2026-12-04, holds two files:

| file | what it is | terms |
|---|---|---|
| `onnxruntime.lib` | ONNX Runtime, 359,948,106 bytes of static library, linked into `mic_server`. On Linux the same runtime makes `mic_server` 37,457,440 bytes against `stt_server`'s 5,123,088 (docs/history.md, section "Silero on ort 2.0.0-rc.15, for Cargo 1.100's build directory (2026-12-04)"), and on Windows `mic_server.exe` 28,731,392 bytes, built 2026-12-04 on Rust 1.100.0 | MIT, https://github.com/microsoft/onnxruntime |
| `DirectML.dll` | Microsoft's DirectML 1.15.4.0, 18,527,776 bytes, the same file the 1.22 archive carried. The build places it beside the built binaries because the runtime was built against it | Microsoft's own redistributable terms, published with the `Microsoft.AI.DirectML` package rather than with this download |

**No licence text comes with the archive.** A binary distribution of this project ships
`DirectML.dll`, and whoever assembles one has to carry Microsoft's terms for it from the
package above. A source distribution ships neither; `cargo build` fetches them.

## Python dependencies (the STT worker only)

`stt/requirements.txt` is the whole list, installed into an interpreter the operator (the
person who runs the servers on the machine) chooses; nothing is bundled or shipped. Four
direct dependencies:

| package | licence as published | what it is here |
|---|---|---|
| `faster-whisper` (pinned 1.2.1) | MIT — https://github.com/SYSTRAN/faster-whisper | the transcriber. CTranslate2, not torch |
| `numpy` (>= 1.24, < 3) | `BSD-3-Clause AND 0BSD AND MIT AND Zlib AND CC0-1.0` | the PCM the worker pipe carries, as float32 |
| `av` (>= 11; 19.0.2 measured) | BSD-3-Clause — https://github.com/PyAV-Org/PyAV | the resample to 16 kHz, through FFmpeg's libswresample, as faster-whisper's `decode_audio` does |
| `psutil` (>= 7, < 8; 7.2.2 measured) | BSD-3-Clause — https://github.com/giampaolo/psutil | the thread count the model decodes on: the CPUs the process may run on, up to the physical cores |

Everything else comes in under faster-whisper and numpy; `av` and `psutil` declare no
dependency.
Measured on Linux x86_64 with Python 3.12 on 2026-12-03, from the installed distributions,
in a venv built from `stt/requirements.txt` and `pytest` alone, the install
`.github/workflows/ci.yml` performs:

```
python -m pip install -r stt/requirements.txt pytest
python -c "from importlib.metadata import distributions; ..."   # License-Expression, License, classifiers
```

| package (version measured) | licence, as the distribution declares it | why it is there |
|---|---|---|
| `ctranslate2` 4.9.1 | MIT | the inference engine faster-whisper runs on |
| `tokenizers` 0.23.3 | Apache-2.0 (classifier; no `License` field) | Whisper's tokenizer |
| `onnxruntime` 1.32.0 | MIT | faster-whisper's own VAD and alignment path |
| `huggingface_hub` 2.5.0, `hf-xet` 1.8.0 | Apache-2.0 | fetches the weights on first use |
| `numpy` 2.5.5 | `BSD-3-Clause AND 0BSD AND MIT AND Zlib AND CC0-1.0` | above |
| `protobuf` 7.36.2 | BSD-3-Clause | onnxruntime's model format |
| `flatbuffers` 25.12.19 | Apache-2.0 | the same |
| `PyYAML` 6.0.4, `filelock` 4.3.2, `h11` 0.16.0, `anyio` 4.16.0, `typing_extensions` 4.16.0 | MIT, MIT, MIT, MIT, PSF-2.0 | hub and http plumbing |
| `httpx2` 2.17.0, `httpcore2` 2.17.0, `idna` 3.20, `fsspec` 2026.9.0, `click` 8.5.1 | BSD-3-Clause | the same |
| `truststore` 0.10.5 | MIT | checks the download's TLS against the operating system's certificate store |
| `tqdm` 4.70.1 | **`MPL-2.0 AND MIT`** | the download progress bar |
| `packaging` 26.4 | `Apache-2.0 OR BSD-2-Clause` | version parsing |

**On Windows the list adds `colorama`.** `tqdm` and `pytest` declare it for Windows
alone (`platform_system == "Windows"`, `sys_platform == "win32"`), so the Linux
measurement above does not hold it; `colorama` 0.4.6, the version pip resolves on
2026-12-03, declares its licence by classifier only, `BSD License`. The Windows resolution
itself was not measured.

**The weak-copyleft entry.** `tqdm` is `MPL-2.0 AND MIT`, and MPL-2.0 is file-level
copyleft: it reaches the files of that project and not the code that imports it. It is
not vendored, modified or redistributed here; `pip` fetches it. No distribution in this
list declares GPL, LGPL or AGPL.

**What the `av` wheel carries.** Its own code is BSD-3-Clause, and the wheel holds FFmpeg's
shared libraries and the codec libraries FFmpeg was built with. In the Linux wheel of
19.0.2, FFmpeg 9.0.2's libraries report `LGPL version 3 or later`
(`av._core.library_meta`), and `libx264` and `libx265`, which are GPL-2.0-or-later, are
among the codecs; the worker calls libswresample alone. None of them is vendored, modified
or redistributed here; `pip` fetches the wheel.

`pytest` (MIT) and the three distributions it adds — `pluggy` (MIT), `iniconfig` (MIT) and
`Pygments` (BSD-2-Clause) — are in the measured environment because the suite runs there.
`requirements.txt` alone resolves the 24 above on Linux, and none of these four.

`worker_core/python` is standard library only, because every worker imports it before
anything else.

## Model terms

Two models, and **one of them is in this repository**: Silero's.

**Whisper**, for transcription. `faster-whisper` downloads it from HuggingFace on first
use. The default, `auto`, loads `medium.en`, and on a machine too slow for it `small.en`,
then `base`; for a language other than English, `medium`, `small` and `base`. It times a
model before it steps down, so a slow machine downloads each model it passes. Each is
`Systran/faster-whisper-<name>` (https://huggingface.co/Systran/faster-whisper-medium.en
and its siblings), a CTranslate2 conversion of `openai/whisper-<name>`, and each card
declares `license: mit`, which is OpenAI's licence on the weights it converts. Naming a
`model` in `stt_server.toml` picks the
repository `faster-whisper` maps that name to, under that repository's own card, and not
every one is Systran's: `large-v3-turbo` is `mobiuslabsgmbh/faster-whisper-large-v3-turbo`
and `distil-large-v3.5` is `distil-whisper/distil-large-v3.5-ct2`. The cache is
HuggingFace's own (`~/.cache/huggingface/hub`), not a directory this project manages.

Nothing here watermarks, and nothing here uploads: transcription is local, and the worker's
network calls go to HuggingFace for the model. Each load of a model named by size or Hub id
asks for its current revision and fetches what is not cached: the first download, then
whatever the upstream repository changes. `HF_HUB_OFFLINE=1` stops that request once the
weights are cached ([SECURITY.md](SECURITY.md#in-scope)).

**Silero VAD V5**, for deciding when somebody stopped talking.
`audio/rust/src/silero_vad.onnx` is `silero_vad.onnx` of snakers4/silero-vad's v5.1.2
(2,327,524 bytes, sha256 `2623a2953f6ff3d2c1e61740c6cdb7168133479b267dfef114a4a3cc5bdd788f`),
the one file this repository vendors. `audio/rust/src/vad.rs` embeds it, so `mic_server`
carries it and so does the archive a tag builds. Silero VAD is **MIT**
(https://github.com/snakers4/silero-vad), and its terms, which travel with every copy:

```
MIT License

Copyright (c) 2020-present Silero Team

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

**A recorded voice is the operator's responsibility.** Whose voice may be recorded, in
which room, and under which jurisdiction's consent rules is a question this software
cannot answer; `mic_server` holds the device because somebody started it.
