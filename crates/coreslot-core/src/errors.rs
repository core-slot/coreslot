//! State errors (PROTOCOL.md section 14): what makes a run fail open, or refuse under `--strict`.

/// A state error, grouped by the classes of PROTOCOL.md section 14. A path is the bytes the system
/// gave; [`StateError::text`] shows it with control characters escaped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateError {
    // An unusable directory.
    /// A location that must be absolute is not; `what` names it, as "state directory ".
    NotAbsolute {
        what: &'static str,
        path: Vec<u8>,
    },
    /// An entry that could not be created, opened, listed or examined.
    Unusable {
        path: Vec<u8>,
        detail: String,
    },
    // A refused filesystem.
    /// The directory is on a network, FUSE or VM-shared filesystem (PROTOCOL.md section 4.3).
    RefusedFilesystem {
        path: Vec<u8>,
        kind: &'static str,
    },
    // An unexpected file type or owner (PROTOCOL.md section 4.2).
    Symlink {
        path: Vec<u8>,
    },
    WrongType {
        path: Vec<u8>,
        want_dir: bool,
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
    // A full directory (PROTOCOL.md section 4.4).
    Full {
        path: Vec<u8>,
        entries: usize,
    },
    // A malformed FORMAT (PROTOCOL.md section 7.6).
    MalformedFormat {
        body: Vec<u8>,
    },
    // An invalid configuration (PROTOCOL.md section 5.3).
    Config {
        path: Vec<u8>,
        detail: String,
    },
    // An inode mismatch at a held hold (invariant I1).
    NotLinked {
        path: Vec<u8>,
    },
    OtherInode {
        path: Vec<u8>,
    },
    // The machine's memory, which every admission reads (PROTOCOL.md section 5.1).
    Machine {
        detail: String,
    },
}

impl StateError {
    /// The reason, as a command prints it after "state error: ".
    pub fn text(&self) -> String {
        use StateError::*;
        match self {
            NotAbsolute { what, path } => {
                format!("{what}{:?} is not an absolute path", lossy(path))
            }
            Unusable { path, detail } => format!("{}: {detail}", shown(path)),
            RefusedFilesystem { path, kind } => {
                format!(
                    "{} is on a {kind} filesystem; coreslot needs a host-local filesystem",
                    shown(path)
                )
            }
            Symlink { path } => format!("{} is a symlink", shown(path)),
            WrongType {
                path,
                want_dir: true,
            } => format!("{} is not a directory", shown(path)),
            WrongType {
                path,
                want_dir: false,
            } => format!("{} is not a regular file", shown(path)),
            WrongOwner { path, uid, want } => {
                format!("{} is owned by uid {uid}, not by uid {want}", shown(path))
            }
            Mode { path, mode } => format!(
                "{} is open to group or others (mode {mode:04o})",
                shown(path)
            ),
            Full { path, entries } => {
                format!("{} is full: it holds {entries} entries", shown(path))
            }
            MalformedFormat { body } => format!("malformed FORMAT {:?}", lossy(body)),
            Config { path, detail } => format!("configuration {}: {detail}", shown(path)),
            NotLinked { path } => format!("{}: the held file is no longer linked", shown(path)),
            OtherInode { path } => format!(
                "{}: the path names another inode than the held file",
                shown(path)
            ),
            Machine { detail } => format!("machine: {detail}"),
        }
    }
}

fn lossy(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

/// A path with its control characters escaped, so that it cannot act on a terminal.
fn shown(path: &[u8]) -> String {
    lossy(path).escape_debug().to_string()
}

#[cfg(test)]
mod tests {
    use super::StateError;

    #[test]
    fn text_keeps_the_wording_tests_assert() {
        let format = StateError::MalformedFormat {
            body: b"coreslot-protocol x\n".to_vec(),
        };
        assert_eq!(format.text(), r#"malformed FORMAT "coreslot-protocol x\n""#);
        let dir = StateError::NotAbsolute {
            what: "CORESLOT_STATE_DIR=",
            path: b"relative/dir".to_vec(),
        };
        assert_eq!(
            dir.text(),
            r#"CORESLOT_STATE_DIR="relative/dir" is not an absolute path"#
        );
        let full = StateError::Full {
            path: b"/s/queue".to_vec(),
            entries: 65_536,
        };
        assert_eq!(full.text(), "/s/queue is full: it holds 65536 entries");
        let unlinked = StateError::NotLinked {
            path: b"holds/h\x1b[2J".to_vec(),
        };
        assert_eq!(
            unlinked.text(),
            r"holds/h\u{1b}[2J: the held file is no longer linked"
        );
    }
}
