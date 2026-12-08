//! The pool's wire: the offer a home sends, the marked lines a peer answers with before `go`, the
//! `go` line, and the marks that end the command's output after it.

use std::io::Read;

use serde::{Deserialize, Serialize};

pub const POOL: u32 = 2;
/// The longest line before `go`, the offer's included.
pub const LINE_MAX: usize = 1 << 20;
const MARK: &[u8] = b"\x1ecoreslot-pool ";

/// 16 bytes of `/dev/urandom` in hex, made for one session. The marks' adversary is the command's
/// own output; this is their anchor, on the session's stdin, which the command does not have.
pub fn nonce() -> String {
    let mut bytes = [0u8; 16];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    // Without it no mark could be told from output, so no session can start.
    read.unwrap_or_else(|e| panic!("coreslot: cannot read /dev/urandom: {e}"));
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `json` as one line marked with `nonce`.
pub fn marked(nonce: &str, json: &[u8]) -> Vec<u8> {
    [MARK, nonce.as_bytes(), b" ", json, b"\n"].concat()
}

/// The home's offer, one line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferRequest {
    pub pool: u32,
    pub nonce: String,
    pub caller: String,
    pub repo: String,
    pub label: String,
    pub argv: Vec<String>,
    pub subdir: String,
    /// `yes` or `no`, resolved by the home.
    pub restart: String,
    pub mem_mib: Option<u64>,
    pub timeout_s: Option<u64>,
    /// How long the run has waited, on the home's clock: no absolute time crosses machines.
    pub age_ms: u64,
    pub needs: Vec<String>,
    pub prepare: Option<String>,
    /// The `prepare` stamp's key, 64 lowercase hex, computed by the home.
    pub key: Option<String>,
    /// A stage session: a pack follows, and no proxy starts.
    pub stage: bool,
}

/// What a peer says before `go`, each as a marked line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "lowercase")]
pub enum PeerEvent {
    Offer {
        eligible: bool,
        missing: Vec<String>,
        bases: Vec<String>,
        prepared: bool,
    },
    Queued {
        exp_s: Option<u64>,
    },
    Ready {
        d_s: Option<u64>,
        prepared: bool,
        forced: bool,
    },
    /// The proxy ended there: the name its refusal gave, or `protocol` or `invalid` for an offer.
    Withdrawn {
        why: String,
    },
}

/// Before `go`: the events of the lines marked with one nonce, every other line dropped, as a
/// login shell's or a proxy's stray output.
pub struct MarkReader {
    prefix: Vec<u8>,
    line: Vec<u8>,
    /// The rest of a line past `LINE_MAX` is dropped up to its newline.
    skipping: bool,
}

impl MarkReader {
    pub fn new(nonce: &str) -> MarkReader {
        MarkReader {
            prefix: [MARK, nonce.as_bytes(), b" "].concat(),
            line: Vec::new(),
            skipping: false,
        }
    }

    /// The events of the lines `bytes` completes; a marked line that is no event is dropped.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<PeerEvent> {
        let mut events = Vec::new();
        for chunk in bytes.split_inclusive(|&b| b == b'\n') {
            if self.line.len().saturating_add(chunk.len()) > LINE_MAX {
                (self.line, self.skipping) = (Vec::new(), true);
            } else if !self.skipping {
                self.line.extend_from_slice(chunk);
            }
            if !chunk.ends_with(b"\n") {
                continue;
            }
            let json = self.line.strip_prefix(self.prefix.as_slice());
            let event = json.and_then(|json| serde_json::from_slice(json).ok());
            events.extend(event.filter(|_| !self.skipping));
            (self.line, self.skipping) = (Vec::new(), false);
        }
        events
    }
}

/// The home's grant: the snapshot to run, and the length of the pack that follows.
pub fn go_line(commit: &str, n: u64) -> Vec<u8> {
    format!("go {commit} {n}\n").into_bytes()
}

/// How a sent run ended, as the trailer on the session's stderr says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Exit(i32),
    Refused,
    LostLease,
    LostWorker,
    LostPrepare(i32),
}

impl Verdict {
    /// A newline, the mark with the verdict, and a newline: one write.
    pub fn trailer(&self, nonce: &str) -> Vec<u8> {
        let text = match self {
            Verdict::Exit(n) => format!("exit={n}"),
            Verdict::Refused => "refused".into(),
            Verdict::LostLease => "lost=lease".into(),
            Verdict::LostWorker => "lost=worker".into(),
            Verdict::LostPrepare(n) => format!("lost=prepare exit={n}"),
        };
        [b"\n", &marked(nonce, text.as_bytes())[..]].concat()
    }

