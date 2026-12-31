//! What anyone may send to the socket of the daemon.
//!
//! `CASES=100000 cargo test --release -p daemon --features server --test protocol` tries more.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

use std::alloc::System;
use std::cell::Cell;
use std::env;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use cap::Cap;
use daemon::{Server, Settings};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use store::{LocalStore, Manage as _};

/// The memory of this process. An allocation beyond the limit ends it.
#[global_allocator]
static MEMORY: Cap<System> = Cap::new(System, 256 << 20);

/// The numbers with which a client begins: a mark and the version 1.38 of the protocol, no
/// features, and two that are obsolete.
const HELLO: [u64; 5] = [0x6e69_7863, (1 << 8) + 38, 0, 0, 0];

/// The numbers of the operations, and some others.
fn operation() -> impl Strategy<Value = u64> {
    prop_oneof![20 => 1..48_u64, 1 => 1000..1003_u64, 1 => any::<u64>()]
}

/// A number, most often a small one, as many are the sizes of what follows.
fn number() -> impl Strategy<Value = u64> {
    prop_oneof![
        6 => 0..4_u64,
        2 => 0..300_u64,
        1 => select(vec![1 << 20, 8 << 20, (8 << 20) + 1, 1 << 32, 1 << 62, u64::MAX]),
        1 => any::<u64>(),
    ]
}

/// A text as the protocol has it, often one that means something.
fn text() -> impl Strategy<Value = Vec<u8>> {
    const PATH: &str = "/nix/store/00000000000000000000000000000000-a";
    let known = select(vec![
        String::new(),
        PATH.to_owned(),
        format!("{PATH}.drv"),
        format!("{PATH}.drv!out"),
        format!("{PATH}.drv!*"),
        "a".to_owned(),
        "fixed:r:sha256".to_owned(),
        "text:sha256".to_owned(),
        "0".repeat(64),
        "nix-archive-1".to_owned(),
        "(".to_owned(),
        "../../etc".to_owned(),
        "substituters".to_owned(),
        "cache-1:AAAA".to_owned(),
    ]);
    let text = prop_oneof![5 => known.prop_map(String::into_bytes), 1 => vec(any::<u8>(), 0..40)];
    text.prop_map(|text| {
        let mut bytes = (text.len() as u64).to_le_bytes().to_vec();
        bytes.extend(&text);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes
    })
}

fn request() -> impl Strategy<Value = Vec<u8>> {
    let part = prop_oneof![
        4 => number().prop_map(|number| number.to_le_bytes().to_vec()),
        4 => text(),
        1 => vec(any::<u8>(), 0..20),
    ];
    (operation(), vec(part, 0..14))
        .prop_map(|(operation, parts)| [operation.to_le_bytes().to_vec(), parts.concat()].concat())
}

/// The parts of a request that the daemon can fulfil.
#[derive(Clone, Copy)]
enum Part<'a> {
    Number(u64),
    Text(&'a [u8]),
}

use Part::{Number as N, Text as T};

fn bytes(parts: &[Part<'_>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for part in parts {
        match part {
            N(number) => bytes.extend(number.to_le_bytes()),
            T(text) => {
                bytes.extend((text.len() as u64).to_le_bytes());
                bytes.extend(*text);
                bytes.resize(bytes.len().next_multiple_of(8), 0);
            }
        }
    }
    bytes
}

/// Contents as they are sent after a request: in frames, of which the last is empty.
fn framed(contents: &[u8]) -> Vec<u8> {
    let mut frames = Vec::new();
    for frame in contents.chunks(100).chain([&[][..]]) {
        frames.extend((frame.len() as u64).to_le_bytes());
        frames.extend(frame);
    }
    frames
}

