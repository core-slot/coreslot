//! `status --docker`: Docker Desktop's VM and its running containers, as text and as the `docker`
//! object of `status --json`.
// `status` is its one caller and is built after it.
#![allow(dead_code)]

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Duration;

use coreslot_core::docker::{self, Container, NoReading, Off, Reading};
use coreslot_core::memsample::{self, DockerVm, DockerVmState, Sampler};
use coreslot_core::spec::{Mib, Untrusted, format_mib};
use coreslot_core::wire::escape::escape_human;
use serde::{Serialize, Serializer};

/// The whole reading: one deadline for every call.
const READ_BUDGET: Duration = Duration::from_secs(2);

/// What `status --docker` read. Only `Ok` carries figures: the VM process when it is identified,
/// the VM's memory as the engine reports it, and the running containers in the engine's order.
pub enum DockerView {
    Off(Off),
    NotRunning,
    OtherEngine,
    /// A failed call; for `NoSocket`, the places looked at.
    NoReading(NoReading, Vec<PathBuf>),
    Ok {
        vm: Option<DockerVm>,
        mem: Mib,
        containers: Vec<Container>,
    },
}

/// Takes this call's one reading, in the order that opens no socket for nothing: why Docker is
/// off, then the VM process, then the engine.
pub fn docker_view(sampler: &mut Sampler) -> DockerView {
    if let Some(off) = docker::off() {
        return DockerView::Off(off);
    }
    let read = || match docker::socket() {
        Some(s) => docker::read(&s, READ_BUDGET),
        None => Reading::NoReading(NoReading::NoSocket),
    };
    view_of(
        memsample::docker_vm_state(sampler),
        read,
        docker::candidates,
    )
}

/// The view of the VM's state: none running reads nothing, and a VM identified or not reads the
/// engine. `looked_at` is asked only when no socket was found.
pub fn view_of(
    vm: DockerVmState,
    read: impl FnOnce() -> Reading,
    looked_at: impl FnOnce() -> Vec<PathBuf>,
) -> DockerView {
    let vm = match vm {
        DockerVmState::NotRunning => return DockerView::NotRunning,
        DockerVmState::Identified(vm) => Some(vm),
        DockerVmState::NotIdentified => None,
    };
    match read() {
        Reading::Ok {
            vm_mem: mem,
            containers,
        } => DockerView::Ok {
            vm,
            mem,
            containers,
        },
        Reading::NotRunning => DockerView::NotRunning,
        Reading::OtherEngine => DockerView::OtherEngine,
        Reading::NoReading(NoReading::NoSocket) => {
            DockerView::NoReading(NoReading::NoSocket, looked_at())
        }
        Reading::NoReading(code) => DockerView::NoReading(code, Vec::new()),
    }
}

/// The VM's memory less its containers' usage: an estimate of what is free inside it, below 0
/// when they use more.
fn free_est(mem: Mib, containers: &[Container]) -> i64 {
    let used = containers
        .iter()
        .fold(0, |s: u64, c| s.saturating_add(c.usage.0));
    let signed = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    signed(mem.0).saturating_sub(signed(used))
}

