//! `onestt`: the module as a command, for a person or a script.
//!
//! `docs/cli.md` is the manual: the verbs, every key of every answer, the four exit codes
//! and what a first call on a cold machine costs. A test in `stt_core::cli` holds it to
//! this code; `listen`'s bounds are the module doc of `stt_core::listen`.
//!
//! This file parses the line, resolves the servers and prints the answer. The verbs call
//! the two drivers `stt_core` holds and `stt_mcp` calls too,
//! [`stt_core::transcribe::transcribe_file`] and [`stt_core::listen::listen_window`],
//! and answer through [`stt_core::cli`]; the exit code is the driver's
//! [`stt_core::cli::Fault`], or [`exit::USAGE`] for a line the parser refused, never a
//! message's wording.

use clap::{CommandFactory as _, Parser, Subcommand};

use stt_core::cli::{self, Answer, Fault, exit};
use stt_core::client::SttClientConfig;
use stt_core::host::{ServerConfig, config_path};
use stt_core::listen::listen_window;
use stt_core::transcribe::transcribe_file;

mod common;

/// The tail of `--help`: the exit codes from [`exit::listing`], then what the first call
/// costs and what `listen` records.
fn after_help() -> String {
    format!(
        "{}\ndocs/cli.md has the table and the JSON shape of every answer.\n\n\
         The first transcribe on a cold machine starts stt_server, which loads Whisper on \
         the CPU\n(seconds to over half a minute, minutes on a first download; docs/cli.md, \
         A cold machine)\nand then serves every client on the box, so the next command is \
         warm.\nlisten RECORDS THE ROOM: the window is capped at 30 seconds by \
         the module, no audio is\nwritten to disk and none comes back, and mic_server \
         logs the attach and the detach.",
        exit::listing()
    )
}

/// The command line. `--version` prints the crate's version.
#[derive(Debug, PartialEq, Parser)]
#[command(
    name = "onestt",
    // Not `argv[0]`, which is `onestt.exe` on Windows: `docs/cli.md` publishes the usage
    // line and the refusals with this name.
    bin_name = "onestt",
    version,
    about = "Local speech to text: transcribe a WAV, or listen to the room for a few seconds.",
    long_about = "Local speech to text over the two servers this repository ships.\n\n\
                  Both verbs hold no model and open no device: they talk to `stt_server` \
                  (which owns the Whisper worker) and, for `listen`, to `mic_server` \
                  (which owns the microphone), starting either one if it is not already \
                  running. What was said goes to stdout; the log goes to stderr.",
    subcommand_required = true,
    // Off, so a bare `onestt` is a one-line refusal at exit 2. On, clap prints the whole
    // help to stderr, and with `--json` the `error` would carry its first sentence.
    arg_required_else_help = false,
    // Off; the hidden `Help` variant below takes its place.
    disable_help_subcommand = true,
    // Rendered from `exit::TABLE`, so a new exit code reaches `--help` with no edit here.
    after_help = after_help()
)]
struct Invocation {
    #[command(subcommand)]
    command: Command,

    /// Answer with one JSON object on stdout instead of a line of prose. Works on every
    /// verb; tracing still goes to stderr.
    // `global`, so it is accepted before or after the verb.
    #[arg(long, global = true)]
    json: bool,
}

/// What one invocation asks for.
#[derive(Debug, PartialEq, Subcommand)]
enum Command {
    /// Transcribe a 16-bit mono WAV file and print what was said.
    Transcribe {
        /// The WAV to read. Relative paths resolve against the working directory and are
        /// reported back absolute.
        #[arg(value_parser = non_blank)]
        file: String,
    },
    /// Listen to this machine's microphone for a bounded window and print what was said.
    ///
    /// THIS RECORDS THE ROOM. The window is the module's, not the caller's: it is capped
    /// at 30 seconds and floored at 1, and asking for more gets the cap rather than a
    /// refusal — the answer says what it listened to and what was asked for.
    Listen {
        /// How long to listen for, in seconds. Omitted = 10, clamped to 1..=30.
        #[arg(long)]
        seconds: Option<f64>,
    },
    /// The usage text.
    // Hidden, because `--help` and `-h` are the spellings the help teaches. A variant and
    // not clap's own `help` subcommand, which takes no global argument and would refuse
    // `onestt help --json`.
    #[command(hide = true)]
    Help,
}

