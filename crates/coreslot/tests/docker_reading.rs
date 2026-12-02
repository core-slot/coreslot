//! The Docker reading against a canned engine.

#[path = "support/fake_engine.rs"]
mod fake_engine;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use coreslot_core::docker::{Container, NoReading, Reading, read};
use coreslot_core::spec::Untrusted;
use fake_engine::{Answer, Desktop, Engine, Fake, MIB, desktop, id};

const SOON: Duration = Duration::from_secs(2);

/// The code of a failed reading, or `None` for a reading with figures.
fn code(r: &Reading) -> Option<NoReading> {
    match r {
        Reading::NoReading(c) => Some(*c),
        Reading::Ok { .. } => None,
        _ => panic!("neither figures nor a failed reading"),
    }
}

/// Each container of a reading as one line: the id's first 12 characters, the name, the image,
/// the project, the pool, the usage and the limit.
fn rows(r: Reading) -> Vec<String> {
    let Reading::Ok { containers, .. } = r else {
        panic!("no figures")
    };
    let s = |b: &Untrusted| String::from_utf8_lossy(b.as_bytes()).into_owned();
    let row = |c: &Container| {
        let (id, name, image, pool) = (&c.id[..12], s(&c.name), s(&c.image), s(&c.pool));
        let (project, usage, limit) = (c.project.as_ref().map(s), c.usage.0, c.limit.0);
        format!("{id} {name} {image} {project:?} {pool:?} {usage} {limit}")
    };
    containers.iter().map(row).collect()
}

fn reading(d: Desktop) -> Reading {
    read(&d.serve().sock, SOON)
}