/// The block for a person, one line per container, every engine string escaped.
pub fn docker_text(v: &DockerView) -> String {
    let (mem, vm, containers) = match v {
        DockerView::Off(off) => return format!("docker: off ({})\n", off.code()),
        DockerView::NotRunning => return "docker: not running (no Docker Desktop VM on Docker VMM was found; OrbStack and Colima are not read)\n".to_owned(),
        DockerView::OtherEngine => return "docker: the engine is not Docker Desktop; no figures\n".to_owned(),
        DockerView::NoReading(NoReading::NoSocket, looked) => {
            let path = |p: &PathBuf| escape_human(&Untrusted::new(p.as_os_str().as_bytes().to_vec()));
            let mut at = looked.iter().map(path).collect::<Vec<_>>().join(", ");
            if at.is_empty() {
                at = "any usual place: no home directory was located".to_owned();
            }
            return format!("docker: no reading (no_socket: Docker's VM runs but no Docker socket was found at {at})\n");
        }
        DockerView::NoReading(code, _) => return format!("docker: no reading ({})\n", code.code()),
        DockerView::Ok { vm, mem, containers } => (*mem, vm, containers),
    };
    let free = free_est(mem, containers);
    let free = u64::try_from(free).map_or_else(|_| format!("{free} MiB"), |f| format_mib(Mib(f)));
    let foot = vm.map_or("VM not identified".into(), |vm| {
        format!("footprint {}", format_mib(vm.footprint))
    });
    let mut out = format!(
        "docker: V {}  {foot}  free_est {free} (an estimate: V less the containers' usage)\n",
        format_mib(mem)
    );
    out += if containers.is_empty() {
        "containers: none running\n"
    } else {
        "containers:\n"
    };
    for c in containers {
        let project = c
            .project
            .as_ref()
            .map_or_else(|| "(no project)".to_owned(), escape_human);
        let (name, image) = (escape_human(&c.name), escape_human(&c.image));
        let (usage, limit, id) = (
            format_mib(c.usage),
            format_mib(c.limit),
            c.id.get(..12).unwrap_or(&c.id),
        );
        out += &format!("  {id}  {name}  {image}  project {project}  usage {usage} of {limit}\n");
    }
    out
}

/// The `docker` object: every key always there, `vm`'s figures and `free_est_mib` null and
/// `containers` empty in every state but `ok`.
#[derive(Serialize)]
struct Doc<'a> {
    state: &'static str,
    reason: &'static str,
    vm: Vm,
    free_est_mib: Option<i64>,
    containers: Vec<Item<'a>>,
}

#[derive(Default, Serialize)]
struct Vm {
    mem_mib: Option<u64>,
    identified: bool,
    footprint_mib: Option<u64>,
}

#[derive(Serialize)]
struct Item<'a> {
    id: &'a str,
    name: Lossy<'a>,
    image: Lossy<'a>,
    project: Lossy<'a>,
    pool: Lossy<'a>,
    usage_mib: u64,
    limit_mib: u64,
}

/// An engine's string as a JSON string: bytes that are not UTF-8 become U+FFFD.
struct Lossy<'a>(&'a [u8]);

impl Serialize for Lossy<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&String::from_utf8_lossy(self.0))
    }
}

fn item(c: &Container) -> Item<'_> {
    let project = Lossy(c.project.as_ref().map_or(&[][..], Untrusted::as_bytes));
    let (name, image, pool) = (
        Lossy(c.name.as_bytes()),
        Lossy(c.image.as_bytes()),
        Lossy(c.pool.as_bytes()),
    );
    Item {
        id: &c.id,
        name,
        image,
        project,
        pool,
        usage_mib: c.usage.0,
        limit_mib: c.limit.0,
    }
}

impl Serialize for DockerView {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let (state, reason) = match self {
            DockerView::Off(off) => ("off", off.code()),
            DockerView::NotRunning => ("not_running", ""),
            DockerView::OtherEngine => ("other_engine", ""),
            DockerView::NoReading(code, _) => ("no_reading", code.code()),
            DockerView::Ok { .. } => ("ok", ""),
        };
        let (vm, free_est_mib, containers) = match self {
            DockerView::Ok {
                vm,
                mem,
                containers,
            } => {
                let (mem_mib, footprint_mib) = (Some(mem.0), vm.map(|vm| vm.footprint.0));
                let vm = Vm {
                    mem_mib,
                    identified: footprint_mib.is_some(),
                    footprint_mib,
                };
                (
                    vm,
                    Some(free_est(*mem, containers)),
                    containers.iter().map(item).collect(),
                )
            }
            _ => (Vm::default(), None, Vec::new()),
        };
        Doc {
            state,
            reason,
            vm,
            free_est_mib,
            containers,
        }
        .serialize(s)
    }
}

#[cfg(test)]
mod tests {
    use coreslot_core::spec::Pid;
    use coreslot_core::wire::escape::escape_json_line;
    use serde_json::{Value, json};