impl Command {
    /// The `command` key of this verb's answer, failures included.
    fn name(&self) -> &'static str {
        match self {
            Command::Transcribe { .. } => "transcribe",
            Command::Listen { .. } => "listen",
            Command::Help => "help",
        }
    }
}

/// Refuses a blank value. Without it, `onestt transcribe "  "` would reach the driver and
/// fail at exit 1 on a path nobody typed; a blank argument is a usage error, exit 2.
fn non_blank(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("it is blank".to_string());
    }
    Ok(value.to_string())
}

/// What clap answered a command line with, as one of this file's answers.
///
/// `--help` and `--version` arrive as errors, which is how `try_parse` reports a line it
/// answered; both are exit 0 here. Every other kind is [`exit::USAGE`] with the first
/// line of clap's rendering, so stdout stays one line per answer.
fn answer_for(e: &clap::Error) -> Answer {
    let rendered = e.render().to_string();
    match e.kind() {
        clap::error::ErrorKind::DisplayHelp => cli::help(&rendered),
        clap::error::ErrorKind::DisplayVersion => cli::version(env!("CARGO_PKG_VERSION")),
        _ => {
            let said = rendered.lines().next().unwrap_or_default();
            cli::failed("onestt", said.trim_start_matches("error: "), exit::USAGE)
        }
    }
}

/// Resolves `stt_server` for both verbs.
fn stt() -> Result<SttClientConfig, Fault> {
    let cfg = ServerConfig::load()
        .map_err(|e| Fault::failed(format!("{}: {e}", config_path())))?;
    Ok(common::stt(&cfg))
}

/// Runs one verb and returns its answer.
async fn run(command: Command) -> Answer {
    let name = command.name();
    let done = match command {
        Command::Transcribe { file } => match stt() {
            Ok(server) => transcribe_file(&server, &file).await.map(|t| cli::transcribed(&t)),
            Err(e) => Err(e),
        },
        Command::Listen { seconds } => match stt() {
            Ok(server) => {
                listen_window(&server, &common::audio(), seconds).await.map(|h| cli::heard(&h))
            }
            Err(e) => Err(e),
        },
        // The long form, which is what `--help` prints when `long_about` is set; `-h`
        // prints the short one.
        Command::Help => Ok(cli::help(&Invocation::command().render_long_help().to_string())),
    };
    done.unwrap_or_else(|f| cli::failed(name, &f.message, f.code))
}

