//! A job's side files (PROTOCOL.md sections 7.5, 7.12, 7.13, 7.16 and 7.18): the entries named for
//! a ticket or a hold other than its own lock-carrying entry, and the steps of its life that remove
//! them. Which entries they are comes from the layout's `per_job` column alone.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use coreslot_sys::fs::{Dir, OpenHow};

use crate::errors::StateError;
use crate::spec::{HoldName, TicketId};
use crate::store::Store;
use crate::store::layout::{Entry, LAYOUT, MAX_ENTRIES, PerJob, read_names};
use crate::store::policy::{
    ENTRY_CLOSED, FILE_MODE, Stray, bytes_of, check, is_tmp_name, name_matches, unusable,
};
use crate::store::section::Section;
use crate::wire::files::Order;
use crate::wire::strict::MAX_BODY_BYTES;

/// A step of a job's life that removes some of its side files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A cancelled or withdrawn ticket's run removes its ticket.
    Withdrawal,
    /// An admitted ticket's run, its marks moved to its hold, removes its ticket.
    Admission,
    /// An attempt's hold is released, even when a descendant keeps it.
    Release,
    /// Reconciliation finds the file's job gone: for a mark, its ticket and its hold.
    Reconciliation,
    /// A trim request for another hold rewrites `trim.json`, keeping the holds `holds/` lists.
    TrimRewrite,
}

/// The steps at which a side file is removed, as Go 0.14 removes it, and no others: a cancel
/// request outlives an admission, and a hold's trim request outlives its release and every
/// reconciliation. A reset removes them all.
pub const fn removed_at(e: Entry) -> &'static [Step] {
    use Entry::*;
    use Step::*;
    match e {
        Cancel => &[Withdrawal, Reconciliation],
        Start | Order => &[Withdrawal, Admission, Reconciliation],
        Quiet | NoStop => &[Withdrawal, Admission, Release, Reconciliation],
        TrimJson => &[TrimRewrite],
        Format | AdmitLock | Gen | WatchJson | WatchMode | Degraded | Queue | Holds | Log
        | Telemetry | Config | Needs => &[],
    }
}