    use super::DockerView as V;
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OK_HEAD: &str = "docker: V 8 GiB  footprint 4 GiB  free_est";
    const ESTIMATE: &str = "(an estimate: V less the containers' usage)\n";

    fn db() -> Container {
        let u = |b: &[u8]| Untrusted::new(b.to_vec());
        let (name, image, project, pool) = (
            u(b"db"),
            u(b"postgres:16"),
            Some(u(b"shop")),
            u(b"runner-3"),
        );
        Container {
            id: ID.to_owned(),
            name,
            image,
            project,
            pool,
            usage: Mib(300),
            limit: Mib(2048),
        }
    }

    /// The view of a reading while the VM runs, identified with a footprint of 4 GiB.
    fn view(r: Reading, looked: Vec<PathBuf>) -> V {
        let vm = DockerVm {
            pid: Pid::new(7).unwrap(),
            start_ns: 7,
            footprint: Mib(4096),
        };
        view_of(DockerVmState::Identified(vm), || r, || looked)
    }

    fn ok(containers: Vec<Container>) -> V {
        view(
            Reading::Ok {
                vm_mem: Mib(8192),
                containers,
            },
            Vec::new(),
        )
    }

    fn failed(code: NoReading) -> V {
        view(Reading::NoReading(code), Vec::new())
    }

    /// The ok state: the VM's size and footprint, free_est as V less the usage, one line per
    /// container; every other state one line. Mutations: free_est without the usage subtracted;
    /// the footprint shown as V; printing a failed reading with no code; mapping no_socket to
    /// not_running.
    #[test]
    fn text_per_state() {
        let line = "  0123456789ab  db  postgres:16  project shop  usage 300 MiB of 2 GiB\n";
        let mut none = db();
        none.project = None;
        let none_line = line.replace("shop", "(no project)");
        let no_socket =
            "docker: no reading (no_socket: Docker's VM runs but no Docker socket was found at";
        let looked = vec!["/h/a".into(), "/v/b\x1b".into()];
        let rows = [
            (ok(vec![db()]), format!("{OK_HEAD} 7.7 GiB {ESTIMATE}containers:\n{line}")),
            (ok(vec![none]), format!("{OK_HEAD} 7.7 GiB {ESTIMATE}containers:\n{none_line}")),
            (ok(Vec::new()), format!("{OK_HEAD} 8 GiB {ESTIMATE}containers: none running\n")),
            (V::Off(Off::Platform), "docker: off (platform)\n".into()),
            (V::Off(Off::StateDir), "docker: off (state-dir)\n".into()),
            (V::NotRunning, "docker: not running (no Docker Desktop VM on Docker VMM was found; OrbStack and Colima are not read)\n".into()),
            (view(Reading::OtherEngine, Vec::new()), "docker: the engine is not Docker Desktop; no figures\n".into()),
            (view(Reading::NoReading(NoReading::NoSocket), looked), format!("{no_socket} /h/a, /v/b\\x1b)\n")),
            (failed(NoReading::NoSocket), format!("{no_socket} any usual place: no home directory was located)\n")),
            (failed(NoReading::Http), "docker: no reading (http)\n".into()),
            (failed(NoReading::Deadline), "docker: no reading (deadline)\n".into()),
        ];
        for (v, want) in rows {
            assert_eq!(docker_text(&v), want);
        }
    }

