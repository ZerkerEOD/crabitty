//! The data folder's lock and chains (FORMAT.md section 1): a second
//! instance writes a chain of its own and names the holder; the lock goes
//! with the process that held it; an old (version 1) log is linked by a
//! hash and never rewritten, also when two writers forked it; row ids are
//! positions, so they stay unique across a fork, and Details reads the
//! record at its position.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use common::*;
use crabitty_plugin_audit_log::chain::{self, Hash, Signer};
use crabitty_plugin_audit_log::clock::{self, LocalTime};
use crabitty_plugin_audit_log::folder::{self, Instance, Taken};
use crabitty_plugin_audit_log::log::{AuditLog, SegmentName};
use crabitty_plugin_audit_log::pager::{self, Chain, Cursor, FOREIGN, PAGE_ROWS, RowId, View};
use crabitty_plugin_audit_log::record::{self, Body, Record, body};
use crabitty_plugin_audit_log::service::{Filter, Service};
use crabitty_plugin_audit_log::store::DirStore;
use crabitty_plugin_audit_log::verify::{self, BreakKind, LinkState, Options};
use crabitty_plugin_audit_log::wit::{self, Event, ListRow};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn one_command(line: &str) -> Vec<u8> {
    wit::encode_batch(&[Event::CommandFinished(wit::Command {
        pane: 1,
        tab: 1,
        window: 1,
        command_line: Some(line.into()),
        exit_code: Some(0),
        finished: now_ms(),
        duration_ms: Some(5),
        ..Default::default()
    })])
}

fn session_starts(dir: &Path) -> Vec<Record> {
    chain_records(dir)
        .into_iter()
        .filter(|r| r.kind == "session" && r.str("event") == Some("start"))
        .collect()
}