/// A session with the requests that carry something.
fn session() -> Vec<Vec<u8>> {
    let archive = bytes(&[
        T(b"nix-archive-1"),
        T(b"("),
        T(b"type"),
        T(b"directory"),
        T(b"entry"),
        T(b"("),
        T(b"name"),
        T(b"a"),
        T(b"node"),
        T(b"("),
        T(b"type"),
        T(b"regular"),
        T(b"contents"),
        T(b"text"),
        T(b")"),
        T(b")"),
        T(b")"),
    ]);
    let size = archive.len() as u64;
    // The hash is not that of the archive.
    let info =
        |path| bytes(&[T(path), T(b""), T(&[b'0'; 64]), N(0), N(0), N(size), N(0), N(0), T(b"")]);
    let derivation = b"Derive([(\"out\",\"\",\"r:sha256\",\"0000000000000000000000000000000000000000000000000000000000000000\")],[],[],\"x\",\"/bin/sh\",[],[])";
    vec![
        bytes(&[
            N(19),
            N(0),
            N(0),
            N(0),
            N(3),
            N(2),
            N(0),
            N(1),
            N(0),
            N(0),
            N(0),
            N(2),
            N(1),
            N(2),
            T(b"min-free"),
            T(b"5"),
            T(b"log-lines"),
            T(b"3"),
        ]),
        [bytes(&[N(7), T(b"text"), T(b"text:sha256"), N(0), N(0)]), framed(b"contents")].concat(),
        [bytes(&[N(7), T(b"a.drv"), T(b"text:sha256"), N(0), N(0)]), framed(derivation)].concat(),
        [bytes(&[N(7), T(b"tree"), T(b"fixed:r:sha512"), N(0), N(0)]), framed(&archive)].concat(),
        [
            bytes(&[N(39)]),
            info(b"/nix/store/00000000000000000000000000000000-a"),
            bytes(&[N(0), N(1)]),
            framed(&archive),
        ]
        .concat(),
        [
            bytes(&[N(44), N(0), N(1)]),
            framed(
                &[
                    bytes(&[N(1)]),
                    info(b"/nix/store/00000000000000000000000000000000-b"),
                    archive.clone(),
                ]
                .concat(),
            ),
        ]
        .concat(),
        bytes(&[N(23)]),
        bytes(&[N(40), N(1), T(b"/nix/store/00000000000000000000000000000000-a.drv!*")]),
        bytes(&[N(46), N(1), T(b"/nix/store/00000000000000000000000000000000-a.drv!out"), N(0)]),
        bytes(&[N(12), T(b"/nonexistent/link")]),
        bytes(&[N(31), N(1), T(b"/nix/store/00000000000000000000000000000000-a"), N(1)]),
        bytes(&[
            N(20),
            N(3),
            N(1),
            T(b"/nix/store/00000000000000000000000000000000-a"),
            N(0),
            N(9),
            N(0),
            N(0),
            N(0),
        ]),
        bytes(&[N(14)]),
    ]
}

/// A change of eight bytes of a request, or of all from there on.
#[derive(Clone, Debug)]
enum Change {
    Replace(usize, u64),
    Remove(usize),
    End(usize),
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        6 => (any::<usize>(), number()).prop_map(|(place, number)| Change::Replace(place, number)),
        2 => any::<usize>().prop_map(Change::Remove),
        1 => any::<usize>().prop_map(Change::End),
    ]
}

fn apply(change: &Change, input: &mut Vec<u8>) {
    let place = |place: usize| place % (input.len() / 8) * 8;
    match *change {
        Change::Replace(at, number) => {
            let at = place(at);
            input[at..at + 8].copy_from_slice(&number.to_le_bytes());
        }
        Change::Remove(at) => {
            let at = place(at);
            input.drain(at..at + 8);
        }
        Change::End(at) => input.truncate(place(at)),
    }
}

/// Sends `input` to a daemon, which has to end once it has read this. Returns the numbers of the
/// operations that have succeeded and of those that have failed.
fn serve(root: &Path, input: &[u8]) -> (usize, usize) {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let daemon = start(root, theirs);
    let mut reader = ours.try_clone().unwrap();
    let answers = thread::spawn(move || {
        let mut answers = Vec::new();
        // The daemon may leave some of the input unread.
        let _ = reader.read_to_end(&mut answers);
        answers
    });
    // The daemon may have ended.
    let _ = ours.write_all(input);
    let _ = ours.shutdown(Shutdown::Write);
    daemon.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
    count(&answers.join().unwrap())
}

/// Serves the store below `root` in a thread, and returns what tells its end. It is an error if it
/// panics, unless a number has overflowed.
fn start(root: &Path, socket: UnixStream) -> mpsc::Receiver<Result<(), String>> {
    let server = Server {
        root: root.to_owned(),
        settings: Settings { substituters: Vec::new(), max_jobs: 0, ..Settings::default() },
        sandbox: "/nonexistent".into(),
    };
    let (sender, is_over) = mpsc::channel();
    thread::spawn(move || {
        let end = panic::catch_unwind(AssertUnwindSafe(|| {
            // Whether it fails does not matter.
            let _ = server.serve(socket.try_clone().unwrap().into(), socket.into());
        }));
        sender
            .send(end.or_else(|panic| {
                let text = panic.downcast_ref::<&str>().map(ToString::to_string);
                let text = text.or_else(|| panic.downcast_ref().cloned()).unwrap_or_default();
                if text.ends_with("with overflow") { Ok(()) } else { Err(text) }
            }))
            .unwrap();
    });
    is_over
}

/// The numbers of the operations that have succeeded and of those that have failed.
fn count(answers: &[u8]) -> (usize, usize) {
    let count = |mark: &[u8]| answers.windows(8).filter(|window| *window == mark).count();
    (count(b"stla\0\0\0\0"), count(b"ptxc\0\0\0\0"))
}

fn hello() -> Vec<u8> {
    HELLO.iter().flat_map(|number| number.to_le_bytes()).collect()
}

fn configuration() -> ProptestConfig {
    let cases = env::var("CASES").map_or(1500, |cases| cases.parse().unwrap());
    ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() }
}

#[test]
fn anything_ends_without_harm() {
    let directory = tempfile::tempdir().unwrap();
    let counts = Cell::new((0, 0));
    let add = |(succeeded, failed)| {
        counts.set((counts.get().0 + succeeded, counts.get().1 + failed));
    };
    proptest!(configuration(), |(requests in vec(request(), 0..5))| {
        add(serve(directory.path(), &[hello(), requests.concat()].concat()));
    });
    proptest!(configuration(), |(input in vec(any::<u8>(), 0..200))| {
        serve(directory.path(), &input);
    });
    println!("{counts:?} operations succeeded and failed");
    println!("{} MiB of memory at most", MEMORY.max_allocated() >> 20);
}