    /// Engine strings are shown as labels are: escaped in the text, on the exact container line so
    /// that a prefix does not pass, and in JSON encoded, with no raw control left once the line
    /// goes through the line escaper, decoding to the bytes read (U+FFFD for a byte that is not
    /// UTF-8). Mutations: printing the name, image or project without the escaper leaves a raw ESC
    /// in the text; writing the name's bytes raw leaves it in the line.
    #[test]
    fn engine_strings_escaped() {
        let mut c = db();
        c.name = Untrusted::new(b"x\x1b[31mred\xe2\x80\xae\xff".to_vec());
        c.image = Untrusted::new(b"i\x1b]0;t\x07".to_vec());
        c.project = Some(Untrusted::new(b"p\x1b[0m".to_vec()));
        let v = ok(vec![c]);
        let text = docker_text(&v);
        let line =
            r"  0123456789ab  x\x1b[31mred\u202e\xff  i\x1b]0;t\x07  project p\x1b[0m  usage";
        assert!(text.contains(line), "{text}");
        let mut line = serde_json::to_vec(&v).unwrap();
        escape_json_line(&mut line);
        let line = String::from_utf8(line).unwrap();
        for raw in [&text, &line] {
            assert!(!raw.contains(['\x1b', '\u{202e}', '\x07']), "{raw:?}");
        }
        let back: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            back["containers"][0]["name"],
            "x\x1b[31mred\u{202e}\u{fffd}"
        );
    }

    /// Every key in every state: outside ok the figures are null and containers `[]`; in ok the
    /// keys in Go's order with each container's pool, empty without one, and its project, empty
    /// without one. Mutations: leaving out a null key; writing a failed state's VM as identified;
    /// free_est without the usage subtracted; the footprint written as V; the pool left out.
    #[test]
    fn json_per_state() {
        let rows = [
            (V::Off(Off::StateDir), "off", "state-dir"),
            (V::NotRunning, "not_running", ""),
            (view(Reading::OtherEngine, Vec::new()), "other_engine", ""),
            (failed(NoReading::NoSocket), "no_reading", "no_socket"),
            (failed(NoReading::Parse), "no_reading", "parse"),
        ];
        for (v, state, reason) in rows {
            let vm = json!({"mem_mib": null, "identified": false, "footprint_mib": null});
            let want = json!({"state": state, "reason": reason, "vm": vm, "free_est_mib": null, "containers": []});
            assert_eq!(serde_json::to_value(&v).unwrap(), want);
        }
        let mut bare = db();
        (bare.project, bare.pool) = (None, Untrusted::new(Vec::new()));
        let line = serde_json::to_string(&ok(vec![db(), bare])).unwrap();
        let item = |project: &str, pool: &str| {
            format!(
                r#"{{"id":"{ID}","name":"db","image":"postgres:16","project":"{project}","pool":"{pool}","usage_mib":300,"limit_mib":2048}}"#
            )
        };
        let (one, two) = (item("shop", "runner-3"), item("", ""));
        let vm = r#""vm":{"mem_mib":8192,"identified":true,"footprint_mib":4096}"#;
        let want = format!(
            r#"{{"state":"ok","reason":"",{vm},"free_est_mib":7592,"containers":[{one},{two}]}}"#
        );
        assert_eq!(line, want);
        let over = ok(vec![Container {
            usage: Mib(9000),
            ..db()
        }]);
        assert_eq!(
            serde_json::to_value(&over).unwrap()["free_est_mib"],
            json!(-808)
        );
    }

    /// A VM that runs but cannot be identified still reads the engine and lists the containers, with
    /// no footprint; no VM reads nothing. Mutations: taking "not identified" for "no VM" answers
    /// not_running; writing it as identified gives a footprint; reading with no VM calls `read`.
    #[test]
    fn vm_not_identified_still_lists() {
        let read = || Reading::Ok {
            vm_mem: Mib(8192),
            containers: vec![db()],
        };
        let v = view_of(DockerVmState::NotIdentified, read, Vec::new);
        let text = docker_text(&v);
        let head = "docker: V 8 GiB  VM not identified  free_est 7.7 GiB (an estimate";
        assert!(
            text.starts_with(head) && text.contains("  db  postgres:16  "),
            "{text}"
        );
        let d = serde_json::to_value(&v).unwrap();
        let vm = json!({"mem_mib": 8192, "identified": false, "footprint_mib": null});
        assert_eq!(
            (
                &d["state"],
                &d["vm"],
                d["containers"].as_array().unwrap().len()
            ),
            (&json!("ok"), &vm, 1)
        );
        let unread = || -> Reading { panic!("read with no VM") };
        assert!(matches!(
            view_of(DockerVmState::NotRunning, unread, Vec::new),
            V::NotRunning
        ));
    }
}
