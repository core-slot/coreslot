//! The bodies of a ticket and a hold (PROTOCOL.md sections 7.3 and 7.4) at format 8. The keys of
//! the Docker forwarder and of the VM wait, and a ticket's `typical_s`, are not in these tables:
//! a format-7 client that writes them writes unknown keys, which are read and dropped.

use std::fmt::Display;

use crate::spec::{HoldName, Label, MAX_NEED_MIB, Mib, Ns, Pid, PoolName, WallNs};
use crate::wire::strict::{ANY_INT, Malformed, StrictObject, check, malformed, read_strict};

/// The body of a queue entry (PROTOCOL.md section 7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub label: Label,
    /// 1 to `MAX_NEED_MIB`.
    pub need: Mib,
    /// The run's arrival, at least 0.
    pub created_ns: WallNs,
    /// A stopped run coming back; omitted when false.
    pub restart: bool,
    /// Optional: the home machine of a run offered here.
    pub pool_from: Option<PoolName>,
}

/// The body of a holds entry (PROTOCOL.md section 7.4): the reservation of a run and what its run
/// last measured. Its `pid` and `start_ns` are its name's. A `need` of 0 reserves nothing: a run
/// outside the budget. The optional keys read as 0 or false when absent, and the writer omits them
/// then; `target` is `None` when absent, and present it is at least 1.
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    pub label: Label,
    pub pid: Pid,
    pub start_ns: WallNs,
    pub arrival_ns: WallNs,
    /// 0 to `MAX_NEED_MIB`.
    pub need: Mib,
    /// Optional: the label's typical run time in seconds, 0 when it has none.
    pub typical_s: u64,
    pub stops: u64,
    /// 0 to `MAX_NEED_MIB`; 0 when not measured.
    pub footprint: Mib,
    pub d_user_ns: Ns,
    pub d_sys_ns: Ns,
    pub d_page_wait_ns: Ns,
    /// 0 to 1.
    pub normal_share: f64,
    pub sampled_ns: WallNs,
    pub victim: bool,
    pub learned: bool,
    pub child_exited: bool,
    /// Optional: the attempt's user and system time so far.
    pub cpu_ns: Ns,
    /// Optional: the label's typical user and system seconds, at least 0; 0 when unknown.
    pub typical_cpu_s: f64,
    /// Optional: the run's smoothed stall share, 0 to 1.
    pub stall_ewma: f64,
    /// Optional: container work, so never a stop round's victim.
    pub container: bool,
    /// Optional: how long the tree has used next to no CPU, in seconds.
    pub no_cpu_s: u64,
    /// Optional: the need the hold was admitted with, 0 to `MAX_NEED_MIB`; 0 when `need` is it.
    pub asked: Mib,
    /// Optional: the holder acted on a request to trim it.
    pub trimmed: bool,
    /// Optional: the target the holder applies, 1 to `MAX_NEED_MIB` when present.
    pub target: Option<Mib>,
    /// Optional: admitted at once on a start request, whatever the room.
    pub forced: bool,
    /// Optional: the home machine of a run offered here.
    pub pool_from: Option<PoolName>,
}

impl Ticket {
    pub fn decode(b: &[u8]) -> Result<Self, Malformed> {
        let o = read_strict(b)?;
        Ok(Ticket {
            label: label(&o)?,
            need: mib(&o, "need_mib", 1)?,
            created_ns: wall(&o, "created_ns")?,
            restart: o
                .optional("restart", StrictObject::boolean)?
                .unwrap_or(false),
            pool_from: o.optional("pool_from", pool_name)?,
        })
    }

    /// The body, with the table's keys in its order, or `Malformed` for a ticket no reader would
    /// accept (a need of 0 or above `MAX_NEED_MIB`, a negative `created_ns`). It stops a caller
    /// that built a ticket outside the rules from publishing a body every reader refuses; its
    /// anchor is [`Ticket::decode`], which reads the body back, so the two cannot disagree.
    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        let mut w = Writer::new();
        w.string("label", self.label.as_bytes());
        w.value("need_mib", self.need.0);
        w.value("created_ns", self.created_ns.0);
        w.option("restart", true, self.restart);
        if let Some(p) = &self.pool_from {
            w.string("pool_from", p.as_str().as_bytes());
        }
        let b = w.end();
        Ticket::decode(&b).map(|_| b)
    }
}

