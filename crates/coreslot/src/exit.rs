//! The exit statuses of the CLI (PROTOCOL.md section 19) and the streams a command prints on.

use std::io::{ErrorKind, Stdin, Write};
use std::process::ExitCode;

/// How an invocation ends; `code` gives each one's number. `Degraded` is `status` and `doctor`
/// saying that runs fail open, `DoctorProblem` is `doctor`, `stats` or `report` finding a problem,
/// `Child` the command's own exit code and `ChildSignal` the signal that killed it. `Unavailable`
/// is a run lost with the machine it was sent to, which coreslot never runs again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    Ok,
    Usage,
    Refusal,
    Internal,
    Degraded,
    DoctorProblem,
    NotExecutable,
    NotFound,
    Unavailable,
    Child(i32),
    ChildSignal(i32),
}

/// SIGPIPE's number, the same on macOS and Linux.
const SIGPIPE: i32 = 13;

impl ExitStatus {
    /// The process's exit code; a child's status outside what a process can exit with is 70.
    pub fn code(self) -> u8 {
        match self {
            ExitStatus::Ok => 0,
            ExitStatus::DoctorProblem => 1,
            ExitStatus::Degraded => 3,
            ExitStatus::Usage => 64,
            ExitStatus::Unavailable => 69,
            ExitStatus::Internal => 70,
            ExitStatus::Refusal => 75,
            ExitStatus::NotExecutable => 126,
            ExitStatus::NotFound => 127,
            ExitStatus::Child(n) => u8::try_from(n).unwrap_or(70),
            ExitStatus::ChildSignal(sig) => match u8::try_from(sig) {
                Ok(sig @ 1..128) => 128 + sig,
                _ => 70,
            },
        }
    }
}

impl From<ExitStatus> for ExitCode {
    fn from(s: ExitStatus) -> ExitCode {
        ExitCode::from(s.code())
    }
}

/// The standard streams of one invocation.
pub struct Io {
    /// The stdin a run's command inherits and its terminal mode is decided from; none in tests.
    pub stdin: Option<Stdin>,
    stdout: Box<dyn Write>,
    stderr: Box<dyn Write>,
}

impl Io {
    /// The process's own streams.
    pub fn std() -> Io {
        let mut io = Io::new(Box::new(std::io::stdout()), Box::new(std::io::stderr()));
        io.stdin = Some(std::io::stdin());
        io
    }

    pub fn new(stdout: Box<dyn Write>, stderr: Box<dyn Write>) -> Io {
        Io {
            stdin: None,
            stdout,
            stderr,
        }
    }

    /// Prints `text` and a newline on stdout. When stdout's reader has gone (a closed pipe), the
    /// command ends quietly with the status a shell saw from the Go coreslot, which SIGPIPE
    /// killed; another failure is said on stderr and ends it as an internal error.
    pub fn out(&mut self, text: &str) -> Result<(), ExitStatus> {
        match line(&mut self.stdout, text) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::BrokenPipe => Err(ExitStatus::ChildSignal(SIGPIPE)),
            Err(e) => {
                self.err(&format!("coreslot: cannot write the output: {e}"))?;
                Err(ExitStatus::Internal)
            }
        }
    }

    /// Writes `bytes` as they are on stderr when `err`, else on stdout, then flushes.
    pub fn raw(&mut self, err: bool, bytes: &[u8]) -> std::io::Result<()> {
        let w = if err {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        w.write_all(bytes)?;
        w.flush()
    }

    /// Sends what `err` prints to `w`, and returns where it went until now.
    pub fn swap_err(&mut self, w: Box<dyn Write>) -> Box<dyn Write> {
        std::mem::replace(&mut self.stderr, w)
    }

    /// Prints `text` and a newline on stderr. A failure has nowhere left to be said: it ends the
    /// command as `out` would, quietly.
    pub fn err(&mut self, text: &str) -> Result<(), ExitStatus> {
        line(&mut self.stderr, text).map_err(|e| match e.kind() {
            ErrorKind::BrokenPipe => ExitStatus::ChildSignal(SIGPIPE),
            _ => ExitStatus::Internal,
        })
    }
}

/// One write of `text` and a newline, then a flush.
fn line(w: &mut dyn Write, text: &str) -> std::io::Result<()> {
    w.write_all(format!("{text}\n").as_bytes())?;
    w.flush()
}

#[cfg(test)]
pub mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// A stream a test reads back, or with a kind one whose every write fails with it.
    #[derive(Clone, Default)]
    pub struct Captured(Rc<RefCell<Vec<u8>>>, Option<ErrorKind>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.1
                .map_or_else(|| self.0.borrow_mut().write(buf), |kind| Err(kind.into()))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.borrow()).into_owned()
        }
    }

    /// An `Io` whose streams a test reads back.
    pub fn captured() -> (Io, Captured, Captured) {
        let (out, err) = (Captured::default(), Captured::default());
        let io = Io::new(Box::new(out.clone()), Box::new(err.clone()));
        (io, out, err)
    }

    #[test]
    fn codes() {
        use ExitStatus::*;
        let statuses = [Ok, Usage, Refusal, Internal, Degraded];
        assert_eq!(statuses.map(ExitStatus::code), [0, 64, 75, 70, 3]);
        assert_eq!(
            [DoctorProblem, NotExecutable].map(ExitStatus::code),
            [1, 126]
        );
        let statuses = [NotFound, Child(255), Child(256), Child(-1)];
        assert_eq!(statuses.map(ExitStatus::code), [127, 255, 70, 70]);
        let statuses = [ChildSignal(9), ChildSignal(0), ChildSignal(128)];
        assert_eq!(statuses.map(ExitStatus::code), [137, 70, 70]);
        assert_eq!(Unavailable.code(), 69);
    }

    /// Lines reach their stream; a closed pipe on stdout ends the command quietly, another
    /// failure says so on stderr. Mutation: treat a closed pipe as any other failure, and the
    /// closed case reddens.
    #[test]
    fn lines_and_failures() {
        let (mut io, out, err) = captured();
        assert_eq!((io.out("a"), io.err("b\nc")), (Ok(()), Ok(())));
        assert_eq!(out.text() + &err.text(), "a\nb\nc\n");
        let failing = |kind| Box::new(Captured(Rc::default(), Some(kind)));
        let err = Captured::default();
        let mut io = Io::new(failing(ErrorKind::BrokenPipe), Box::new(err.clone()));
        assert_eq!(io.out("x"), Err(ExitStatus::ChildSignal(SIGPIPE)));
        assert_eq!(err.text(), "");
        let mut io = Io::new(failing(ErrorKind::StorageFull), Box::new(err.clone()));
        assert_eq!(io.out("x"), Err(ExitStatus::Internal));
        let said = err.text();
        assert!(
            said.starts_with("coreslot: cannot write the output: "),
            "{said}"
        );
        assert_eq!(said.lines().count(), 1);
    }
}
