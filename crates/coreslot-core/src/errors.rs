/// A state error, grouped by the classes of PROTOCOL.md section 14. A path is the bytes the system
/// gave; [`StateError::text`] shows it with control characters escaped.
pub enum StateError {
    /// A location that must be absolute is not; `what` names it, as "state directory ".
    NotAbsolute {
        what: &'static str,
        path: Vec<u8>,
    },
    /// The operation `op` on an entry, failed with the system's reason, as `permission denied`.
    Io {
        op: &'static str,
        path: Vec<u8>,
        detail: String,
    },
    /// An entry that could not be created, opened, listed or examined.
    Unusable {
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
}

impl StateError {
    /// The error as a command prints it whole: a failed operation as the system's error alone,
    /// `open <path>: permission denied`, and any other after `state error: `.
    pub fn error(&self) -> String {
        match self {
            StateError::Io { .. } => self.text(),
            _ => format!("state error: {}", self.text()),
        }
    }

    /// The reason, as a command prints it after "state error: ".
    pub fn text(&self) -> String {
        use StateError::*;
        match self {
            Io { op, path, detail } => format!("{op} {}: {detail}", shown(path)),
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

fn shown(path: &[u8]) -> String {
    lossy(path).escape_debug().to_string()
}