impl Hold {
    /// Reads the body of the hold named `name`. A body whose `pid` or `start_ns` is not the
    /// name's is malformed (PROTOCOL.md section 7.4), and so is one whose pid no name can carry.
    pub fn decode(b: &[u8], name: &HoldName) -> Result<Self, Malformed> {
        let o = read_strict(b)?;
        let pid = Pid::new(o.int("pid", 0..=i64::MAX)?);
        let pid = pid.ok_or_else(|| malformed("\"pid\" is not in [1, 2147483647]"))?;
        let start_ns = wall(&o, "start_ns")?;
        let named = pid == name.pid && start_ns == name.start_ns;
        check(named, "pid and start_ns are not the hold name's")?;
        let mib0 = |o: &StrictObject, key: &str| mib(o, key, 0);
        Ok(Hold {
            label: label(&o)?,
            pid,
            start_ns,
            arrival_ns: wall(&o, "arrival_ns")?,
            need: mib0(&o, "need_mib")?,
            typical_s: o.optional("typical_s", count)?.unwrap_or(0),
            stops: count(&o, "stops")?,
            footprint: mib0(&o, "footprint_mib")?,
            d_user_ns: Ns(count(&o, "d_user_ns")?),
            d_sys_ns: Ns(count(&o, "d_sys_ns")?),
            d_page_wait_ns: Ns(count(&o, "d_page_wait_ns")?),
            normal_share: share(&o, "normal_share")?,
            sampled_ns: wall(&o, "sampled_ns")?,
            victim: o.boolean("victim")?,
            learned: o.boolean("learned")?,
            child_exited: o.boolean("child_exited")?,
            cpu_ns: Ns(o.optional("cpu_ns", count)?.unwrap_or(0)),
            typical_cpu_s: o.optional("typical_cpu_s", seconds)?.unwrap_or(0.0),
            stall_ewma: o.optional("stall_ewma", share)?.unwrap_or(0.0),
            container: o
                .optional("container", StrictObject::boolean)?
                .unwrap_or(false),
            no_cpu_s: o.optional("no_cpu_s", count)?.unwrap_or(0),
            asked: o.optional("asked_mib", mib0)?.unwrap_or(Mib(0)),
            trimmed: o
                .optional("trimmed", StrictObject::boolean)?
                .unwrap_or(false),
            target: o.optional("target_mib", |o, key| mib(o, key, 1))?,
            forced: o
                .optional("forced", StrictObject::boolean)?
                .unwrap_or(false),
            pool_from: o.optional("pool_from", pool_name)?,
        })
    }

