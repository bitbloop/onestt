//! What a caller is told: one line for a person, one JSON object for a script, and the
//! exit code that means the same thing to both. `docs/cli.md` is the manual, with the
//! keys of every answer; the tests at the bottom hold it to the code.
//!
//! No feature gates this module and it needs only `serde_json`, so both drivers return
//! [`Transcript`] and [`Heard`] from here, and `stt_mcp` reads `.text` without linking an
//! argument parser. Keys come out alphabetically (`serde_json`'s map is a `BTreeMap`),
//! so the samples in the manual are what a terminal prints.

use serde_json::{Value, json};

/// What the process exits with: a published interface, split by where the fault is,
/// since that is what a caller acts on. [`exit::USAGE`] is the command line,
/// [`exit::NO_SERVER`] the way to the server, the mic server's `subscribe` included,
/// [`exit::FAILED`] everything after it.
pub mod exit {
    /// The question was answered. A quiet recording and a `listen` window nobody spoke in
    /// exit 0, or a script would retry and get another quiet room.
    pub const OK: i32 = 0;

    /// The request was made and did not work: an unreadable WAV, a file with no audio, a
    /// worker error, every segment of a window failing. A segment is an utterance, or a
    /// piece of a long one, as the mic server sends it.
    pub const FAILED: i32 = 1;

    /// The command line could not be acted on, and nothing was opened or reached. The
    /// argument parser's code; no driver returns it.
    pub const USAGE: i32 = 2;

    /// No connection to a server: nothing listening and none could be started, the
    /// handshake failed (a greeting the client cannot read, or a server from another
    /// checkout), or the mic server refused a window's `subscribe` because it cannot open
    /// a microphone. Apart from [`FAILED`] because a caller can usually fix it without
    /// knowing anything about speech.
    pub const NO_SERVER: i32 = 3;

    /// Every code, with the name `docs/cli.md` gives it and what it means. A test holds
    /// the document's table to this list.
    pub const TABLE: [(i32, &str, &str); 4] = [
        (OK, "OK", "the question was answered — a quiet recording included"),
        (FAILED, "FAILED", "the request was made and it did not work"),
        (USAGE, "USAGE", "the command line could not be acted on"),
        (NO_SERVER, "NO_SERVER", "there was no connection to a server"),
    ];

    /// [`TABLE`] as the block `onestt`'s help text ends with, one code per line, so the
    /// width is the longest meaning and not the terminal's.
    pub fn listing() -> String {
        let mut out = String::from("Exit codes:");
        for (code, _, means) in TABLE {
            out.push_str(&format!("\n  {code} {means}"));
        }
        out
    }
}

/// One answer, in both forms, with the code the process ends on. Built in one place, so
/// the three describe the same outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// The one line stdout carries when `--json` was not asked for.
    pub line: String,
    /// The same answer as a single JSON object.
    pub json: Value,
    /// One of [`exit`]'s constants.
    pub code: i32,
}

impl Answer {
    /// The bytes to print: the object when the caller asked for JSON, the line otherwise.
    /// One compact line either way, because shell `read` cannot take a pretty-printed one.
    pub fn render(&self, as_json: bool) -> String {
        if as_json { self.json.to_string() } else { self.line.clone() }
    }

    /// Was the question answered? The same question the exit code answers.
    pub fn ok(&self) -> bool {
        self.code == exit::OK
    }
}

/// Assemble one from `ok`, `command`, the facts and `text`; the keys print in
/// alphabetical order, whatever order they go in.
fn answer(command: &str, code: i32, line: String, facts: Value) -> Answer {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(code == exit::OK));
    obj.insert("command".into(), json!(command));
    if let Value::Object(f) = facts {
        for (k, v) in f {
            obj.insert(k, v);
        }
    }
    obj.insert("text".into(), json!(line));
    Answer { line, json: Value::Object(obj), code }
}

/// What one WAV turned out to be: the answer `crate::transcribe::transcribe_file` gives,
/// the words with the facts about the recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    /// What was said, or the note that says nothing was. See [`Transcript::speech`].
    pub text: String,
    /// The file, absolute: the path the driver resolved, not the one the caller typed.
    pub path: String,
    /// Seconds of audio in it, from its own header.
    pub seconds: f64,
    /// The rate that header declares, which is the rate the samples were sent at.
    pub sample_rate: u32,
    /// Was there anything to transcribe? `false` is a silent recording, an answer with a
    /// note in [`text`]; a key of its own so a caller never matches the note's wording.
    ///
    /// [`text`]: Transcript::text
    pub speech: bool,
    /// Wall clock for the whole call, including reading the file and any server this
    /// process had to start.
    pub elapsed: f64,
}

