# server_core — how a module's server is named, found, started and stopped

A peer crate with no domain in it, like `worker_core`: that one is the layer under a Python
subprocess, this one the layer under a *singleton server*.

Both modules in this tree ship the same shape of server: one process that owns a scarce
thing (a model, the microphone), a TOML beside it, a client that starts one if none is
listening, and a bounded shutdown. This crate holds that shape once, so a fix to it
reaches both modules. [docs/history.md](../docs/history.md#what-the-core-crates-replaced)
has the copies it replaced.

```
server_core/rust
  src/lib.rs         ServerId, one descriptor per module, and every name derived from it
  src/bootstrap.rs   is_listening, ensure_started (start.lock), the wait, the state dir
  src/module.rs      the module root, its config path, its built binary, found from the
                     running executable
  src/lifecycle.rs   shutdown_signal, Sessions, close_sessions, SHUTDOWN_GRACE_S
  src/timing.rs      the turn id and the two reply timestamps, so one spoken turn can be
                     read across several processes' logs
  src/spawn.rs       CREATE_NO_WINDOW: no child this tree starts opens a console window
  tests/shutdown_signal.rs   the stop signal, sent by the test process to itself (unix)
  tests/caller_stdio.rs      a started server holds none of its caller's stdin, stdout
                             and stderr
```

**Nothing here may depend on `stt_core`, `audio_core` or any consumer**, and nothing here
knows what those servers do. It knows that a server has a name, lives under a module
directory, listens on an address, and can be started from a binary.

## One identity per module

`ServerId` is everything that differs between modules, in six fields: `module` (the
directory the module root is found by), `name` (the server's own word, and every derived
name's stem), `label` (how the server reads in a sentence), `marker` (a file that proves a
directory is the module; `None` makes the config file the marker), `host` and `port` (the
default interface and port the server binds and a client dials).
`name` is apart from `module` because the two differ: the audio module's server is
`mic_server`, in `audio/`. Every other name derives from `name`:

| from `name: "stt"` | |
|---|---|
| `binary()` / `binary_file()` | `stt_server`, also what an error tells you to build / `stt_server.exe` on Windows |
| `config_name()` | `stt_server.toml` |
| `config_env()` | `STT_SERVER_CONFIG` |
| `env_prefix()` | `STT_SERVER__`, the prefix of every key override |
| `exe_env()` | `STT_SERVER_EXE`, the binary a client starts; the tree reads only `MIC_SERVER_EXE` |
| `start_envs(host, port)` | `STT_SERVER_CONFIG`, `STT_SERVER__HOST`, `STT_SERVER__PORT`: what a client starts a server with, so it reads the client's config and listens where the client dials |
| `state_dir_env()` / `state_dir_name()` | `STT_STATE_DIR` / `stt_core` |
| `log_name()` | `stt_server.log` |
| `addr()` / `ws_url()` | `host:port` / `ws://host:port/ws`, through the free `addr` and `ws_url` a client with a configured address calls too |

Each module declares its `ServerId` as `SERVER_ID` in `config.rs`
([stt](../stt/rust/src/config.rs), [audio](../audio/rust/src/config.rs)), not in `host.rs`
or `client.rs`. Those two are behind features; `config.rs` is not, so the server's address
and the client's come from one constant in every build.

`label` is not `name.to_uppercase()`: "no mic server is running" and "no STT server is
running" are both correct English, and neither is a transformation of the other.

## What a module keeps

Each module keeps its own client-config struct, with its own defaults and field docs, and
hands the bring-up, which here is `ensure_started` starting the server or waiting for
whoever else is starting it, a borrowed view of the six fields it reads:

```rust
fn bootstrap(&self) -> server_core::Bootstrap<'_> {
    server_core::Bootstrap {
        addr: &self.addr, exe: self.exe.as_deref(), workdir: &self.workdir,
        envs: &self.envs, start_timeout: self.start_timeout, state_dir: &self.state_dir,
    }
}
```

so `connect` is:

```rust
if !server_core::is_listening(&cfg.addr).await {
    server_core::ensure_started(&SERVER_ID, cfg.bootstrap()).await?;
}
```

`Bootstrap` is a struct and not an argument list, so a module can point one field
elsewhere, `state_dir` say, and take the rest from its client config.

## The two rules this crate exists to hold

**One starter.** A client that finds nothing listening starts the server itself, under an
OS file lock (`start.lock`). The kernel drops that lock if the starter dies mid-spawn, so a
crashed start does not block later clients. The client that loses the race does not fail
and does not start a second server; it waits for the winner's. Verified live with 40
simultaneous cold clients: one server, one worker, zero bind failures.

**The spawned server holds none of the caller's stdin, stdout or stderr.** Every server
here logs to stdout, and a caller whose stdout is a protocol stream (an MCP server, a
piped worker) would get log lines inside it. A script reading a client's output reads to
EOF, and a file the output was redirected into stays open, until every process holding a
handle to it has closed it, so a server holding one keeps its caller waiting for as long as
the server runs. The child's stdin is the null device and its output goes to a log file in
the state directory, which is also where a failed auto-start is diagnosed.

On Windows a child also receives every inheritable handle of its parent, besides the three
its spawn names, and a client's standard handles are inheritable because it inherited them
itself. So `ensure_started` clears the inherit flag on the client's stdin, stdout and
stderr before the spawn; a later child of the client that asks for `Stdio::inherit()`
still gets them, since std duplicates the handle for that spawn. Other inheritable handles
the client got from its own parent still reach the server. `tests/caller_stdio.rs` holds
the rule: it starts itself as a client with its three streams piped and the client starts
it as the server, and the test fails unless the client's stdout and stderr reach EOF and a
write to its stdin fails while that server runs.
[docs/history.md](../docs/history.md#a-started-server-holds-none-of-its-callers-handles-2026-12-03)
has the report and the runs.

## Finding a module from a working directory that is nothing to do with it

A launcher starts a server from the session's working directory, and a shell from
wherever the user is, so nothing is looked for there: a `python/worker_stt.py` or
`stt_server.toml` another party left in it would run as the user. The module root is the
first ancestor of the running executable, or `<module>` inside one, that holds the
module's `marker`; the workspace builds into `<checkout>/target/<profile>/`, so every
binary built in a checkout finds its module.

**Nor is anything taken that another account owns.** A binary with no checkout above it,
unpacked or copied under `/tmp`, has `/tmp` among its ancestors, and any account can
create a `/tmp/stt` or `/tmp/audio` there. So a directory or file the probe takes from
disk must be trusted:

* on Unix, owned by the running account, or by root with neither the group nor the other
  write bit set, whoever runs. `/tmp`, root's with mode 1777, is not trusted; `/`, `/home`
  and `/usr/local/bin` are;
* on Windows, owned by the running account, LocalSystem or BUILTIN\Administrators. There
  are no write bits beside the owner, so the owner decides, as in git's check of a
  repository's owner. `C:\`, which TrustedInstaller owns, is not trusted.

The walk up from the executable ends at the first ancestor that is not trusted. A module
root counts only when it and every entry down to its marker are trusted. A server binary a
client probes for, beside the client or under the checkout's `target/<profile>/`, counts
only when every entry from that directory, or from the checkout, down to it is trusted. A
path a setting names, `<NAME>_SERVER_CONFIG`, `module_dir` or `<NAME>_SERVER_EXE`, is taken
as named. An entry whose owner cannot be read is not trusted, so on Windows a checkout on a
volume that records no owner, FAT or exFAT, yields nothing to the probe; name `module_dir`
and `<NAME>_SERVER_CONFIG` there.
[docs/history.md](../docs/history.md#the-probe-takes-nothing-another-account-owns-2026-12-03)
has a run of the same binaries before and after, against a second account's `/tmp/stt` and
`/tmp/audio`.

The config file is the first of:

1. the path in `<NAME>_SERVER_CONFIG`;
2. `<name>_server.toml` in the module root found above, when it is trusted;
3. that file name beside the running executable, when that directory is trusted and the
   file is absent or trusted;
4. that file name beside the filesystem root, which is not judged: on Unix only root can
   create a file there.

The last two are absolute paths, and an absent file there leaves the compiled defaults, so
a binary outside a checkout reads the config beside it or the one `<NAME>_SERVER_CONFIG`
names. Any key of the file is also an environment variable, `<NAME>_SERVER__` plus the
key path with `__` between levels (`STT_SERVER__PORT`, `STT_SERVER__STT__MODEL`), and the
environment wins.

`module_dir_from_config` works the other way: the module is wherever the config file it
will read lives. That is the right answer when a launcher names the config file, and it is
how one process finds *another* module: `stt_mcp` locating `mic_server` for its `listen`
window, the bounded time one `listen` call records the room.

## No child flashes a console window

On Windows, a console-subsystem executable started by a process with **no console of its
own** gets a new console, which is a window. An MCP server launched by a client has no
console, so without a flag every child it starts flashes a window on the desktop.

`CREATE_NO_WINDOW` prevents it. `server_core::hide_console` sets it, every spawn site calls
it, and a test checks that they do, because a missing flag never shows up in a test run.

```rust
let mut cmd = tokio::process::Command::new(exe);
server_core::hide_console(&mut cmd);        // async spawns
server_core::hide_console_std(&mut cmd);    // blocking spawns
```

Not `DETACHED_PROCESS`, which would also detach the child from the parent's console and
drop inherited stderr. `CREATE_NO_WINDOW` suppresses the window only, so `worker_core`'s
Python logs still reach the server that spawned them.

The test scans every Rust source of the workspace members, test sources included: a file
containing `Command::new` must also mention `hide_console`. The shipped code starts children
in two files, `server_core`'s bring-up and `worker_core`'s worker, and the test fails if it
finds fewer than two spawn sites, which would mean the scan stopped reaching the sources.

## Timing a turn that crosses several processes

One spoken turn is heard by `mic_server`, transcribed by `stt_server`, answered by the
application on top, and possibly spoken by another process. Each logs its own duration,
but durations in separate logs cannot tell "slow" from "waiting". `timing` adds what
connects them: a **turn id** minted where the turn begins and carried on every request,
**epoch millis** (the one clock two processes can subtract), and **`t_recv` / `t_sent` on
every reply**, which only the server can produce: only it knows how much of a round trip
was its own queue. The STT socket is the one that carries them: `stt_server` stamps every
reply, and `mic_server` reads no turn and stamps nothing, so no stamp measures the time a
turn spends in `mic_server`.

```rust
// server: start the clock when the request is recognised, stamp the reply
let clock = Handling::began(&request);
let mut reply = json!({"type": "text", "text": transcript});
clock.stamp(&mut reply);

// client: state the turn once, read the split back off every reply
client.set_turn(Some(turn_id));
let hop = client.last_hop;   // round_trip_ms, server_ms, transit_ms()
```

A hop is one leg of a request between two processes, here a client's round trip to one
server; a stamped reply tells the client the server's share of it and the transit outside
the server.

The stamps are sibling fields on the reply's WebSocket frame and never enter the payload,
so a timestamp cannot end up inside a transcript that a voice application reads aloud.

## Tests

This crate's suite is the `onestt_server_core` line in
[CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green). It runs against the real
repository layout: the probe has to find `stt/` by its worker script and `audio/` by its
TOML, must refuse `audio/` when asked for `stt`, and every crate that spawns a child has to
hide its console.