    /// The body, with the table's keys in its order, padded with spaces to `len`: a holder
    /// rewrites its body in place, and the file never shrinks (PROTOCOL.md section 7.4). A body
    /// longer than `len` is returned whole. A hold no reader would accept is `Malformed`: a
    /// non-finite or out-of-range share, an amount above `MAX_NEED_MIB`, a target of 0, a count
    /// above `i64::MAX`, a negative time, or a padded body over 8 KiB. It stops a holder whose
    /// value went outside the rules from rewriting its body into one every reader drops; its
    /// anchor is [`Hold::decode`], which reads the padded body back, so the two cannot disagree.
    pub fn encode_padded(&self, len: usize) -> Result<Vec<u8>, Malformed> {
        let mut w = Writer::new();
        w.string("label", self.label.as_bytes());
        w.value("pid", self.pid.get());
        w.value("start_ns", self.start_ns.0);
        w.value("arrival_ns", self.arrival_ns.0);
        w.value("need_mib", self.need.0);
        w.option("typical_s", self.typical_s, self.typical_s != 0);
        w.value("stops", self.stops);
        w.value("footprint_mib", self.footprint.0);
        w.value("d_user_ns", self.d_user_ns.0);
        w.value("d_sys_ns", self.d_sys_ns.0);
        w.value("d_page_wait_ns", self.d_page_wait_ns.0);
        w.value("normal_share", self.normal_share);
        w.value("sampled_ns", self.sampled_ns.0);
        w.value("victim", self.victim);
        w.value("learned", self.learned);
        w.value("child_exited", self.child_exited);
        w.option("cpu_ns", self.cpu_ns.0, self.cpu_ns.0 != 0);
        w.option(
            "typical_cpu_s",
            self.typical_cpu_s,
            self.typical_cpu_s != 0.0,
        );
        w.option("stall_ewma", self.stall_ewma, self.stall_ewma != 0.0);
        w.option("container", true, self.container);
        w.option("no_cpu_s", self.no_cpu_s, self.no_cpu_s != 0);
        w.option("asked_mib", self.asked.0, self.asked.0 != 0);
        w.option("trimmed", true, self.trimmed);
        let target = self.target.map_or(0, |t| t.0);
        w.option("target_mib", target, self.target.is_some());
        w.option("forced", true, self.forced);
        if let Some(p) = &self.pool_from {
            w.string("pool_from", p.as_str().as_bytes());
        }
        let mut b = w.end();
        b.resize(b.len().max(len), b' ');
        let (start_ns, pid, display) = (self.start_ns, self.pid, Vec::new());
        let name = HoldName {
            start_ns,
            pid,
            seq: 0,
            display,
        };
        Hold::decode(&b, &name).map(|_| b)
    }
}

fn label(o: &StrictObject) -> Result<Label, Malformed> {
    let text = o.str("label")?.as_bytes().to_vec();
    Label::new(text).map_err(|e| malformed(format!("\"label\" is not a label: {e:?}")))
}

fn pool_name(o: &StrictObject, key: &str) -> Result<PoolName, Malformed> {
    PoolName::new(o.str(key)?).ok_or_else(|| malformed(format!("{key:?} is not a pool name")))
}

/// An integer of at least 0.
fn count(o: &StrictObject, key: &str) -> Result<u64, Malformed> {
    Ok(o.int(key, 0..=i64::MAX)?.unsigned_abs())
}

fn wall(o: &StrictObject, key: &str) -> Result<WallNs, Malformed> {
    Ok(WallNs(o.int(key, 0..=i64::MAX)?))
}

/// An amount from `lo` to `MAX_NEED_MIB`.
fn mib(o: &StrictObject, key: &str, lo: u64) -> Result<Mib, Malformed> {
    let n = u64::try_from(o.int(key, ANY_INT)?).ok();
    let n = n.filter(|n| (lo..=MAX_NEED_MIB).contains(n));
    n.map(Mib).ok_or_else(|| {
        malformed(format!(
            "{key:?} is not an integer in [{lo}, {MAX_NEED_MIB}]"
        ))
    })
}

fn number(o: &StrictObject, key: &str, hi: f64) -> Result<f64, Malformed> {
    let f = o.float(key)?;
    check(
        (0.0..=hi).contains(&f),
        &format!("{key:?} is not in [0, {hi}]"),
    )?;
    Ok(f)
}

/// A share, from 0 to 1.
fn share(o: &StrictObject, key: &str) -> Result<f64, Malformed> {
    number(o, key, 1.0)
}

fn seconds(o: &StrictObject, key: &str) -> Result<f64, Malformed> {
    number(o, key, f64::MAX)
}

/// A body being written: compact JSON, its keys in the order they are added.
struct Writer(Vec<u8>);

impl Writer {
    fn new() -> Writer {
        Writer(vec![b'{'])
    }

    fn key(&mut self, key: &str) {
        if self.0.len() > 1 {
            self.0.push(b',');
        }
        self.0.extend_from_slice(format!("\"{key}\":").as_bytes());
    }

    fn value(&mut self, key: &str, v: impl Display) {
        self.key(key);
        self.0.extend_from_slice(v.to_string().as_bytes());
    }

    /// An optional key, written only when `present`.
    fn option(&mut self, key: &str, v: impl Display, present: bool) {
        if present {
            self.value(key, v);
        }
    }