    /// The verdict of a mark `StreamFilter` returned, under `nonce` only.
    pub fn parse_trailer(line: &[u8], nonce: &str) -> Option<Verdict> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let text = line.strip_prefix(MARK)?.strip_prefix(nonce.as_bytes())?;
        let text = std::str::from_utf8(text.strip_prefix(b" ")?).ok()?;
        let number = |n: &str| n.parse().ok();
        match text {
            "refused" => Some(Verdict::Refused),
            "lost=lease" => Some(Verdict::LostLease),
            "lost=worker" => Some(Verdict::LostWorker),
            _ => match text.strip_prefix("lost=prepare exit=") {
                Some(n) => number(n).map(Verdict::LostPrepare),
                None => number(text.strip_prefix("exit=")?).map(Verdict::Exit),
            },
        }
    }
}

/// The mark that ends stdout, as the trailer ends stderr.
pub fn end_mark(nonce: &str) -> Vec<u8> {
    [b"\n", &marked(nonce, b"end")[..]].concat()
}

/// After `go`, one of the session's streams: the command's output passes on byte for byte up to
/// this nonce's mark, which is taken with the one newline before it. Only what could still begin
/// that newline and mark is held back; nothing after the mark is read.
pub struct StreamFilter {
    head: Vec<u8>,
    held: Vec<u8>,
    done: bool,
}

impl StreamFilter {
    pub fn new(nonce: &str) -> StreamFilter {
        StreamFilter {
            head: [b"\n", MARK, nonce.as_bytes(), b" "].concat(),
            held: Vec::new(),
            done: false,
        }
    }

    /// The bytes to pass on, and the mark without its newlines once its line is complete.
    pub fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
        let mut out = Vec::new();
        if self.done {
            return (out, None);
        }
        for &b in bytes {
            if self.held.len() >= self.head.len() {
                if b == b'\n' {
                    self.done = true;
                    return (out, Some(self.held.split_off(1)));
                }
                self.held.push(b);
            } else if self.head.get(self.held.len()) == Some(&b) {
                self.held.push(b);
            } else {
                // The head's only newline is its first byte, so nothing held can begin it again.
                out.append(&mut self.held);
                if b == b'\n' {
                    self.held.push(b);
                } else {
                    out.push(b);
                }
            }
        }
        (out, None)
    }

    /// What is held back, for a stream that ended without its mark.
    pub fn finish(self) -> Vec<u8> {
        self.held
    }
}

/// A relative path that stays inside its root: no leading `/`, no `..` component. Empty is the
/// root itself.
pub fn valid_relative(s: &str) -> bool {
    !s.starts_with('/') && s.split('/').all(|c| c != "..")
}

/// A commit id, SHA-1 or SHA-256: it also keeps a value starting with `-` from reaching `git`.
pub fn valid_commit(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && lower_hex(s)
}

/// A `prepare` key: 64 lowercase hex.
pub fn valid_key(s: &str) -> bool {
    s.len() == 64 && lower_hex(s)
}