#[tokio::main]
async fn main() {
    common::init_log();

    let (answer, json) = match Invocation::try_parse() {
        Ok(inv) => (run(inv.command).await, inv.json),
        // A refused line still answers in JSON when `--json` is on it. It is read from
        // the raw arguments, because the parse failed.
        Err(e) => (answer_for(&e), std::env::args().any(|a| a == "--json")),
    };

    let rendered = answer.render(json);
    if json || answer.ok() {
        println!("{rendered}");
    } else {
        eprintln!("onestt: {rendered}");
    }
    std::process::exit(answer.code)
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;

    /// Parses one command line as `main` does, with the program name clap expects first.
    fn read(line: &[&str]) -> Result<Invocation, clap::Error> {
        Invocation::try_parse_from(std::iter::once("onestt").chain(line.iter().copied()))
    }

    /// `--json` may sit anywhere on the line, as `docs/cli.md` says.
    #[test]
    fn the_json_flag_is_accepted_before_or_after_the_verb() {
        for line in [
            &["--json", "listen"][..],
            &["listen", "--json"][..],
            &["--json", "transcribe", "a.wav"][..],
            &["transcribe", "--json", "a.wav"][..],
            &["transcribe", "a.wav", "--json"][..],
            &["help", "--json"][..],
        ] {
            assert!(read(line).unwrap().json, "{line:?} asked for JSON");
        }
        assert!(!read(&["listen"]).unwrap().json);
        // The flag is not taken as the file.
        assert_eq!(
            read(&["transcribe", "--json", "a.wav"]).unwrap().command,
            Command::Transcribe { file: "a.wav".into() }
        );
    }

    /// `--seconds` takes any number, and `stt_core::listen::window_seconds` clamps it, so
    /// the cap is defined in one place. A value that is not a number is a usage error.
    #[test]
    fn the_window_is_a_number_and_the_module_owns_its_bounds() {
        assert_eq!(
            read(&["listen", "--seconds", "3"]).unwrap().command,
            Command::Listen { seconds: Some(3.0) }
        );
        assert_eq!(read(&["listen"]).unwrap().command, Command::Listen { seconds: None });
        // Over the cap is not refused here; the module clamps it.
        assert_eq!(
            read(&["listen", "--seconds", "3600"]).unwrap().command,
            Command::Listen { seconds: Some(3600.0) }
        );
        assert_eq!(answer_for(&read(&["listen", "--seconds", "soon"]).unwrap_err()).code,
                   exit::USAGE);
    }

    /// A line the parser refuses is [`exit::USAGE`], one sentence, and reported against
    /// `onestt`, since the verb may be what was wrong.
    #[test]
    fn a_line_that_could_not_be_read_is_exit_two() {
        for line in [
            &[][..],                          // no verb at all
            &["nonsense"][..],                // a verb that does not exist
            &["transcribe"][..],              // the file is required
            &["transcribe", "  "][..],        // ...and a blank one is not a path
            &["transcribe", "a.wav", "b.wav"][..], // one file, not two
            &["listen", "--seconds"][..],     // an option that takes a value
            &["help", "listen"][..],          // the help verb takes nothing
        ] {
            let err = read(line).unwrap_err();
            let answer = answer_for(&err);
            assert_eq!(answer.code, exit::USAGE, "{line:?} -> {}", answer.line);
            assert_eq!(answer.json["command"], serde_json::json!("onestt"), "{line:?}");
            assert_eq!(answer.line.lines().count(), 1,
                       "one sentence, not a usage block: {:?}", answer.line);
            assert!(!answer.line.starts_with("error: "), "{:?}", answer.line);
        }
    }

    /// `--help` and `--version` answer at exit 0, though clap reports both as errors.
    #[test]
    fn help_and_version_are_answers_at_exit_zero() {
        for spelling in [&["--help"][..], &["-h"][..], &["--version"][..], &["-V"][..]] {
            let answer = answer_for(&read(spelling).unwrap_err());
            assert_eq!(answer.code, exit::OK, "{spelling:?}");
            assert!(!answer.line.is_empty(), "{spelling:?}");
        }
        assert_eq!(
            answer_for(&read(&["--version"]).unwrap_err()),
            cli::version(env!("CARGO_PKG_VERSION")),
            "the version is the crate's, so it cannot disagree with what was built"
        );
        // `onestt help` and `onestt --help` print the same long form; `-h` prints the
        // shorter summary.
        let flag = answer_for(&read(&["--help"]).unwrap_err());
        let verb = cli::help(&Invocation::command().render_long_help().to_string());
        assert_eq!(flag, verb, "`onestt help` and `onestt --help` must print one text");
        let short = answer_for(&read(&["-h"]).unwrap_err());
        assert!(short.line.len() < flag.line.len(), "-h is the summary: {}", short.line);
        assert_eq!(read(&["--help"]).unwrap_err().kind(), ErrorKind::DisplayHelp);
    }

    /// The help lists the two verbs and `--json`, and not the hidden `help` verb.
    #[test]
    fn the_help_shows_the_two_verbs_and_the_flag() {
        let help = Invocation::command().render_help().to_string();
        assert!(help.contains("transcribe"), "{help}");
        assert!(help.contains("listen"), "{help}");
        assert!(help.contains("--json"), "{help}");
        assert!(!help.contains("\n  help"), "the help verb is hidden: {help}");
        // The usage line says `onestt` whatever the executable is called.
        assert!(help.contains("Usage: onestt"), "{help}");
        // Every exit code is listed, read from `exit::TABLE`, which `after_help` renders.
        for (code, _, means) in exit::TABLE {
            assert!(help.contains(&format!("{code} {means}")), "code {code} is not on: {help}");
        }
    }
}