    /// A string of UTF-8 bytes: a quote, a backslash and the C0 controls escaped, the rest as is.
    fn string(&mut self, key: &str, text: &[u8]) {
        self.key(key);
        self.0.push(b'"');
        for &c in text {
            match c {
                b'"' | b'\\' => self.0.extend_from_slice(&[b'\\', c]),
                0..0x20 => self.0.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
                _ => self.0.push(c),
            }
        }
        self.0.push(b'"');
    }

    fn end(mut self) -> Vec<u8> {
        self.0.push(b'}');
        self.0
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::wire::files::Cancel;
    use crate::wire::strict::MAX_BODY_BYTES;
    use serde_json::Value;
    use std::path::Path;

    const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/wire/bodies");

    /// Cases that exist only for a key format 8 removed. Under format 8 the key is unknown, so the
    /// body is accepted.
    const REMOVED_KEY_CASES: [&str; 5] = [
        "ticket/bad-docker-need-zero",
        "ticket/bad-typical-s-negative",
        "hold/bad-docker-footprint-negative",
        "hold/bad-docker-growth-negative",
        "hold/bad-docker-note-uppercase",
    ];

    /// Valid in format 7, whose pid may be 0 or any 64-bit value: no hold name carries such a pid
    /// (a pid is 1 to `i32::MAX`), so its body is malformed.
    const PID_RULE_CASES: [&str; 2] = ["hold/ok-minimal", "hold/ok-largest-possible"];

    fn removed_key(kind: &str, key: &str) -> bool {
        key.starts_with("docker_") || (kind == "ticket" && key == "typical_s")
    }

    fn label(s: &[u8]) -> Label {
        Label::new(s.to_vec()).unwrap()
    }

    fn name(pid: i64, start: i64) -> HoldName {
        let pid = Pid::new(pid).unwrap();
        let display = Vec::new();
        HoldName {
            start_ns: WallNs(start),
            pid,
            seq: 1,
            display,
        }
    }

    /// The name a hold body would sit under: its own pid and start, where it has them.
    fn name_of(body: &[u8]) -> HoldName {
        let o = read_strict(body).ok();
        let pid = o.as_ref().and_then(|o| o.int("pid", ANY_INT).ok());
        let start = o.as_ref().and_then(|o| o.int("start_ns", ANY_INT).ok());
        match (pid.and_then(Pid::new), start) {
            (Some(_), Some(start)) => name(pid.unwrap(), start),
            _ => name(4711, 5),
        }
    }

    /// The canonical encoding of what a decoder of `kind` reads from `body`.
    fn codec(kind: &str, body: &[u8], hold_name: &HoldName) -> Result<Vec<u8>, Malformed> {
        match kind {
            "ticket" => Ticket::decode(body).and_then(|t| t.encode()),
            "hold" => Hold::decode(body, hold_name).and_then(|h| h.encode_padded(0)),
            _ => Cancel::decode(body).map(|c| c.encode().unwrap()),
        }
    }

    fn corpus() -> Vec<(String, String, Vec<u8>)> {
        let mut cases = Vec::new();
        for kind in ["cancel", "hold", "ticket"] {
            let mut files: Vec<_> = std::fs::read_dir(Path::new(CORPUS).join(kind))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|x| x == "body"))
                .collect();
            files.sort();
            for path in files {
                let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
                cases.push((kind.to_owned(), stem, std::fs::read(&path).unwrap()));
            }
        }
        cases
    }

    fn json(b: &[u8]) -> Value {
        serde_json::from_slice(b).unwrap()
    }

    // Every body of the corpus gives the verdict its file names. Mutations: accept a need_mib of
    // 0 (the ticket's range starting at 0) and `bad-need-mib-zero` is accepted, red; read
    // target_mib with 0 allowed and the hold's target test goes red; read pool_from as any
    // string and both `bad-pool-from-grammar` cases are accepted.
    #[test]
    fn corpus_verdicts() {
        let cases = corpus();
        let count = |kind: &str| cases.iter().filter(|c| c.0 == kind).count();
        assert_eq!(
            (count("cancel"), count("hold"), count("ticket")),
            (15, 82, 69)
        );
        for (kind, stem, body) in &cases {
            let case = format!("{kind}/{stem}");
            let dir = Path::new(CORPUS).join(kind);
            let got = codec(kind, body, &name_of(body));
            if REMOVED_KEY_CASES.contains(&case.as_str()) {
                assert!(got.is_ok(), "{case}: {got:?}");
            } else if PID_RULE_CASES.contains(&case.as_str()) {
                assert!(got.unwrap_err().0.contains("pid"), "{case}");
            } else if stem.starts_with("bad-") {
                assert!(got.is_err(), "{case} accepted");
                assert!(dir.join(format!("{stem}.why")).exists(), "{case}");
            } else {
                assert!(stem.starts_with("ok-"), "{case}");
                let enc = got.unwrap_or_else(|e| panic!("{case}: {e}"));
                let expect = std::fs::read(dir.join(format!("{stem}.expect.json"))).unwrap();
                let mut want = json(&expect);
                want.as_object_mut()
                    .unwrap()
                    .retain(|k, _| !removed_key(kind, k));
                assert_eq!(json(&enc), want, "{case}");
                // The expectation is itself a valid body and reads as the same value.
                assert_eq!(codec(kind, &expect, &name_of(&expect)), Ok(enc), "{case}");
            }
        }
    }

    #[test]
    fn ticket_shape() {
        let t = Ticket {
            label: label(b"gate:unit"),
            need: Mib(3072),
            created_ns: WallNs(1791720000000000000),
            restart: false,
            pool_from: None,
        };
        let plain = br#"{"label":"gate:unit","need_mib":3072,"created_ns":1791720000000000000}"#;
        assert_eq!(t.encode().unwrap(), plain);
        let back = Ticket {
            restart: true,
            ..t.clone()
        };
        let b = back.encode().unwrap();
        assert!(b.ends_with(br#""created_ns":1791720000000000000,"restart":true}"#));
        assert_eq!(Ticket::decode(&b), Ok(back));
        // A format-7 client's typical_s and docker_need_mib are unknown keys: dropped.
        let old = br#"{"label":"gate:unit","need_mib":3072,"created_ns":1791720000000000000,"typical_s":-1,"docker_need_mib":0}"#;
        assert_eq!(
            Ticket::decode(old).and_then(|t| t.encode()),
            Ok(plain.to_vec())
        );
        // Text a JSON writer must escape, and text it may leave alone, read back the same.
        let odd = Ticket {
            label: label("<a&b>\u{2028}\x01\x1f\x7f\"\\/\u{e9}".as_bytes()),
            ..t
        };
        assert_eq!(Ticket::decode(&odd.encode().unwrap()), Ok(odd));
    }

    fn hold() -> Hold {
        Hold {
            label: label(b"x"),
            pid: Pid::new(7300).unwrap(),
            start_ns: WallNs(3),
            arrival_ns: WallNs(2),
            need: Mib(2048),
            typical_s: 0,
            stops: 1,
            footprint: Mib(900),
            d_user_ns: Ns(10),
            d_sys_ns: Ns(20),
            d_page_wait_ns: Ns(30),
            normal_share: 0.04,
            sampled_ns: WallNs(40),
            victim: true,
            learned: true,
            child_exited: false,
            cpu_ns: Ns(0),
            typical_cpu_s: 0.0,
            stall_ewma: 0.0,
            container: false,
            no_cpu_s: 0,
            asked: Mib(0),
            trimmed: false,
            target: None,
            forced: false,
            pool_from: None,
        }
    }

    // A hold without an optional key is written without it, so a plain body is the bytes a client
    // without the keys writes; set, each is written in the table's order and reads back.
    #[test]
    fn hold_shape() {
        let h = hold();
        let n = name(7300, 3);
        let plain = br#"{"label":"x","pid":7300,"start_ns":3,"arrival_ns":2,"need_mib":2048,"stops":1,"footprint_mib":900,"d_user_ns":10,"d_sys_ns":20,"d_page_wait_ns":30,"normal_share":0.04,"sampled_ns":40,"victim":true,"learned":true,"child_exited":false}"#;
        assert_eq!(h.encode_padded(0).unwrap(), plain);
        assert_eq!(Hold::decode(plain, &n), Ok(h.clone()));
        let trimmed = Hold {
            need: Mib(600),
            asked: Mib(4000),
            trimmed: true,
            ..h.clone()
        };
        let b = trimmed.encode_padded(0).unwrap();
        assert!(b.ends_with(br#""child_exited":false,"asked_mib":4000,"trimmed":true}"#));
        let target = Hold {
            target: Some(Mib(3072)),
            ..trimmed
        };
        let b = target.encode_padded(0).unwrap();
        assert!(b.ends_with(br#""trimmed":true,"target_mib":3072}"#));
        assert_eq!(Hold::decode(&b, &n), Ok(target));
        let zero = String::from_utf8(b).unwrap().replace("3072}", "0}");
        assert!(Hold::decode(zero.as_bytes(), &n).is_err(), "target_mib 0");
        let all = Hold {
            typical_s: 40,
            cpu_ns: Ns(8),
            typical_cpu_s: 10.5,
            stall_ewma: 0.25,
            container: true,
            no_cpu_s: 2100,
            asked: Mib(4000),
            trimmed: true,
            target: Some(Mib(1)),
            forced: true,
            ..h.clone()
        };
        let full = br#"{"label":"x","pid":7300,"start_ns":3,"arrival_ns":2,"need_mib":2048,"typical_s":40,"stops":1,"footprint_mib":900,"d_user_ns":10,"d_sys_ns":20,"d_page_wait_ns":30,"normal_share":0.04,"sampled_ns":40,"victim":true,"learned":true,"child_exited":false,"cpu_ns":8,"typical_cpu_s":10.5,"stall_ewma":0.25,"container":true,"no_cpu_s":2100,"asked_mib":4000,"trimmed":true,"target_mib":1,"forced":true}"#;
        assert_eq!(all.encode_padded(0).unwrap(), full);
        assert_eq!(Hold::decode(full, &n), Ok(all));
        // pid and start_ns are the name's.
        assert!(Hold::decode(plain, &name(7301, 3)).is_err());
        assert!(Hold::decode(plain, &name(7300, 4)).is_err());
    }

    // A rewrite is padded with spaces to the length it replaces, never shorter. Mutation: pad to
    // one byte less than the length asked; the length check goes red.
    #[test]
    fn hold_padded() {
        let h = hold();
        let plain = h.encode_padded(0).unwrap();
        for len in [0, plain.len() - 1, plain.len(), plain.len() + 1, 4096] {
            let b = h.encode_padded(len).unwrap();
            assert_eq!(b.len(), len.max(plain.len()), "{len}");
            assert_eq!(b[..plain.len()], plain[..]);
            assert!(b[plain.len()..].iter().all(|&c| c == b' '));
            assert_eq!(Hold::decode(&b, &name(7300, 3)), Ok(h.clone()));
        }
    }

    /// 128 bytes of control characters, each written as six bytes.
    fn largest_label() -> Label {
        let controls = (0u8..0x20).filter(|c| !b"\x08\t\n\x0c\r".contains(c));
        label(&controls.cycle().take(128).collect::<Vec<_>>())
    }

    #[test]
    fn largest_bodies_fit() {
        let max = i64::MAX.unsigned_abs();
        let h = Hold {
            label: largest_label(),
            pid: Pid::new(i32::MAX.into()).unwrap(),
            start_ns: WallNs(i64::MAX),
            arrival_ns: WallNs(i64::MAX),
            need: Mib(MAX_NEED_MIB),
            typical_s: max,
            stops: max,
            footprint: Mib(MAX_NEED_MIB),
            d_user_ns: Ns(max),
            d_sys_ns: Ns(max),
            d_page_wait_ns: Ns(max),
            normal_share: 1.0,
            sampled_ns: WallNs(i64::MAX),
            victim: true,
            learned: true,
            child_exited: true,
            cpu_ns: Ns(max),
            typical_cpu_s: f64::MAX,
            stall_ewma: f64::from_bits(1),
            container: true,
            no_cpu_s: max,
            asked: Mib(MAX_NEED_MIB),
            trimmed: true,
            target: Some(Mib(MAX_NEED_MIB)),
            forced: true,
            pool_from: PoolName::new(&"a".repeat(63)),
        };
        let b = h.encode_padded(0).unwrap();
        assert!(b.len() <= MAX_BODY_BYTES, "{}", b.len());
        assert_eq!(Hold::decode(&b, &name(i32::MAX.into(), i64::MAX)), Ok(h));
        let t = Ticket {
            label: largest_label(),
            need: Mib(MAX_NEED_MIB),
            created_ns: WallNs(i64::MAX),
            restart: true,
            pool_from: PoolName::new(&"a".repeat(63)),
        };
        assert_eq!(Ticket::decode(&t.encode().unwrap()), Ok(t));
    }

    // The encoders refuse every value a reader refuses, one row per rule. Mutation: return the
    // body without reading it back, and every row goes red.
    #[test]
    fn encode_refuses() {
        const BIG: u64 = i64::MAX.unsigned_abs() + 1;
        const OVER: Mib = Mib(MAX_NEED_MIB + 1);
        let edits: [fn(&mut Hold); 22] = [
            |h| h.normal_share = f64::NAN,
            |h| h.stall_ewma = f64::INFINITY,
            |h| h.typical_cpu_s = f64::INFINITY,
            |h| h.typical_cpu_s = f64::NAN,
            |h| h.normal_share = 1.5,
            |h| h.stall_ewma = -0.5,
            |h| h.typical_cpu_s = -1.0,
            |h| h.target = Some(Mib(0)),
            |h| h.need = OVER,
            |h| h.footprint = OVER,
            |h| h.asked = OVER,
            |h| h.target = Some(OVER),
            |h| h.typical_s = BIG,
            |h| h.stops = BIG,
            |h| h.d_user_ns = Ns(BIG),
            |h| h.d_sys_ns = Ns(BIG),
            |h| h.d_page_wait_ns = Ns(BIG),
            |h| h.cpu_ns = Ns(BIG),
            |h| h.no_cpu_s = BIG,
            |h| h.start_ns = WallNs(-1),
            |h| h.arrival_ns = WallNs(-1),
            |h| h.sampled_ns = WallNs(-1),
        ];
        let accepted: Vec<_> = (edits.iter().enumerate())
            .filter_map(|(row, edit)| {
                let mut h = hold();
                edit(&mut h);
                h.encode_padded(0).is_ok().then_some(row)
            })
            .collect();
        assert!(accepted.is_empty(), "rows accepted: {accepted:?}");
        assert!(hold().encode_padded(MAX_BODY_BYTES).is_ok());
        assert!(hold().encode_padded(MAX_BODY_BYTES + 1).is_err());
        for (need, created_ns) in [(Mib(0), 0), (OVER, 0), (Mib(1), -1)] {
            let (label, created_ns) = (label(b"x"), WallNs(created_ns));
            let restart = false;
            let t = Ticket {
                label,
                need,
                created_ns,
                restart,
                pool_from: None,
            };
            assert!(t.encode().is_err(), "{t:?}");
        }
    }

    /// A deterministic generator (splitmix64).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(n).unwrap()).unwrap()
        }
    }

    /// Where JSON whitespace may go in a body: outside every string, beside a structural byte.
    fn gaps(body: &[u8]) -> Vec<usize> {
        let (mut out, mut in_str, mut esc) = (vec![0, body.len()], false, false);
        for (i, &c) in body.iter().enumerate() {
            match (in_str, esc, c) {
                (true, true, _) => esc = false,
                (true, false, b'\\') => esc = true,
                (_, false, b'"') => in_str = !in_str,
                (false, _, b'{' | b'}' | b'[' | b']' | b',' | b':') => out.extend([i, i + 1]),
                _ => {}
            }
        }
        out
    }

    /// `key` as it is, or with one of its bytes written as a `\u` escape.
    fn spelled(key: &str, rng: &mut Rng) -> String {
        match rng.below(key.len() + 1) {
            at if at < key.len() => {
                let (a, b) = (&key[..at], &key[at + 1..]);
                format!("{a}\\u{:04x}{b}", key.as_bytes()[at])
            }
            _ => key.to_owned(),
        }
    }

    /// Writes a second copy of one of the object's keys, at its start or its end; an object with
    /// none of the tables' first keys gets a fresh key twice.
    fn duplicate(b: &mut Vec<u8>, o: &StrictObject, rng: &mut Rng) {
        let known = ["label", "need_mib", "pid", "start_ns", "requested_ns"];
        let keys: Vec<_> = known.iter().filter(|k| o.has(k)).collect();
        let open = b.iter().position(|&c| c == b'{').unwrap() + 1;
        let close = b.iter().rposition(|&c| c == b'}').unwrap();
        let text = match keys.len() {
            0 => {
                let rest = b[open..close].iter().any(|c| !c.is_ascii_whitespace());
                let comma = if rest { "," } else { "" };
                let text = format!("\"fresh\":0,\"{}\":0{comma}", spelled("fresh", rng));
                b.splice(open..open, text.into_bytes());
                return;
            }
            n => format!("\"{}\":0", spelled(keys[rng.below(n)], rng)),
        };
        if rng.below(2) == 0 {
            b.splice(open..open, format!("{text},").into_bytes());
        } else {
            b.splice(close..close, format!(",{text}").into_bytes());
        }
    }

    // The fuzz seeds are the corpus. Each is mutated 2,000 times: a byte flipped, inserted or
    // deleted, a key duplicated (sometimes spelled with an escape), or whitespace added between
    // tokens. Nothing panics; every duplicate is refused; whitespace changes no verdict below the
    // size limit; whatever a decoder accepts re-encodes to a body it reads as the same value.
    // Mutation: compare keys before unescaping in the strict reader; an escaped duplicate is then
    // accepted and this goes red.
    #[test]
    fn mutated_corpus() {
        for (i, (kind, stem, seed)) in corpus().into_iter().enumerate() {
            let mut rng = Rng(u64::try_from(i).unwrap());
            let hold_name = name_of(&seed);
            let read = read_strict(&seed).ok();
            let verdict = codec(&kind, &seed, &hold_name).ok();
            for _ in 0..2000 {
                let mut b = seed.clone();
                match (rng.below(5), &read) {
                    (3, Some(o)) => {
                        duplicate(&mut b, o, &mut rng);
                        let out = read_strict(&b);
                        assert!(
                            out.is_err(),
                            "{kind}/{stem}: {}",
                            String::from_utf8_lossy(&b)
                        );
                    }
                    (4, Some(_)) => {
                        let at = gaps(&seed);
                        let at = at[rng.below(at.len())];
                        let ws: Vec<_> = (0..=rng.below(3))
                            .map(|_| b" \t\n\r"[rng.below(4)])
                            .collect();
                        b.splice(at..at, ws);
                        let fits = b.len() <= MAX_BODY_BYTES;
                        assert_eq!(read_strict(&b).is_ok(), fits, "{kind}/{stem}");
                        let got = codec(&kind, &b, &hold_name).ok();
                        assert_eq!(got, verdict.clone().filter(|_| fits), "{kind}/{stem}");
                    }
                    (op, _) => {
                        for _ in 0..1 + rng.below(4) {
                            let at = rng.below(b.len() + 1);
                            match op {
                                0 | 3 if at < b.len() => b[at] ^= 1 << rng.below(8),
                                1 | 4 => b.insert(at, u8::try_from(rng.below(256)).unwrap()),
                                _ if at < b.len() => _ = b.remove(at),
                                _ => {}
                            }
                        }
                        let _ = read_strict(&b);
                    }
                }
                if let Ok(enc) = codec(&kind, &b, &hold_name) {
                    assert_eq!(codec(&kind, &enc, &hold_name), Ok(enc), "{kind}/{stem}");
                }
            }
        }
    }
}
