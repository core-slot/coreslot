use std::fmt::Display;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::spec::Untrusted;
use crate::wire::escape::escape_human;

/// A state error, grouped by the classes of PROTOCOL.md section 14. A path is the bytes the system
/// gave; [`StateError::text`] shows it escaped, as the reference client's messages were.
pub enum StateError {
    /// A location that must be absolute is not; `what` names it, as "state directory ".
    NotAbsolute {
        what: &'static str,
        path: Vec<u8>,
    },
    /// The operation `op` on an entry failed, for the system's reason (`permission denied`) or
    /// the store's own. Built by [`Op::at`], so that no failure of the store lacks its `op`.
    Io {
        op: Op,
        path: Vec<u8>,
        detail: String,
    },
    /// The directory is on a network, FUSE or VM-shared filesystem (PROTOCOL.md section 4.3).
    RefusedFilesystem {
        path: Vec<u8>,
        kind: &'static str,
    },
    Symlink {
        path: Vec<u8>,
    },
    /// An entry of another type; `mode` is its `st_mode`.
    WrongType {
        path: Vec<u8>,
        want_dir: bool,
        mode: u32,
    },
    WrongOwner {
        path: Vec<u8>,
        uid: u32,
        want: u32,
    },
    /// A permission bit for group or others where the policy allows none.
    Mode {
        path: Vec<u8>,
        mode: u32,
    },
    Full {
        path: Vec<u8>,
        entries: usize,
    },
    MalformedFormat {
        body: Vec<u8>,
    },
    Config {
        path: Vec<u8>,
        detail: String,
    },
    NotLinked {
        path: Vec<u8>,
    },
    OtherInode {
        path: Vec<u8>,
    },
    Machine {
        detail: String,
    },
    /// The state directory could not be opened for this reason.
    Unopened(Box<StateError>),
    /// A hold could not be rewritten in place for this reason.
    Rewrite(Box<StateError>),
}

/// An operation on an entry, named as the reference client's system error named it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Open,
    Read,
    Write,
    Rename,
    Remove,
    Mkdir,
    Lstat,
    Fstat,
    Flock,
    Chtimes,
    Readdir,
    Statfs,
}

impl Op {
    /// This operation on `path`, failed for `why`, said as the reference client's system error:
    /// `open <path>: permission denied`, the system's reason lower-cased, without its number.
    pub fn at(self, path: &Path, why: impl Display) -> StateError {
        let text = why.to_string();
        let reason = text
            .rsplit_once(" (os error ")
            .map_or(text.as_str(), |(r, _)| r);
        let mut chars = reason.chars();
        let first = chars.next().map(|c| c.to_lowercase().to_string());
        let (path, detail) = (
            path.as_os_str().as_bytes().to_vec(),
            first.unwrap_or_default(),
        );
        let detail = detail + chars.as_str();
        StateError::Io {
            op: self,
            path,
            detail,
        }
    }
}

impl StateError {
    /// The error as a command prints it whole, with the reference client's words before it: where
    /// the state directory could not be opened `state error: `; once it is open none before a
    /// failed operation (`open <path>: permission denied`), and `coreslot state error: ` before
    /// any other, the policy's and a hold's rewrite's.
    pub fn error(&self) -> String {
        match self {
            StateError::Unopened(e) => format!("state error: {}", e.text()),
            StateError::Io { .. } => self.text(),
            _ => format!("coreslot state error: {}", self.text()),
        }
    }

    /// The reason, in the reference client's words, with nothing before it.
    pub fn text(&self) -> String {
        use StateError::*;
        match self {
            Io { op, path, detail } => {
                let op = format!("{op:?}").to_lowercase();
                format!("{op} {}: {detail}", shown(path))
            }
            NotAbsolute { what, path } => {
                format!("{what}\"{}\" is not an absolute path", shown(path))
            }
            RefusedFilesystem { path, kind } => {
                format!(
                    "{} is on a {kind} filesystem; coreslot needs a host-local filesystem",
                    shown(path)
                )
            }
            Symlink { path } => format!("{} is a symlink", shown(path)),
            WrongType {
                path,
                want_dir,
                mode,
            } => {
                let want = if *want_dir {
                    "a directory"
                } else {
                    "a regular file"
                };
                format!("{} is not {want} ({})", shown(path), file_type(*mode))
            }
            WrongOwner { path, uid, want } => {
                format!("{} is owned by uid {uid}, not by uid {want}", shown(path))
            }
            // The reference client refused only the write bits; a read bit is refused here too.
            Mode { path, mode } => {
                let open = if mode & 0o022 != 0 {
                    "group- or world-writable"
                } else {
                    "open to group or others"
                };
                format!("{} is {open} (mode {mode:04o})", shown(path))
            }
            Full { path, entries } => {
                format!("{} is full: it holds {entries} entries", shown(path))
            }
            MalformedFormat { body } => format!("malformed FORMAT \"{}\"", shown(body)),
            Config { path, detail } => format!("configuration {}: {detail}", shown(path)),
            NotLinked { path } => format!("{}: the held file is no longer linked", shown(path)),
            OtherInode { path } => format!(
                "{}: the path names another inode than the held file",
                shown(path)
            ),
            Machine { detail } => format!("machine: {detail}"),
            Unopened(e) | Rewrite(e) => e.text(),
        }
    }
}

/// The type of an entry from its `st_mode`, as the reference client's `fs.FileMode` printed it.
fn file_type(mode: u32) -> &'static str {
    match mode & 0o170_000 {
        0o040_000 => "d---------",
        0o120_000 => "L---------",
        0o010_000 => "p---------",
        0o140_000 => "S---------",
        0o060_000 => "D---------",
        0o020_000 => "Dc---------",
        _ => "----------",
    }
}

/// A path as the reference client's message escaper showed it.
fn shown(path: &[u8]) -> String {
    escape_human(&Untrusted::new(path.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path is escaped as the reference client's messages were: its `strconv.Quote` without
    /// the quotes, except a quote and the C escapes `\a \b \f \v`, which its message escaper left
    /// raw and wrote as `\xNN`. Mutation: escape with `escape_debug`, and `\u{1b}` reddens.
    #[test]
    fn a_path_is_shown_as_the_reference_client_showed_it() {
        let rows: [(&[u8], &str); 13] = [
            (b"x\ny\x1b[31m", r"x\ny\x1b[31m"),
            (b"a\tb\r", r"a\tb\r"),
            (b"a\\b", r"a\\b"),
            (b"del\x7f", r"del\x7f"),
            (b"bad\xff", r"bad\xff"),
            ("rlo\u{202e}".as_bytes(), r"rlo\u202e"),
            ("ls\u{2028}".as_bytes(), r"ls\u2028"),
            ("c1\u{85}".as_bytes(), r"c1\u0085"),
            (b"it's", "it's"),
            ("\u{e9}".as_bytes(), "\u{e9}"),
            (b"/s/state dir", "/s/state dir"),
            (b"q\"q", "q\"q"),
            (b"bell\x07", r"bell\x07"),
        ];
        for (path, want) in rows {
            assert_eq!(shown(path), want, "{path:?}");
        }
    }
}