/// Requests that make sense, but for a few changes.
#[test]
fn changed_requests_end_without_harm() {
    let directory = tempfile::tempdir().unwrap();
    let session = session();
    let all = serve(directory.path(), &[hello(), session.concat()].concat());
    println!("{all:?} operations succeed and fail without a change");
    // Those that need the derivation or the right hash fail. The path that is deleted may be in use
    // by another test.
    assert!(all.0 >= 8 && all.0 + all.1 == session.len() + 1, "{all:?}");
    let requests = vec((0..session.len(), vec(change(), 0..3)), 1..6);
    let counts = Cell::new((0, 0));
    proptest!(configuration(), |(requests in requests)| {
        let mut input = hello();
        for (index, changes) in requests {
            let mut request = session[index].clone();
            for change in changes {
                if request.len() >= 16 {
                    apply(&change, &mut request);
                }
            }
            input.extend(request);
        }
        let (succeeded, failed) = serve(directory.path(), &input);
        counts.set((counts.get().0 + succeeded, counts.get().1 + failed));
    });
    println!("{counts:?} operations succeeded and failed");
    println!("{} MiB of memory at most", MEMORY.max_allocated() >> 20);
}

/// An operation whose data turns out to be broken has ended when the client is told.
#[test]
fn a_failed_operation_has_ended() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let path = "/nix/store/00000000000000000000000000000000-b";
    // The daemon waits for it before it adds the first object.
    let lock = store.lock(&path.parse().unwrap()).unwrap();
    let archive = store::nar::of_file(b"");
    let info = [
        bytes(&[T(path.as_bytes()), T(b""), T(&[b'0'; 64]), N(0), N(0)]),
        bytes(&[N(archive.len() as u64), N(0), N(0), T(b"")]),
    ];
    let objects = [bytes(&[N(2)]), info.concat(), archive, bytes(&[T(b"no path"); 20])];
    let request = [bytes(&[N(44), N(0), N(1)]), framed(&objects.concat())].concat();

    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let daemon = start(directory.path(), theirs);
    ours.write_all(&[hello(), request, bytes(&[N(23)])].concat()).unwrap();
    ours.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let mut answers = Vec::new();
    ours.read_to_end(&mut answers).unwrap_err();
    assert_eq!(count(&answers), (1, 0), "only the handshake is answered");
    drop(lock);
    ours.shutdown(Shutdown::Write).unwrap();
    ours.set_read_timeout(None).unwrap();
    ours.read_to_end(&mut answers).unwrap();
    assert_eq!(count(&answers), (2, 1));
    daemon.recv().unwrap().unwrap();
}

/// The reader of archives of Harmonia adds to the size of a name.
#[test]
fn an_overflow_ends_the_connection() {
    let directory = tempfile::tempdir().unwrap();
    let opening = [T(b"nix-archive-1"), T(b"("), T(b"type"), T(b"directory"), T(b"entry"), T(b"(")];
    let archive =
        [bytes(&opening), bytes(&[T(b"name"), N(u64::MAX), T(b"node"), T(b"(")])].concat();
    let path = b"/nix/store/00000000000000000000000000000000-b";
    let object = bytes(&[T(path), T(b""), T(&[b'0'; 64]), N(0), N(0), N(200), N(0), N(0), T(b"")]);
    let several = [bytes(&[N(1)]), object.clone(), archive.clone()].concat();
    for request in [
        [bytes(&[N(7), T(b"a"), T(b"fixed:r:sha256"), N(0), N(0)]), framed(&archive)].concat(),
        [bytes(&[N(39)]), object, bytes(&[N(0), N(1)]), framed(&archive)].concat(),
        [bytes(&[N(44), N(0), N(1)]), framed(&several)].concat(),
    ] {
        let all = [hello(), request, bytes(&[N(23)])].concat();
        println!("{:?}", serve(directory.path(), &all));
        let store = LocalStore::open(directory.path()).unwrap();
        assert!(store.paths().unwrap().is_empty());
        let files = fs::read_dir(directory.path().join("nix/store")).unwrap().count();
        assert_eq!(files, 1, "only `.links` is there");
    }
}

/// The sizes of texts, lists and archives are not believed.
#[test]
fn sizes_are_not_allocated() {
    let directory = tempfile::tempdir().unwrap();
    for operation in (1..48).chain(1000..1003) {
        for size in [1_u64 << 30, 1 << 40, u64::MAX] {
            for zeros in 0..12 {
                let numbers = HELLO.into_iter().chain([operation]);
                let numbers = numbers.chain(vec![0; zeros]).chain([size]);
                let input: Vec<u8> = numbers.flat_map(u64::to_le_bytes).collect();
                serve(directory.path(), &input);
            }
        }
    }
    println!("{} MiB of memory at most", MEMORY.max_allocated() >> 20);
}
