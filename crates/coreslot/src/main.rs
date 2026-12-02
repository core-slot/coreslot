#![forbid(unsafe_code)]

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("coreslot does not support this system: it runs on macOS and Linux only");

mod cli;
mod cmd;
mod exit;
mod support;
mod text;

use std::ffi::OsString;
use std::process::ExitCode;

use cli::Command;
use exit::{ExitStatus, Io};

fn main() -> ExitCode {
    coreslot_core::hooks::install();
    invoke(std::env::args_os().skip(1), &mut Io::std()).into()
}

/// Parses the arguments after the program's name and runs the command they name; a usage error
/// goes to stderr with 64.
fn invoke(args: impl Iterator<Item = OsString>, io: &mut Io) -> ExitStatus {
    match cli::parse(args) {
        Ok(command) => dispatch(command, io),
        Err(e) => io.err(&e.text()).map_or_else(|s| s, |()| ExitStatus::Usage),
    }
}

/// Runs one command. A command whose code is not written yet says so and exits 70.
fn dispatch(command: Command, io: &mut Io) -> ExitStatus {
    let name = match command {
        Command::Version => return cmd::version::run(io),
        Command::Help(usage) => {
            let text = usage.unwrap_or(cli::USAGE);
            return io.out(text).map_or_else(|s| s, |()| ExitStatus::Ok);
        }
        Command::Run(_) => "run",
        Command::Status(_) => "status",
        Command::Cancel(target) => return cmd::cancel::run(target, io),
        Command::Start(target) => return cmd::start::run(target, io),
        Command::Move(opts) => return cmd::move_::run(opts, io),
        Command::Quiet(mark) => return cmd::quiet::run(mark, io),
        Command::NoStop(mark) => return cmd::quiet::no_stop(mark, io),
        Command::Trim(opts) => return cmd::trim::run(opts, io),
        Command::Stop(hold) => return cmd::stop::run(hold, io),
        Command::Watch(to) => return cmd::watch::run(to, io),
        Command::Doctor(_) => "doctor",
        Command::Stats(opts) => return cmd::stats::run(&opts, io),
        Command::Report(opts) => return cmd::report::run(&opts, io),
    };
    let said = io.err(&format!("coreslot: {name}: this command is not built yet"));
    said.map_or_else(|s| s, |()| ExitStatus::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::tests::cases;
    use crate::exit::tests::captured;

    /// Help and the version go to stdout with 0; usage errors to stderr with 64, escaped; a
    /// command not built yet exits 70 with one line.
    #[test]
    fn where_each_line_goes() {
        for (line, want) in cases(LINES) {
            let (mut io, out, err) = captured();
            let word = |w: &str| OsString::from(w.replace("ESC", "\x1b"));
            let code = invoke(line.split(' ').filter(|w| !w.is_empty()).map(word), &mut io).code();
            let first = |t: String| t.lines().next().unwrap_or_default().to_owned();
            let got = format!("{code} | {} | {}", first(out.text()), first(err.text()));
            assert_eq!(got.trim_end(), want, "{line}");
        }
    }

    const LINES: &str = "
        help => 0 | usage: coreslot <command> [arguments] |
        run --help => 0 | usage: coreslot run --restart=yes|no [--mem SIZE] [--label L] [--timeout D] |
        version => 0 | coreslot 0.15.0 (protocol formats: 8) |
        => 64 |  | usage: coreslot <command> [arguments]
        run --refusal-code 70 -- true => 64 |  | coreslot: invalid option '--refusal-code'
        run --noESC[31m -- true => 64 |  | coreslot: invalid option '--no\\x1b[31m'
        status => 70 |  | coreslot: status: this command is not built yet
    ";
}