/// What a window on the room turned out to be: the answer
/// `crate::listen::listen_window` gives.
#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    /// What was said, one line per utterance, or the note that says nothing was.
    pub text: String,
    /// The window that was actually listened to, in seconds. Not always the one that was
    /// asked for: see [`requested`](Heard::requested).
    pub seconds: f64,
    /// What the caller asked for when the clamp moved it, `None` otherwise. The cap is
    /// `crate::listen::LISTEN_MAX_SECONDS`.
    pub requested: Option<f64>,
    /// Utterances the window contained. `0` is a quiet room when [`underway`] is false; a
    /// number with no words behind it is a room that was not intelligible.
    ///
    /// [`underway`]: Heard::underway
    pub segments: usize,
    /// Did any of them transcribe to words? Same key and same meaning as
    /// [`Transcript::speech`], so a script reads one field for both verbs.
    pub speech: bool,
    /// Was somebody still speaking when the window closed? An utterance had begun and not
    /// ended by the ceiling. [`text`](Heard::text) ends on a note saying so, after that
    /// sentence's words up to the close where the mic server gave them.
    pub underway: bool,
    /// Wall clock for the whole call: the window, plus the transcription that follows it.
    pub elapsed: f64,
}

/// Something went wrong, and which of the two published codes it is. Returned and not
/// printed, so one place picks the stream and the exit; the code rides with it, so a
/// front end never guesses the kind from words in the message.
#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    /// [`exit::FAILED`] or [`exit::NO_SERVER`].
    pub code: i32,
    /// What to tell whoever asked. One sentence, no trailing newline.
    pub message: String,
}

impl Fault {
    /// The request was made and it did not work.
    pub fn failed(message: impl Into<String>) -> Fault {
        Fault { code: exit::FAILED, message: message.into() }
    }

    /// There was no connection to a server to make it to.
    pub fn no_server(message: impl Into<String>) -> Fault {
        Fault { code: exit::NO_SERVER, message: message.into() }
    }
}

/// The message alone, for the surfaces that have no exit code: `stt_mcp`'s tool results
/// and every test that reads a driver's failure as text.
impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Fault {}

/// The answer to a `transcribe`.
pub fn transcribed(t: &Transcript) -> Answer {
    answer(
        "transcribe",
        exit::OK,
        t.text.clone(),
        json!({
            "path": t.path,
            "seconds": t.seconds,
            "sample_rate": t.sample_rate,
            "speech": t.speech,
            "elapsed": t.elapsed,
        }),
    )
}

/// The answer to a `listen`.
pub fn heard(h: &Heard) -> Answer {
    let mut facts = json!({
        "seconds": h.seconds,
        "segments": h.segments,
        "speech": h.speech,
        "underway": h.underway,
        "elapsed": h.elapsed,
    });
    // Absent when the window was the one that was asked for. See `Heard::requested`.
    if let Some(r) = h.requested {
        facts["requested"] = json!(r);
    }
    answer("listen", exit::OK, h.text.clone(), facts)
}

/// Something went wrong, and which kind of wrong it was.
pub fn failed(command: &str, message: &str, code: i32) -> Answer {
    answer(command, code, message.to_string(), json!({ "error": message }))
}

/// `--version`: the version of the crate the binary was built from.
pub fn version(v: &str) -> Answer {
    answer("version", exit::OK, format!("onestt {v}"), json!({ "version": v }))
}