/// A job whose side files a step removes.
#[derive(Clone, Copy, Debug)]
pub enum Job<'a> {
    /// A ticket cancelled or withdrawn by its own run.
    Withdrawn(&'a TicketId),
    /// A ticket its run admitted, after its marks moved to the hold.
    Admitted(&'a TicketId),
    /// A hold released by its run.
    Released(&'a HoldName),
}

/// A hold's id, the first three fields of its name, which its marks and its trim request carry.
pub fn hold_id(name: &HoldName) -> Option<TicketId> {
    let order_key = u64::try_from(name.start_ns.0).ok()?;
    let (pid, seq) = (name.pid, name.seq);
    Some(TicketId {
        order_key,
        pid,
        seq,
    })
}

/// The side files of the ticket `id`: each entry named for a ticket, by its id.
pub fn of_ticket(id: &TicketId) -> impl Iterator<Item = (Entry, OsString)> {
    side_files(&[PerJob::OfTicket, PerJob::OfEither], Some(id.format()))
}

/// The side files of the hold `name`: each entry named for a hold, by its id.
pub fn of_hold(name: &HoldName) -> impl Iterator<Item = (Entry, OsString)> {
    side_files(
        &[PerJob::OfHold, PerJob::OfEither],
        hold_id(name).map(|i| i.format()),
    )
}

fn side_files(
    whose: &'static [PerJob],
    id: Option<String>,
) -> impl Iterator<Item = (Entry, OsString)> {
    let rows = LAYOUT
        .iter()
        .filter(move |r| !r.lock_carrying && r.per_job.is_some_and(|p| whose.contains(&p)));
    rows.filter_map(move |r| Some((r.entry, OsString::from(id.clone()?))))
}

/// Whether the entry `name` of `d` exists and passes the policy.
pub(crate) fn sound(d: &Dir, name: &std::ffi::OsStr) -> bool {
    let st = d.stat_at(name);
    st.is_ok_and(|st| check(Path::new(name), &st, false, ENTRY_CLOSED).is_ok())
}

impl Store {
    /// The entries of the directory `e` whose names match its grammar and that pass the policy,
    /// in name order: a stray is neither listed nor trusted.
    pub(crate) fn sound_entries(&self, e: Entry) -> Result<Vec<OsString>, StateError> {
        let Some(d) = self.existing_dir(e)? else {
            return Ok(Vec::new());
        };
        let mut names = read_names(&d, &self.path.join(e.row().name))?;
        names.retain(|n| name_matches(e, n.as_bytes()) && sound(&d, n));
        names.sort();
        Ok(names)
    }

    /// The order overrides (PROTOCOL.md section 7.12): each well-formed one's order key by its
    /// ticket's id, in name order, and how many entries were ignored: names outside the grammar,
    /// strays and malformed bodies. An override whose ticket is gone is listed; it orders nothing.
    pub fn orders(&self) -> Result<(Vec<(TicketId, u64)>, usize), StateError> {
        let (mut orders, mut ignored) = (Vec::new(), 0);
        let mut names = self.names(Entry::Order)?;
        names.sort();
        let read = || OpenHow {
            write: false,
            create_excl: false,
            append: false,
            mode: FILE_MODE,
        };
        for name in names {
            let Some(id) = TicketId::parse(name.as_bytes()) else {
                ignored += usize::from(!is_tmp_name(name.as_bytes()));
                continue;
            };
            let f = match self.open_entry(Entry::Order, &name, read()) {
                Ok(o) => o.file,
                Err(Stray::State(e)) => return Err(e),
                Err(Stray::Stray) => {
                    ignored += 1;
                    continue;
                }
                Err(_) => continue,
            };
            let mut body = Vec::new();
            let limit = u64::try_from(MAX_BODY_BYTES).unwrap_or(u64::MAX);
            let path = self.path.join(Entry::Order.row().name).join(&name);
            let got = f.take(limit.saturating_add(1)).read_to_end(&mut body);
            got.map_err(|e| unusable(&path, e))?;
            match Order::decode(&body).ok().map(|o| u64::try_from(o.order_ns)) {
                Some(Ok(key)) => orders.push((id, key)),
                _ => ignored += 1,
            }
        }
        Ok((orders, ignored))
    }
}

impl Section<'_> {
    /// Removes the side files of `of` that its step removes, and no others; the job's own ticket
    /// or hold is its caller's to remove. A missing file and a stray are left alone.
    pub fn remove_side_files(&self, of: Job) -> Result<(), StateError> {
        let (step, files): (Step, Vec<_>) = match of {
            Job::Withdrawn(id) => (Step::Withdrawal, of_ticket(id).collect()),
            Job::Admitted(id) => (Step::Admission, of_ticket(id).collect()),
            Job::Released(h) => (Step::Release, of_hold(h).collect()),
        };
        for (e, name) in files {
            match (removed_at(e).contains(&step), of) {
                (false, _) => {}
                (true, Job::Released(h)) if e == Entry::TrimJson => self.drop_trim(h)?,
                (true, _) => self.remove(e, &name)?,
            }
        }
        Ok(())
    }

    /// Writes the order override of the ticket `id` (a move), replacing an earlier one with a
    /// plain rename. An `order/` already holding 65,536 entries is a state error, unless one of
    /// them is `id`'s.
    pub fn write_order(&self, id: &TicketId, order_ns: u64) -> Result<(), StateError> {
        let name = OsString::from(id.format());
        let path = self.store.path.join(Entry::Order.row().name);
        let names = self.store.names(Entry::Order)?;
        if names.len() >= MAX_ENTRIES && !names.contains(&name) {
            let (path, entries) = (bytes_of(&path), names.len());
            return Err(StateError::Full { path, entries });
        }
        let order_ns = i64::try_from(order_ns).map_err(|_| unusable(&path, "above 2^63 - 1"))?;
        let body = Order { order_ns }
            .encode()
            .map_err(|m| unusable(&path, m.0))?;
        self.store.replace(Entry::Order, &name, &body)
    }
}

/// The ids of the live tickets and holds reconciliation's first step left, for its second.
#[derive(Default)]
pub(crate) struct LiveIds {
    pub(crate) tickets: HashSet<Vec<u8>>,
    pub(crate) holds: HashSet<Vec<u8>>,
}

impl LiveIds {
    /// Whether the side file `name` of `e` names a job still present, by the row's `per_job`.
    pub(crate) fn keep(&self, e: Entry, name: &[u8]) -> bool {
        let (t, h) = (self.tickets.contains(name), self.holds.contains(name));
        match e.row().per_job {
            Some(PerJob::OfTicket) => t,
            Some(PerJob::OfHold) => h,
            Some(PerJob::OfEither) => t || h,
            None => true,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::spec::Pid;
    use crate::store::policy::tests::{Scratch, ok, open};
    use crate::store::publish::tests::names;
    use crate::store::section::tests::{START, entered, hold};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    pub(crate) fn id(seq: u32) -> TicketId {
        let pid = Pid::new(4711).unwrap();
        TicketId {
            order_key: 1_791_720_000_000_000_000,
            pid,
            seq,
        }
    }

    pub(crate) fn hold_name(offset: i64) -> HoldName {
        let h = hold(offset, 64);
        HoldName::new(h.start_ns, h.pid, 0, &h.label).unwrap()
    }

    /// Every side file present, as `dir/name`, and `trim.json/<id>` for each hold of `holds`
    /// with a trim request.
    pub(crate) fn left(s: &Scratch, store: &Store, holds: &[&HoldName]) -> Vec<String> {
        let mut all = Vec::new();
        for dir in ["cancel", "start", "order", "quiet", "nostop"] {
            let p = s.state().join(dir);
            if p.exists() {
                all.extend(names(&p).into_iter().map(|n| format!("{dir}/{n}")));
            }
        }
        let trim = ok(store.read_trim());
        for h in holds {
            if trim.get(h).is_some() {
                all.push(format!("trim.json/{}", hold_id(h).unwrap().format()));
            }
        }
        all
    }

    /// Each kind of side file is listed once for its job, by the job's id, from the layout:
    /// the requests and marks of a ticket, the trim request and marks of a hold.
    #[test]
    fn side_files_come_from_the_layout() {
        let (t, h) = (id(1), hold_name(0));
        let hid = format!("{START:020}-0000004711-000000");
        assert_eq!(hold_id(&h).unwrap().format(), hid);
        let of: Vec<(Entry, String)> = of_ticket(&t)
            .chain(of_hold(&h))
            .map(|(e, n)| (e, n.into_string().unwrap()))
            .collect();
        use Entry::*;
        let want = [
            (Cancel, t.format()),
            (Start, t.format()),
            (Order, t.format()),
            (Quiet, t.format()),
            (NoStop, t.format()),
            (TrimJson, hid.clone()),
            (Quiet, hid.clone()),
            (NoStop, hid),
        ];
        assert_eq!(of, want);
    }

    /// Each step removes the side files Go removes at it, and no others: a withdrawal every file
    /// of its ticket; an admission all but the cancel request; a release the hold's marks but
    /// not its trim request. Another job's files stay. Mutation: skip the `start/` row in the
    /// walk.
    #[test]
    fn each_step_removes_what_go_removes() {
        let (t, other, h) = (id(1), id(2), hold_name(0));
        let (tn, on, hn) = (t.format(), other.format(), hold_id(&h).unwrap().format());
        let of_ticket =
            |n: &str| ["cancel", "start", "order", "quiet", "nostop"].map(|d| format!("{d}/{n}"));
        let hold_marks = [format!("quiet/{hn}"), format!("nostop/{hn}")];
        let trim = format!("trim.json/{hn}");
        let cases: [(Job, Vec<String>); 3] = [
            (Job::Withdrawn(&t), vec![]),
            (Job::Admitted(&t), vec![format!("cancel/{tn}")]),
            (Job::Released(&h), of_ticket(&tn).to_vec()),
        ];
        for (job, of_t) in cases {
            let s = Scratch::new();
            let store = open(&s);
            let sec = entered(store.enter(Duration::ZERO));
            for i in [&t, &other] {
                for e in [Entry::Cancel, Entry::Start] {
                    assert!(ok(store.publish_request(e, i, b"{}")));
                }
                ok(sec.write_order(i, 5));
            }
            for i in [&t, &other, &hold_id(&h).unwrap()] {
                for e in [Entry::Quiet, Entry::NoStop] {
                    assert!(!ok(sec.mark(e, i)));
                }
            }
            ok(sec.write_trim(&h, None));
            ok(sec.remove_side_files(job));
            let mut want = of_t;
            want.extend(of_ticket(&on));
            if !matches!(job, Job::Released(_)) {
                want.extend(hold_marks.clone());
            }
            want.push(trim.clone());
            want.sort();
            let mut got = left(&s, &store, &[&h]);
            got.sort();
            assert_eq!(got, want, "{job:?}");
        }
    }

    /// An override is written, replaced and read back by its ticket's id; a malformed body, a
    /// stray and a name outside the grammar are ignored and counted, a temporary is not.
    /// Mutation: count a temporary as ignored.
    #[test]
    fn orders_are_written_replaced_and_read() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        ok(sec.write_order(&id(1), 5));
        ok(sec.write_order(&id(1), 7));
        ok(sec.write_order(&id(2), 3));
        let d = s.state().join("order");
        std::fs::write(d.join(id(3).format()), br#"{"order_ns":-1}"#).unwrap();
        let stray = d.join(id(4).format());
        std::fs::write(&stray, br#"{"order_ns":1}"#).unwrap();
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::fs::write(d.join("junk"), b"{}").unwrap();
        std::fs::write(d.join(".tmp-0000004711-000001"), b"{}").unwrap();
        let (orders, ignored) = ok(store.orders());
        assert_eq!(orders, [(id(1), 7), (id(2), 3)]);
        assert_eq!(ignored, 3);
        assert_eq!(names(&d).len(), 6, "an override was not replaced");
    }
}