/// Both containers with the name's slash cut, the compose project, usage less inactive file and
/// the limit, and the VM size in MiB. Mutations: a name kept with its slash, usage taken whole,
/// or MemTotal read in bytes each redden it.
#[test]
fn reading_complete() {
    let mut db = Fake::new(&id('a'));
    (db.name, db.image) = ("db".into(), "postgres:16".into());
    let project = ("com.docker.compose.project", "shop".into());
    db.labels.push(project);
    (db.usage, db.inactive, db.limit) = (400 * MIB, 100 * MIB, 2048 * MIB);
    let mut cache = Fake::new(&id('c'));
    (cache.name, cache.image) = ("cache".into(), "alpine".into());
    (cache.usage, cache.limit) = (5 * MIB, 1024 * MIB);
    let mut d = desktop(vec![db, cache]);
    d.mem = 27_268_218_880;
    let r = reading(d);
    assert!(matches!(r, Reading::Ok { vm_mem, .. } if vm_mem.0 == 26005));
    let db = r#"aaaaaaaaaaaa db postgres:16 Some("shop") "" 300 2048"#;
    assert_eq!(rows(r), [db, r#"cccccccccccc cache alpine None "" 5 1024"#]);
}

/// The pool is the `local-ci-pool` label, empty without it, cut to 128 bytes. Mutations: reading
/// the pool from another key leaves the first empty; no cut keeps the third's 200 bytes.
#[test]
fn pool_from_the_label() {
    let mut cs = vec![
        Fake::new(&id('a')),
        Fake::new(&id('b')),
        Fake::new(&id('c')),
    ];
    cs[0].labels.push(("local-ci-pool", "runner-3".into()));
    cs[2].labels.push(("local-ci-pool", "p".repeat(200)));
    let rows = rows(reading(desktop(cs)));
    let pools: Vec<_> = rows.iter().map(|r| r.split(' ').nth(4).unwrap()).collect();
    let cut = format!("{:?}", "p".repeat(128));
    assert_eq!(pools, [r#""runner-3""#, r#""""#, &cut]);
}

/// An engine's strings are kept as its bytes, escapes decoded and not checked as UTF-8, each cut
/// to 128 bytes on a character boundary. Mutations: a cut at byte 128 splits the image's `é`;
/// reading the strings as UTF-8 makes the reading `parse`.
#[test]
fn engine_strings_are_bytes_cut_on_a_character() {
    let image = "a".repeat(127) + "é" + &"b".repeat(170);
    let name = |esc: &[u8]| [b"x", esc, b"[31mred\xe2\x80\xae\xff", &[b'n'; 300]].concat();
    let head = format!(r#"[{{"Id":"{}","Image":"{image}","Names":["/"#, id('a'));
    let labels = br#""],"Labels":{"com.docker.compose.project":"p\u001b[0m"}}]"#;
    let list = [head.as_bytes(), &name(b"\\u001b"), labels].concat();
    let d = desktop(vec![Fake::new(&id('a'))]);
    let f = Engine::serve(move |path| match path {
        "/containers/json" => Answer::Reply(200, list.clone()),
        _ => d.answer(path),
    });
    let Reading::Ok { containers, .. } = read(&f.sock, SOON) else {
        panic!("no figures")
    };
    assert_eq!(containers[0].image.as_bytes(), "a".repeat(127).as_bytes());
    assert_eq!(containers[0].name.as_bytes(), &name(b"\x1b")[..128]);
    assert_eq!(
        containers[0].project.as_ref().unwrap().as_bytes(),
        b"p\x1b[0m"
    );
}

/// A response is read up to the cap, head included, and a longer one is refused rather than
/// held. Mutations: reading the body without the cap reads the second row's info and answers
/// with figures; a cap of 1 KiB reddens the first.
#[test]
fn response_cap() {
    for (extra, want) in [(0, None), (1, Some(NoReading::Http))] {
        let info = br#"{"OperatingSystem":"Docker Desktop","MemTotal":0}"#;
        let mut info = [&b"HTTP/1.0 200 OK\r\n\r\n"[..], info].concat();
        info.resize((1 << 20) + extra, b' ');
        let d = desktop(Vec::new());
        let f = Engine::serve(move |path| match path {
            "/info" => Answer::Raw(info.clone()),
            _ => d.answer(path),
        });
        assert_eq!(code(&read(&f.sock, SOON)), want, "{extra} over");
    }
}

/// Junk is a closed code, and a status other than 200 is its own. Mutations: ignoring the status
/// parses the 500's body; a stats body of the wrong type read as zeros lists the container.
#[test]
fn junk_bodies() {
    let reply = |status, body: &[u8]| Some(Answer::Reply(status, body.to_vec()));
    let rows = [
        (reply(200, b"not json"), None, NoReading::Parse),
        (reply(200, br#"{"Id":"x"}"#), None, NoReading::Parse),
        (reply(500, b"[]"), None, NoReading::Http),
        (
            Some(Answer::Raw(b"garbage".to_vec())),
            None,
            NoReading::Http,
        ),
        (None, reply(200, b"{"), NoReading::Parse),
        (
            None,
            reply(200, br#"{"memory_stats":{"usage":"lots"}}"#),
            NoReading::Parse,
        ),
    ];
    for (i, (list, stats, want)) in rows.into_iter().enumerate() {
        let (d, junk) = (
            desktop(vec![Fake::new(&id('b'))]),
            Mutex::new((list, stats)),
        );
        let f = Engine::serve(move |path| {
            let mut junk = junk.lock().unwrap();
            match path {
                "/info" => None,
                "/containers/json" => junk.0.take(),
                _ => junk.1.take(),
            }
            .unwrap_or_else(|| d.answer(path))
        });
        assert_eq!(code(&read(&f.sock, SOON)), Some(want), "row {i}");
    }
}

/// No socket is its own code; a socket nobody listens on is `connect`, with no path. Mutation:
/// treating a missing socket like every other error says `connect`.
#[test]
fn no_socket_and_refused() {
    let f = Engine::serve(|_| Answer::Stall);
    let absent = f.sock.with_file_name("absent.sock");
    assert_eq!(code(&read(&absent, SOON)), Some(NoReading::NoSocket));
    let refused = f.sock.with_file_name("refused.sock");
    drop(std::os::unix::net::UnixListener::bind(&refused).unwrap());
    assert_eq!(code(&read(&refused, SOON)), Some(NoReading::Connect));
}

/// A hung engine is no reading, within the one deadline; so is an engine whose answers, 400 ms
/// apart, put the third call past it. Mutations: a read without a deadline waits for the
/// engine's 30 s; a deadline taken afresh for each call gives figures after 1.2 s.
#[test]
fn one_deadline() {
    let mut slow = desktop(vec![Fake::new(&id('a'))]);
    slow.slow = Duration::from_millis(400);
    for f in [Engine::serve(|_| Answer::Stall), slow.serve()] {
        let start = Instant::now();
        let r = read(&f.sock, Duration::from_secs(1));
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "took {:?}",
            start.elapsed()
        );
        assert_eq!(code(&r), Some(NoReading::Deadline));
    }
}

/// An id that is not 64 hexadecimal characters goes into no request: its container makes the
/// reading `parse`. Mutation: building the path from any id sends a third request.
#[test]
fn odd_id_is_parse() {
    let a = id('a');
    let odd = [
        a[..3].to_owned(),
        a[..63].to_owned(),
        a.clone() + "0",
        id('g'),
        a[..63].to_owned() + " ",
        a[..62].to_owned() + "\r\n",
        "../".to_owned() + &a[3..],
    ];
    for bad in odd {
        let f = desktop(vec![Fake::new(&bad)]).serve();
        let r = read(&f.sock, SOON);
        assert_eq!(code(&r), Some(NoReading::Parse), "{bad:?}");
        assert_eq!(f.requests().len(), 2, "{bad:?}: {:?}", f.requests());
    }
}

/// One stats call that fails (a 500) voids the reading, while a container that went between the
/// list and its stats, removed (404) or stopped (a limit of 0), costs only itself. Mutations:
/// skipping the 500 like a stopped one gives figures; a zero limit read as figures lists the
/// stopped one; a 404 taken as any other status voids the reading.
#[test]
fn failed_and_gone_containers() {
    let mut cs = vec![Fake::new(&id('a')), Fake::new(&id('b'))];
    cs[1].status = 500;
    assert_eq!(code(&reading(desktop(cs))), Some(NoReading::Http));
    let mut cs = vec![
        Fake::new(&id('1')),
        Fake::new(&id('2')),
        Fake::new(&id('3')),
    ];
    (cs[0].limit, cs[1].status) = (0, 404);
    let three = format!(r#"{} {} x None "" 10 100"#, &id('3')[..12], id('3'));
    assert_eq!(rows(reading(desktop(cs))), [three]);
}

/// The list has its own cap, 4 MiB: one of 2 MiB is read, one over 4 MiB is no reading and goes
/// no further. Mutations: a cap of 1 MiB reddens the first row; no cap reads the padded list and
/// asks its one entry's stats, a third request.
#[test]
fn list_cap() {
    for (pad, want, requests) in [(2 << 20, None, 3), (4 << 20, Some(NoReading::Http), 2)] {
        let mut d = desktop(vec![Fake::new(&id('a'))]);
        d.pad = pad;
        let f = d.serve();
        assert_eq!(code(&read(&f.sock, SOON)), want, "pad {pad}");
        assert_eq!(f.requests().len(), requests, "pad {pad}");
    }
}

/// The client asks in HTTP/1.0 and never changes anything; another engine is a reading with no
/// figures and no further call. Mutations: a POST, or HTTP/1.1, reddens the first part; reading
/// another engine's containers anyway asks the list.
#[test]
fn only_get_and_other_engine() {
    let f = desktop(vec![Fake::new(&id('a'))]).serve();
    assert_eq!(code(&read(&f.sock, SOON)), None);
    let a = id('a');
    let stats = format!("GET /containers/{a}/stats?stream=false&one-shot=true HTTP/1.0");
    let want = ["GET /info HTTP/1.0", "GET /containers/json HTTP/1.0"];
    assert_eq!(f.requests(), [&want[..], &[&stats]].concat());
    let mut d = desktop(vec![Fake::new(&id('a'))]);
    d.os = "Ubuntu 24.04";
    let f = d.serve();
    assert!(matches!(read(&f.sock, SOON), Reading::OtherEngine));
    assert_eq!(f.requests().len(), 1);
}