fn lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    /// The offer and each peer event survive a round trip; an event names itself in `ev`.
    #[test]
    fn requests_and_events_round_trip() {
        let offer = OfferRequest {
            pool: POOL,
            nonce: N.into(),
            caller: "alpha".into(),
            repo: "examplemac".into(),
            label: "go test@proj".into(),
            argv: vec!["go".into(), "test".into()],
            subdir: "sub/".into(),
            restart: "no".into(),
            mem_mib: Some(512),
            timeout_s: None,
            age_ms: 61_000,
            needs: vec!["go".into()],
            prepare: Some("make deps".into()),
            key: Some("ab".repeat(32)),
            stage: false,
        };
        let json = serde_json::to_vec(&offer).unwrap();
        assert_eq!(
            serde_json::from_slice::<OfferRequest>(&json).unwrap(),
            offer
        );
        let events = [
            PeerEvent::Offer {
                eligible: true,
                missing: vec![],
                bases: vec!["ab".repeat(20)],
                prepared: false,
            },
            PeerEvent::Queued { exp_s: Some(30) },
            PeerEvent::Ready {
                d_s: None,
                prepared: true,
                forced: false,
            },
            PeerEvent::Withdrawn {
                why: "cancelled".into(),
            },
        ];
        for (event, ev) in events
            .into_iter()
            .zip(["offer", "queued", "ready", "withdrawn"])
        {
            let json = serde_json::to_vec(&event).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(value["ev"], ev);
            assert_eq!(serde_json::from_slice::<PeerEvent>(&json).unwrap(), event);
        }
        assert_eq!(
            go_line(&"ab".repeat(20), 7),
            format!("go {} 7\n", "ab".repeat(20)).as_bytes()
        );
    }

    /// Each verdict's trailer comes out of the filter as its mark and parses back, under its own
    /// nonce only. Mutation: compare the mark without the nonce, and another nonce's parses.
    #[test]
    fn trailers_parse_under_their_nonce_only() {
        let verdicts = [
            Verdict::Exit(0),
            Verdict::Exit(75),
            Verdict::Refused,
            Verdict::LostLease,
            Verdict::LostWorker,
            Verdict::LostPrepare(2),
        ];
        for verdict in verdicts {
            let (out, mark) = StreamFilter::new(N).feed(&verdict.trailer(N));
            let mark = mark.unwrap();
            assert_eq!(
                (out.len(), Verdict::parse_trailer(&mark, N)),
                (0, Some(verdict))
            );
            assert_eq!(Verdict::parse_trailer(&mark, OTHER), None);
        }
        let (_, end) = StreamFilter::new(N).feed(&end_mark(N));
        assert_eq!(
            end.unwrap(),
            format!("\x1ecoreslot-pool {N} end").as_bytes()
        );
    }

    /// Output before the mark passes byte for byte however the stream is split: without a final
    /// newline, with `\r\n`, with another nonce's mark, and without any mark once finished.
    /// Mutation: hold back nothing, and the mark's own bytes pass on.
    #[test]
    fn the_filter_passes_output_at_every_split() {
        let forged = format!("x\n\x1ecoreslot-pool {OTHER} exit=0\ny");
        let outputs = ["", "abc", "a\r\nb\r\n", "\n\n", forged.as_str()];
        for output in outputs {
            let stream = [output.as_bytes(), &end_mark(N), b"after"].concat();
            for at in 0..=stream.len() {
                let (head, tail) = stream.split_at(at);
                let mut filter = StreamFilter::new(N);
                let (mut out, first) = filter.feed(head);
                let (rest, second) = filter.feed(tail);
                out.extend(rest);
                assert_eq!(out, output.as_bytes(), "{output:?} split at {at}");
                let mark = first.or(second).unwrap();
                assert_eq!(mark, format!("\x1ecoreslot-pool {N} end").as_bytes());
            }
            let cut = [output.as_bytes(), b"\n\x1ecoreslot-po"].concat();
            let mut filter = StreamFilter::new(N);
            let (mut out, mark) = filter.feed(&cut);
            out.extend(filter.finish());
            assert_eq!((out, mark), (cut, None));
        }
    }

    /// Before `go` only this nonce's marked lines count: a login shell's line, another nonce's
    /// mark and a marked line over 1 MiB are dropped, and the next line is read again.
    /// Mutations: no length bound (the long line is yielded); no resynchronising after it.
    #[test]
    fn the_mark_reader_keeps_only_its_marked_lines() {
        let event = PeerEvent::Queued { exp_s: Some(5) };
        let json = serde_json::to_vec(&event).unwrap();
        let long = PeerEvent::Withdrawn {
            why: "x".repeat(LINE_MAX),
        };
        let mut input = b"Last login: today\n".to_vec();
        input.extend(marked(OTHER, &json));
        input.extend(marked(N, &serde_json::to_vec(&long).unwrap()));
        input.extend(marked(N, &json));
        let mut reader = MarkReader::new(N);
        let got: Vec<PeerEvent> = input.chunks(4096).flat_map(|c| reader.feed(c)).collect();
        assert_eq!(got, [event]);
    }

    /// Mutations: let `..` through as a component, and its rows pass; take 39 digits.
    #[test]
    fn the_grammar() {
        let rows = [
            ("", true),
            ("a/b/", true),
            ("a..b/c", true),
            ("../x", false),
        ];
        let rows = rows
            .into_iter()
            .chain([("..", false), ("a/../b", false), ("/a", false)]);
        for (path, ok) in rows {
            assert_eq!(valid_relative(path), ok, "{path:?}");
        }
        let (c40, c64) = ("0a".repeat(20), "0a".repeat(32));
        assert!(valid_commit(&c40) && valid_commit(&c64) && valid_key(&c64));
        let dash = format!("-x{}", "0".repeat(38));
        let bad = [
            &c40[1..],
            &format!("{c40}0"),
            &c40.to_uppercase(),
            &dash,
            "",
        ];
        for commit in bad {
            assert!(!valid_commit(commit), "{commit:?}");
        }
        for key in [c40.as_str(), &c64[1..], &c64.to_uppercase(), ""] {
            assert!(!valid_key(key), "{key:?}");
        }
    }

    /// Mutation: a fixed nonce, and two are equal.
    #[test]
    fn nonces_are_32_hex_and_differ() {
        let (a, b) = (nonce(), nonce());
        assert!(a.len() == 32 && valid_key(&a.repeat(2)), "{a}");
        assert_ne!(a, b);
    }
}