#[test]
fn second_instance_writes_secondary_chain() {
    let dir = temp_dir("second");
    let mut host = FakeHost::default();
    let mut a = Service::new(&dir);
    a.handle(&mut host, "guest.activate", &activation());
    assert_eq!(a.instance(), &Instance::Primary);
    assert_eq!(a.chain(), "log2");
    // A second process of the plugin over the same folder (here a second
    // instance in this process: the lock is per open file, so it conflicts
    // the same way).
    let mut b = Service::new(&dir);
    b.handle(&mut host, "guest.activate", &activation());
    let Instance::Secondary { holder } = b.instance().clone() else {
        panic!("the second instance is secondary");
    };
    // The lock file names the holder; on Windows a locked file cannot be
    // read, and the holder is not known.
    if cfg!(windows) {
        assert_eq!(holder, None);
    } else {
        let h = holder.as_deref().expect("the lock file names the holder");
        assert!(h.starts_with("pid "), "{h}");
    }
    let chain_b = b.chain().to_owned();
    let run = chain_b.strip_prefix("log2@").expect("its own chain");
    assert!(folder::is_chain_name(&chain_b), "{run}");
    a.handle(&mut host, "guest.on-events", &one_command("make first"));
    b.handle(&mut host, "guest.on-events", &one_command("make second"));
    // The primary stops first and keeps its anchor; the secondary keeps
    // none.
    a.handle(&mut host, "guest.deactivate", &[]);
    let anchor = host.secrets.get("anchor-v2").cloned();
    b.handle(&mut host, "guest.deactivate", &[]);
    assert_eq!(host.secrets.get("anchor-v2").cloned(), anchor);

    let starts = session_starts(&dir.join("log2"));
    assert_eq!(starts[0].str("instance"), Some("primary"));
    assert_eq!(starts[0].str("holder"), None);
    let starts = session_starts(&dir.join(&chain_b));
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].str("instance"), Some("secondary"));
    assert_eq!(starts[0].str("holder"), holder.as_deref());
    assert_eq!(starts[0].str("run"), Some(run));
    // Each chain has its own commands, and both verify.
    let cmds = |d: &Path| -> Vec<String> {
        chain_records(d)
            .iter()
            .filter(|r| r.kind == "command")
            .filter_map(|r| r.str("command").map(str::to_owned))
            .collect()
    };
    assert_eq!(cmds(&dir.join("log2")), vec!["make first".to_owned()]);
    assert_eq!(cmds(&dir.join(&chain_b)), vec!["make second".to_owned()]);
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    assert_eq!(rep.chains.len(), 2, "{rep}");
    assert_eq!(
        rep.primary()
            .last_signed
            .as_ref()
            .map(|(s, h)| format!("{s}:{h}")),
        anchor
    );
    // With the first gone, the next instance is the primary again.
    let mut c = Service::new(&dir);
    c.handle(&mut host, "guest.activate", &activation());
    assert_eq!(c.instance(), &Instance::Primary);
    c.handle(&mut host, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The child side of [`lock_released_after_crash`]: takes the lock of the
/// folder named in the environment, says so, and waits to be killed.
#[test]
fn lock_child() {
    let Some(dir) = std::env::var_os("AUDIT_LOCK_CHILD_DIR") else {
        return;
    };
    match folder::try_lock(Path::new(&dir), "pid of the child, held by the test") {
        Ok(Taken::Held(_lock)) => {
            println!("locked");
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        other => println!("not locked: {other:?}"),
    }
}

#[test]
fn lock_released_after_crash() {
    let dir = temp_dir("crash");
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lock_child",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("AUDIT_LOCK_CHILD_DIR", &dir)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let mut seen = Vec::new();
    for l in BufReader::new(out).lines() {
        let l = l.unwrap();
        if l.contains("locked") && !l.contains("not locked") {
            break;
        }
        seen.push(l);
        assert!(seen.len() < 100, "{seen:?}");
    }
    // Held by the child: busy, and its note is read back (not on Windows,
    // where a locked file cannot be read).
    match folder::try_lock(&dir, "parent").unwrap() {
        Taken::Busy(Some(h)) if !cfg!(windows) => assert!(h.contains("held by the test"), "{h}"),
        Taken::Busy(None) if cfg!(windows) => {}
        other => panic!("the child holds the lock: {other:?} ({seen:?})"),
    }
    // Killed without a chance to clean up: the kernel drops the lock.
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(matches!(
        folder::try_lock(&dir, "parent").unwrap(),
        Taken::Held(_)
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes one version 1 line; returns its hash.
fn put(out: &mut Vec<u8>, seq: u64, t: u64, prev: Hash, b: &Body, key: Option<&Signer>) -> Hash {
    let mut b = b.clone();
    if record::is_signed(b.kind) {
        let k = b.values.len() - 2;
        b.values[k] = key.map_or(record::Val::Null, |s| record::Val::S(s.public_hex()));
    }
    let mut line = Record::new(seq, t, prev, &b).to_line();
    if record::is_signed(b.kind)
        && let Some(s) = key
    {
        line = s.sign_line(&line);
    }
    out.extend_from_slice(line.as_bytes());
    out.push(b'\n');
    chain::hash(line.as_bytes())
}

/// A version 1 log with the shape two writers leave: segment 0 holds the
/// first writer's seq 0 to 942 (lines 1 to 943), then a second writer's
/// seq 943 to 2266 (lines 944 to 2267: session records, checkpoints
/// without a key, signing gaps, three commands), then the first writer's
/// seq 943 to 945 (lines 2268 to 2270), chained to its own record 942;
/// segment 1 goes on from seq 946.
struct V1Fork {
    files: Vec<(String, Vec<u8>)>,
    last: (u64, Hash),
}

fn v1_fork() -> V1Fork {
    let key = signer();
    let t0 = now_ms() - 3_600_000;
    let day = clock::day_of(t0);
    let cmd = |i: u64| {
        body::command(&body::Command {
            pane: 1,
            tab: 1,
            window: 1,
            command: Some(format!("step {i}")),
            exit: Some(0),
            finished: t0 + i,
            ..Default::default()
        })
    };
    let mut s0 = Vec::new();
    let mut h = put(
        &mut s0,
        0,
        t0,
        chain::GENESIS,
        &body::segment(0, "start", None),
        Some(&key),
    );
    h = put(
        &mut s0,
        1,
        t0,
        h,
        &body::session("start", "1.1.0", "0.1.0", true),
        None,
    );
    h = put(
        &mut s0,
        2,
        t0,
        h,
        &body::settings(true, 90, 0, 0, 64, 0),
        None,
    );
    for seq in 3..943 {
        let b = if seq % 100 == 0 {
            body::checkpoint("periodic", 99, None)
        } else {
            cmd(seq)
        };
        h = put(&mut s0, seq, t0 + seq, h, &b, Some(&key));
    }
    let h942 = h;
    // The second writer: unsigned.
    let (mut sess, mut cps, mut gaps, mut cmds) = (516u32, 510u32, 295u32, 3u32);
    let mut seq = 943;
    let mut start = true;
    while sess + cps + gaps + cmds > 0 {
        for k in [
            "session",
            "gap",
            "checkpoint",
            "command",
            "session",
            "checkpoint",
        ] {
            let n = match k {
                "session" => &mut sess,
                "gap" => &mut gaps,
                "checkpoint" => &mut cps,
                _ => &mut cmds,
            };
            if *n == 0 {
                continue;
            }
            *n -= 1;
            let b = match k {
                "session" => {
                    start = !start;
                    body::session(if start { "end" } else { "start" }, "1.1.0", "0.1.0", true)
                }
                "gap" => body::gap(
                    "signing-unavailable",
                    None,
                    vec![],
                    "keychain unavailable: no keyring",
                ),
                "checkpoint" => body::checkpoint("periodic", 1, None),
                _ => cmd(seq),
            };
            h = put(&mut s0, seq, t0 + seq, h, &b, None);
            seq += 1;
        }
    }
    assert_eq!(seq, 2267);
    // The first writer again, from its own head.
    let mut h = put(&mut s0, 943, t0 + 5000, h942, &cmd(943), Some(&key));
    h = put(&mut s0, 944, t0 + 5001, h, &cmd(944), Some(&key));
    h = put(
        &mut s0,
        945,
        t0 + 5002,
        h,
        &body::checkpoint("seal", 2, None),
        Some(&key),
    );
    let mut s1 = Vec::new();
    h = put(
        &mut s1,
        946,
        t0 + 5003,
        h,
        &body::segment(1, "size", None),
        Some(&key),
    );
    h = put(&mut s1, 947, t0 + 5004, h, &cmd(947), Some(&key));
    h = put(
        &mut s1,
        948,
        t0 + 5005,
        h,
        &body::checkpoint("shutdown", 1, None),
        Some(&key),
    );
    let name = |index| SegmentName { index, day }.file();
    V1Fork {
        files: vec![(name(0), s0), (name(1), s1)],
        last: (948, h),
    }
}

fn write_v1(dir: &Path, files: &[(String, Vec<u8>)]) {
    let log = dir.join("log");
    std::fs::create_dir_all(&log).unwrap();
    for (n, d) in files {
        std::fs::write(log.join(n), d).unwrap();
    }
}

fn read_v1(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir.join("log"))
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

fn chain_record(dir: &Path) -> Record {
    let rs = chain_records(&dir.join("log2"));
    assert_eq!(rs[0].kind, "segment");
    assert_eq!(rs[1].kind, "chain", "{:?}", rs[1]);
    rs[1].clone()
}

#[test]
fn forked_v1_log_is_bridged_not_rewritten() {
    let dir = temp_dir("bridge-fork");
    let f = v1_fork();
    write_v1(&dir, &f.files);
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(
        &mut host,
        "guest.on-events",
        &one_command("after the upgrade"),
    );
    svc.handle(&mut host, "guest.deactivate", &[]);
    // Not a byte of the old log changed.
    assert_eq!(read_v1(&dir), f.files);
    // The link: the old log's last record by position, and its state.
    let c = chain_record(&dir);
    assert_eq!(c.str("previous"), Some("log"));
    assert_eq!(c.u64("previous_seq"), Some(f.last.0));
    assert_eq!(c.str("previous_hash"), Some(chain::hex(&f.last.1).as_str()));
    assert_eq!(
        c.str("previous_state"),
        Some("forked at 943: 1324 records by a second writer")
    );
    // The folder: the old chain reported forked with both branches, the
    // new chain intact, the link matching.
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    let old = rep.chain("log").unwrap();
    assert_eq!(
        old.broken.as_ref().map(|b| b.kind),
        Some(BreakKind::Forked),
        "{rep}"
    );
    let k = &old.forks[0];
    assert_eq!(k.seq, 943);
    assert_eq!(
        (
            k.existing.first_seq,
            k.existing.last_seq,
            k.existing.first.line,
            k.existing.last.line
        ),
        (943, 2266, 944, 2267),
        "{rep}"
    );
    assert_eq!((k.new.first.line, k.new.first_seq), (2268, 943), "{rep}");
    assert_eq!(k.new.last.segment, f.files[1].0, "{rep}");
    assert!(k.new_continues);
    assert!(rep.chain("log2").unwrap().ok(), "{rep}");
    assert_eq!(rep.links.len(), 1);
    assert_eq!(rep.links[0].state, LinkState::Matches, "{rep}");
    assert!(!rep.ok(), "a fork is reported");
    let text = rep.to_string();
    assert!(
        text.contains("written by a second process at the same time"),
        "{text}"
    );
    // The offline command says the same and exits 1.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_audit-log"))
        .arg("verify")
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("== log ==") && stdout.contains("== log2 =="),
        "{stdout}"
    );
    assert!(stdout.contains("it matches"), "{stdout}");
    // A second start does not link again.
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(&mut host, "guest.deactivate", &[]);
    let chains = chain_records(&dir.join("log2"))
        .iter()
        .filter(|r| r.kind == "chain")
        .count();
    assert_eq!(chains, 1);
    assert_eq!(read_v1(&dir), f.files);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every row of every chain of `dir`, housekeeping and checkpoints shown
/// (one row a record).
fn all_rows(dir: &Path) -> Vec<ListRow> {
    let rep = verify::verify_path(&dir.join("log"), &Options::default()).unwrap();
    let foreign = rep.primary().foreign();
    let names = folder::chains(dir).unwrap();
    let stores: Vec<(String, DirStore)> = names
        .into_iter()
        .map(|n| {
            let s = DirStore::open_existing(&dir.join(&n)).unwrap();
            (n, s)
        })
        .collect();
    let chains: Vec<Chain<'_>> = stores
        .iter()
        .map(|(n, s)| Chain {
            name: n,
            store: s,
            foreign: if n == "log" { foreign.as_slice() } else { &[] },
        })
        .collect();
    let filter = Filter {
        housekeeping: true,
        checkpoints: true,
        ..Filter::default()
    };
    let local = LocalTime::fixed(0);
    let view = View {
        filter: &filter,
        local: &local,
        now: now_ms(),
        running: None,
    };
    let mut at: Option<Cursor> = None;
    let mut out = Vec::new();
    loop {
        let p = pager::page(&chains, at.as_ref(), &view, PAGE_ROWS).unwrap();
        out.extend(p.rows);
        match p.next {
            Some(c) => at = Some(c),
            None => return out,
        }
    }
}

#[test]
fn row_ids_unique_across_fork() {
    let dir = temp_dir("rows-fork");
    let f = v1_fork();
    write_v1(&dir, &f.files);
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(
        &mut host,
        "guest.on-events",
        &one_command("after the upgrade"),
    );
    svc.handle(&mut host, "guest.deactivate", &[]);
    let rows = all_rows(&dir);
    let records = f
        .files
        .iter()
        .map(|(_, d)| d.iter().filter(|&&b| b == b'\n').count())
        .sum::<usize>()
        + chain_records(&dir.join("log2")).len();
    assert_eq!(rows.len(), records, "one row a record");
    let mut ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), records, "row ids are unique");
    // The second writer's rows, and only they, say so.
    for r in &rows {
        let at = RowId::parse(&r.id).unwrap();
        let foreign = at.chain == "log" && at.seg == 0 && (944..=2267).contains(&at.line);
        let labelled = r.detail.as_deref().is_some_and(|d| d.contains(FOREIGN));
        assert_eq!(foreign, labelled, "{r:?}");
    }
    // Newest first across the chains: the new chain's rows come first.
    assert!(rows[0].id.starts_with("local|log2|"), "{:?}", rows[0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn details_by_position_returns_the_right_record() {
    let dir = temp_dir("details-fork");
    let f = v1_fork();
    write_v1(&dir, &f.files);
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    let line = |n: usize| -> Vec<u8> {
        f.files[0]
            .1
            .split(|&b| b == b'\n')
            .nth(n - 1)
            .unwrap()
            .to_vec()
    };
    // Seq 943 twice: the second writer's at line 944, the first writer's
    // at line 2268.
    let second = svc.details_text("local|log|0|944");
    let first = svc.details_text("local|log|0|2268");
    assert!(second.contains(&chain::link(&line(944))), "{second}");
    assert!(first.contains(&chain::link(&line(2268))), "{first}");
    assert!(second.contains(FOREIGN), "{second}");
    assert!(!first.contains(FOREIGN), "{first}");
    assert!(first.contains("Command: step 943"), "{first}");
    // A record of the running chain, by the id of the last one written.
    svc.handle(&mut host, "guest.on-events", &one_command("make it so"));
    let id = svc.last_row_id().unwrap();
    assert!(svc.details_text(&id).contains("Command: make it so"));
    // Ids that name nothing.
    assert!(
        svc.details_text("seq:943")
            .contains("does not name a record")
    );
    assert!(
        svc.details_text("local|../x|0|1")
            .contains("does not name a record")
    );
    assert!(
        svc.details_text("local|log|0|99999")
            .contains("no longer in the log")
    );
    assert!(
        svc.details_text("local|log|7|1")
            .contains("no longer in the log")
    );
    svc.handle(&mut host, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_v1_log_without_a_fork_is_bridged_as_ok() {
    let dir = temp_dir("bridge-ok");
    let clock = crabitty_plugin_audit_log::clock::ManualClock::new(now_ms() - 60_000);
    let (mut log, _) = AuditLog::open(
        Box::new(DirStore::new(dir.join("log")).unwrap()),
        Box::new(clock.clone()),
        cfg_v(record::V1),
        Some(signer()),
    )
    .unwrap();
    for i in 0..20 {
        clock.advance(10);
        log.append(&cmd_body(i, record::V1)).unwrap();
    }
    log.close().unwrap();
    drop(log);
    let before = read_v1(&dir);
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(&mut host, "guest.deactivate", &[]);
    assert_eq!(read_v1(&dir), before);
    let c = chain_record(&dir);
    assert_eq!(c.str("previous"), Some("log"));
    assert_eq!(c.str("previous_state"), Some("ok"));
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    assert_eq!(rep.links[0].state, LinkState::Matches);
    // The old log changed after the link: the link check says so.
    // Its last line gets a space: no longer a record.
    let mut files = before.clone();
    let n = files.len() - 1;
    let last = files[n].1.len();
    files[n].1.truncate(last - 1);
    files[n].1.extend_from_slice(b" \n");
    std::fs::write(dir.join("log").join(&files[n].0), &files[n].1).unwrap();
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(
        matches!(rep.links[0].state, LinkState::Differs { .. }),
        "{rep}"
    );
    assert!(!rep.ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn retention_of_the_sealed_log_keeps_the_link_matching() {
    let dir = temp_dir("bridge-retention");
    // An old log of eight days, one segment a day, the newest of yesterday.
    let day = clock::DAY_MS;
    let old = crabitty_plugin_audit_log::clock::ManualClock::new(now_ms() - 8 * day);
    let (mut log, _) = AuditLog::open(
        Box::new(DirStore::new(dir.join("log")).unwrap()),
        Box::new(old.clone()),
        cfg_v(record::V1),
        Some(signer()),
    )
    .unwrap();
    for i in 0..8 {
        log.append(&cmd_body(i, record::V1)).unwrap();
        if i < 7 {
            old.advance(day);
        }
    }
    log.close().unwrap();
    drop(log);
    let days_before = read_v1(&dir).len();
    assert!(days_before >= 8, "{days_before}");
    // The new chain links it.
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(&mut host, "guest.deactivate", &[]);
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert_eq!(rep.links[0].state, LinkState::Matches, "{rep}");
    // Retention of the sealed log removes its oldest days and appends its
    // record after the one the link names: the link still matches and the
    // folder verifies.
    let mut sealed = DirStore::new(dir.join("log")).unwrap();
    let removed =
        crabitty_plugin_audit_log::log::sealed_retention(&mut sealed, 3, now_ms()).unwrap();
    assert!(removed >= 4, "{removed}");
    drop(sealed);
    let after = read_v1(&dir);
    assert!(after.len() < days_before);
    let newest = &after.last().unwrap().1;
    let last_line = newest[..newest.len() - 1]
        .rsplit(|&b| b == b'\n')
        .next()
        .unwrap();
    assert_eq!(record::parse_line(last_line).unwrap().kind, "retention");
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert_eq!(rep.links[0].state, LinkState::Matches, "{rep}");
    assert!(rep.ok(), "{rep}");
    // A line added to the old log by anything else breaks that log's own
    // chain, and the folder says so.
    let (name, mut data) = after.last().unwrap().clone();
    data.extend_from_slice(last_line);
    data.push(b'\n');
    std::fs::write(dir.join("log").join(&name), &data).unwrap();
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(!rep.ok(), "{rep}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fresh_folder_starts_a_v2_chain() {
    let dir = temp_dir("fresh");
    let mut host = FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(&mut host, "guest.on-events", &one_command("true"));
    svc.handle(&mut host, "guest.deactivate", &[]);
    assert!(!dir.join("log").exists(), "no old log is made");
    assert!(dir.join("LOCK").is_file());
    let rs = chain_records(&dir.join("log2"));
    assert!(rs.iter().all(|r| r.v == record::V2));
    assert_eq!(rs[0].kind, "segment");
    let c = &rs[1];
    assert_eq!(c.kind, "chain");
    assert_eq!(c.str("previous"), None);
    assert_eq!(c.u64("previous_seq"), None);
    assert_eq!(c.str("previous_state"), Some("none"));
    assert!(crabitty_plugin_audit_log::runinfo::is_run_id(
        c.str("id").unwrap()
    ));
    let s = &rs[2];
    assert_eq!(
        (s.kind.as_str(), s.str("event")),
        ("session", Some("start"))
    );
    assert!(crabitty_plugin_audit_log::runinfo::is_run_id(
        s.str("run").unwrap()
    ));
    assert_eq!(s.str("host_kind"), Some("gui"));
    assert_eq!(s.str("instance"), Some("primary"));
    assert_eq!(
        s.get("dev_build"),
        Some(&record::Val::B(cfg!(debug_assertions)))
    );
    let cmd = rs.iter().find(|r| r.kind == "command").unwrap();
    assert_eq!(cmd.str("run"), s.str("run"));
    assert_eq!(
        (cmd.u64("cmd"), cmd.str("state"), cmd.str("out_state")),
        (Some(1), Some("finished"), Some("off"))
    );
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok() && rep.primary().sealed, "{rep}");
    assert!(rep.links.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