/// `--help`: the usage text, as `text` like every other answer.
pub fn help(usage: &str) -> Answer {
    answer("help", exit::OK, usage.trim_end().to_string(), json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One answer of every shape the command line can print, built by the constructors
    /// the binary calls. `docs/cli.md`'s JSON block is these objects as they render.
    fn samples() -> Vec<Answer> {
        vec![
            transcribed(&Transcript {
                text: "The quick brown fox jumps over the lazy dog.".into(),
                path: r"C:\Users\you\speech.wav".into(),
                seconds: 3.38,
                sample_rate: 16000,
                speech: true,
                elapsed: 0.64,
            }),
            // A recording of a quiet room: exit 0, `ok` true, and `speech` is the key
            // that tells it apart from the answer above.
            transcribed(&Transcript {
                text: "(no speech in 2.00s of audio)".into(),
                path: r"C:\Users\you\quiet.wav".into(),
                seconds: 2.0,
                sample_rate: 16000,
                speech: false,
                elapsed: 0.31,
            }),
            heard(&Heard {
                text: "yes, that is the one".into(),
                seconds: 5.0,
                requested: None,
                segments: 1,
                speech: true,
                underway: false,
                elapsed: 6.2,
            }),
            // Nobody spoke, and the caller asked for more than the cap: the shape that
            // carries `requested`.
            heard(&Heard {
                text: "(nobody said anything in the 30s window)".into(),
                seconds: 30.0,
                requested: Some(3600.0),
                segments: 0,
                speech: false,
                underway: false,
                elapsed: 30.0,
            }),
            // Somebody was still talking when the window and its grace ran out: the
            // sentence up to the close is the last line, and the note says so.
            heard(&Heard {
                text: "and the other thing I wanted to say is\n(speech was still underway \
                       when the 10s window closed: the line above is what was said until \
                       then)".into(),
                seconds: 10.0,
                requested: None,
                segments: 1,
                speech: true,
                underway: true,
                elapsed: 13.1,
            }),
            failed(
                "transcribe",
                r"C:\Users\you\nope.wav: The system cannot find the file specified. (os error 2)",
                exit::FAILED,
            ),
            failed(
                "listen",
                "cannot reach the mic server at ws://127.0.0.1:41772/ws: Connection refused",
                exit::NO_SERVER,
            ),
            // The command line itself was refused, so the answer is about `onestt`. The
            // sentence is `clap`'s own first line, copied from a terminal.
            failed("onestt", "unrecognized subcommand 'nonsense'", exit::USAGE),
            version("1.0.2"),
            // The opening of `onestt --help`, cut inside its second paragraph. `-h`
            // prints a shorter summary in an answer of the same shape.
            help(
                "Local speech to text over the two servers this repository \
                 ships.\n\nBoth verbs hold no model and open no device: …",
            ),
        ]
    }

    /// `docs/cli.md` shows every key an answer carries and every exit code, since those
    /// are what a script reads. The check is per line, so a key shown under `listen` does
    /// not satisfy `transcribe`.
    #[test]
    fn the_manual_shows_every_answer_and_every_exit_code() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli.md");
        let doc = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is part of this repository: {e}", path.display()));

        for a in samples() {
            let obj = a.json.as_object().expect("an answer is a JSON object");
            let command = format!("\"command\":\"{}\"", obj["command"].as_str().unwrap());
            let keys: Vec<String> = obj.keys().map(|k| format!("\"{k}\":")).collect();

            // Of the lines about this command, the one missing the fewest keys, so the
            // failure names the key and not the whole object.
            let missing = doc
                .lines()
                .filter(|l| l.contains(&command))
                .map(|l| {
                    keys.iter().filter(|k| !l.contains(k.as_str())).cloned().collect::<Vec<_>>()
                })
                .min_by_key(Vec::len);
            match missing {
                Some(m) if m.is_empty() => {}
                Some(m) => panic!(
                    "docs/cli.md shows {command} without {} — a key an answer carries and \
                     the manual does not is one nobody writing a script can find",
                    m.join(", ")
                ),
                None => panic!(
                    "docs/cli.md must show an answer with {command} on one line: {}",
                    a.json
                ),
            }
        }

        for (code, name, means) in exit::TABLE {
            let row = format!("| {code} | {name} |");
            assert!(
                doc.contains(&row),
                "docs/cli.md must have the row `{row}` ({means}) — an exit code a caller \
                 branches on and the manual does not list is one nobody can branch on"
            );
        }
    }

    /// Three keys on every answer, whatever it is about, so a caller can read `ok` and
    /// `text` without knowing which command it ran.
    #[test]
    fn every_answer_carries_ok_command_and_text() {
        for a in samples() {
            let obj = a.json.as_object().expect("an answer is a JSON object");
            assert_eq!(obj["ok"], json!(a.ok()), "`ok` and the exit code must agree: {}", a.json);
            assert!(obj["command"].as_str().is_some_and(|c| !c.is_empty()), "{}", a.json);
            assert_eq!(obj["text"], json!(a.line), "`text` is the human line verbatim");
            assert!(exit::TABLE.iter().any(|(c, ..)| *c == a.code), "unlisted code {}", a.code);
        }
    }

    /// A fact that does not exist is absent, not null: a `null` `requested` would make
    /// every script check for one to learn nothing.
    #[test]
    fn a_window_that_was_not_clamped_states_no_request() {
        let asked = Heard {
            text: "(nobody said anything in the 10s window)".into(),
            seconds: 10.0,
            requested: None,
            segments: 0,
            speech: false,
            underway: false,
            elapsed: 10.0,
        };
        let plain = heard(&asked);
        assert!(plain.json.get("requested").is_none(), "{}", plain.json);
        assert_eq!(plain.json["seconds"], json!(10.0));

        let clamped = heard(&Heard { seconds: 30.0, requested: Some(3600.0), ..asked });
        assert_eq!(clamped.json["requested"], json!(3600.0));
        assert_eq!(clamped.json["seconds"], json!(30.0), "the window that was listened to");
        // Both are answers: a clamp is not a refusal.
        assert!(plain.ok() && clamped.ok());
    }

    /// A quiet recording is a success, and `speech`, the same key on both verbs, says so
    /// to a script that should not match the note's wording.
    #[test]
    fn silence_is_an_answer_on_both_verbs() {
        let quiet = transcribed(&Transcript {
            text: "(no speech in 2.00s of audio)".into(),
            path: "/tmp/quiet.wav".into(),
            seconds: 2.0,
            sample_rate: 16000,
            speech: false,
            elapsed: 0.3,
        });
        assert!(quiet.ok(), "a recording of a quiet room is not a failure");
        assert_eq!(quiet.code, exit::OK);
        assert_eq!(quiet.json["speech"], json!(false));

        let empty_window = heard(&Heard {
            text: "(nobody said anything in the 5s window)".into(),
            seconds: 5.0,
            requested: None,
            segments: 0,
            speech: false,
            underway: false,
            elapsed: 5.0,
        });
        assert!(empty_window.ok());
        assert_eq!(empty_window.json["speech"], json!(false));
        assert_eq!(empty_window.json["segments"], json!(0));

        // A window with speech nobody could make out is an answer too.
        let unintelligible = heard(&Heard {
            text: "(2 segment(s) of speech in the 5s window, none of it intelligible)".into(),
            seconds: 5.0,
            requested: None,
            segments: 2,
            speech: false,
            underway: false,
            elapsed: 7.1,
        });
        assert!(unintelligible.ok());
        assert_eq!(unintelligible.json["segments"], json!(2));
    }

    /// Both renderings, from one answer: the object is one line, and the line is what the
    /// object's `text` says.
    #[test]
    fn the_two_renderings_are_the_same_answer() {
        let a = failed("transcribe", "the STT server closed the connection", exit::FAILED);
        assert_eq!(a.render(false), "the STT server closed the connection");

        let rendered = a.render(true);
        assert_eq!(rendered.lines().count(), 1, "one object, one line: {rendered}");
        let back: Value = serde_json::from_str(&rendered).expect("stdout is parseable JSON");
        assert_eq!(back["ok"], json!(false));
        assert_eq!(back["command"], json!("transcribe"));
        assert_eq!(back["error"], json!("the STT server closed the connection"));
        assert_eq!(back["text"], json!(a.line));
        assert_eq!(a.code, exit::FAILED);
    }

    /// The two codes a driver can produce, and the constructors that name them. The
    /// binary prints the message and exits on the driver's code without mapping it.
    #[test]
    fn a_driver_names_its_own_exit_code() {
        assert_eq!(Fault::failed("x").code, exit::FAILED);
        assert_eq!(Fault::no_server("y").code, exit::NO_SERVER);
        // `Display` is the message, which `stt_mcp` and the driver tests read.
        assert_eq!(Fault::no_server("nothing listening").to_string(), "nothing listening");
        assert_eq!(
            failed("listen", &Fault::no_server("nothing listening").message, exit::NO_SERVER).code,
            exit::NO_SERVER
        );
    }
}
