//! The `remote` record kind (FORMAT.md version 2, revision 2): its strict
//! form and bounds, what the verifier does with it (and what a verifier of
//! revision 1 does), the index's `via` field with the filters on it, and
//! the two blocks of Details.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{T0, signer, temp_dir};

use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::describe::{self, SSH_MANAGER};
use crabitty_plugin_audit_log::index::{self, flag};
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::query::{
    Engine, Filter, MAX_HOSTS, NoOutput, RemoteFact, Row, RowVia, fields_with,
};
use crabitty_plugin_audit_log::record::{self, Record, Val, body2};
use crabitty_plugin_audit_log::store::{DirStore, MemStore, Store};
use crabitty_plugin_audit_log::verify::{self, BreakKind, FindingKind, Mode, Options};

const RUN: &str = "00000000000000aa";

fn via(alias: &str, group: Option<&str>) -> body2::Via {
    body2::Via::new(
        alias,
        None,
        Some(&format!("alice@{alias}.example:22")),
        None,
        group,
        body2::MARKS_INJECTED,
        SSH_MANAGER,
    )
    .expect("valid facts")
}

fn begin(pane: u64, cmd: u64, line: &str, host: &str, at: u64) -> body2::Begin {
    body2::Begin {
        run: RUN.into(),
        pane,
        tab: 1,
        window: 1,
        cmd,
        command: Some(line.into()),
        cwd: Some("/srv".into()),
        host: Some(host.into()),
        user: Some("alice".into()),
        started: at,
        ..Default::default()
    }
}

fn end(at: u64) -> body2::End {
    body2::End {
        state: "finished".into(),
        exit: Some(0),
        finished: at,
        duration_ms: Some(1),
        ..Default::default()
    }
}

/// A version 2 chain writer over any store.
struct W {
    log: AuditLog,
    clock: ManualClock,
}

impl W {
    fn new(store: Box<dyn Store>) -> Self {
        let clock = ManualClock::new(T0);
        let (mut log, _) = AuditLog::open(
            store,
            Box::new(clock.clone()),
            LogConfig {
                version: record::V2,
                ..LogConfig::default()
            },
            Some(signer()),
        )
        .unwrap();
        let who = body2::Identity {
            run: RUN.into(),
            host_kind: "gui".into(),
            instance: "primary".into(),
            ..Default::default()
        };
        log.append(&body2::session("start", "1", "0", true, &who))
            .unwrap();
        Self { log, clock }
    }

    fn on_disk(data: &Path) -> Self {
        Self::new(Box::new(DirStore::new(data.join("log2")).unwrap()))
    }

    fn now(&self) -> u64 {
        use crabitty_plugin_audit_log::clock::Clock;
        self.clock.now_ms()
    }

    /// A command's start, with its `remote` record when `v` is given.
    fn start(
        &mut self,
        pane: u64,
        cmd: u64,
        line: &str,
        host: &str,
        v: Option<&body2::Via>,
    ) -> body2::Begin {
        self.clock.advance(10);
        let b = begin(pane, cmd, line, host, self.now());
        self.log.append(&body2::begin(&b)).unwrap();
        if let Some(v) = v {
            self.log
                .append(&body2::remote(&body2::Remote::after_begin(&b, v, None)))
                .unwrap();
        }
        b
    }

    fn stop(&mut self, b: &body2::Begin) {
        self.clock.advance(5);
        let e = end(self.now());
        self.log
            .append(&body2::command(b, &e, &body2::OutRef::off()))
            .unwrap();
        self.log.end_batch().unwrap();
    }

    fn cmd(&mut self, pane: u64, cmd: u64, line: &str, host: &str, v: Option<&body2::Via>) {
        let b = self.start(pane, cmd, line, host, v);
        self.stop(&b);
    }

    /// A slice of `pane`, with its `remote` record when `v` is given.
    fn slice(&mut self, pane: u64, v: Option<&body2::Via>) -> u64 {
        self.clock.advance(10);
        let from = self.now() - 5;
        self.log
            .append(&body2::output(
                RUN,
                pane,
                from,
                self.now(),
                &body2::OutRef::state("none"),
            ))
            .unwrap();
        if let Some(v) = v {
            self.log
                .append(&body2::remote(&body2::Remote::after_slice(
                    RUN, pane, from, v,
                )))
                .unwrap();
        }
        self.log.end_batch().unwrap();
        from
    }
}

/// A record with one field's value replaced (the line stays canonical).
fn with(r: &Record, name: &str, v: Val) -> Record {
    let mut r = r.clone();
    let i = r
        .fields
        .iter()
        .position(|(n, _)| n == name)
        .expect("a field of the kind");
    r.fields[i].1 = v;
    r
}

fn remote_record() -> Record {
    let b = begin(3, 7, "ls", "prox1", T0);
    Record::new(
        5,
        T0,
        [1; 32],
        &body2::remote(&body2::Remote::after_begin(
            &b,
            &via("web1", Some("acme")),
            Some(2),
        )),
    )
}

// ------------------------------------------------------------- the record

#[test]
fn a_remote_record_round_trips_in_its_field_order() {
    // Broken: a field written out of order, a value lost or changed on the
    // way, or the slice form not telling itself apart from the command form.
    let r = remote_record();
    let line = r.to_line();
    let order = [
        "run",
        "pane",
        "cmd",
        "from",
        "via",
        "alias",
        "env",
        "target",
        "jump",
        "group",
        "marks",
        "parent_cmd",
        "source",
    ];
    let mut at = 0;
    for name in order {
        let i = line[at..]
            .find(&format!("\"{name}\":"))
            .unwrap_or_else(|| panic!("{name} missing or out of order in {line}"));
        at += i + 1;
    }
    let back = record::parse_line(line.as_bytes()).unwrap();
    assert_eq!(back, r);
    let x = body2::Remote::decode(&back).unwrap();
    assert_eq!(x.run, RUN);
    assert_eq!((x.pane, x.cmd, x.from, x.parent_cmd), (3, 7, None, Some(2)));
    assert_eq!(x.via, via("web1", Some("acme")));
    assert_eq!(body2::Remote::from_line(line.as_bytes()).unwrap(), x);
    // A slice: cmd 0 and its start.
    let s = body2::Remote::after_slice(RUN, 4, 1234, &via("db1", None));
    let sr = Record::new(6, T0, [2; 32], &s.body());
    let back =
        body2::Remote::decode(&record::parse_line(sr.to_line().as_bytes()).unwrap()).unwrap();
    assert_eq!(back, s);
    assert_eq!((back.cmd, back.from), (0, Some(1234)));
}

#[test]
fn every_field_of_a_remote_record_is_held_to_its_bound() {
    // Broken: a value over its bound, of the wrong form, or with a control
    // or direction-changing character decodes, so a reader would show or
    // index text no writer of this format writes.
    let r = remote_record();
    let s = |x: &str| Val::S(x.to_owned());
    let ok = |r: &Record| {
        let line = r.to_line();
        let p = record::parse_line(line.as_bytes()).expect("still a canonical line");
        body2::Remote::decode(&p)
    };
    assert!(ok(&r).is_ok());
    let cases: Vec<(&str, Val, bool)> = vec![
        ("alias", s(&"a".repeat(255)), true),
        ("alias", s(&"a".repeat(256)), false),
        ("alias", s("-oProxyCommand=x"), false),
        ("alias", s("a b"), false),
        ("alias", s(""), false),
        ("target", s(&"t".repeat(300)), true),
        ("target", s(&"t".repeat(301)), false),
        ("target", s("a\u{7}b"), false),
        ("target", s("a\u{202e}b"), false),
        ("target", s(""), false),
        ("target", Val::Null, true),
        ("jump", s(&"j".repeat(300)), true),
        ("jump", s(&"j".repeat(301)), false),
        ("jump", s("bastion\n"), false),
        ("group", s(&"g".repeat(64)), true),
        ("group", s(&"g".repeat(65)), false),
        ("group", s("a\u{1b}b"), false),
        ("env", s("wsl:Ubuntu-24.04"), true),
        ("env", s(&format!("wsl:{}", "d".repeat(76))), true),
        ("env", s(&format!("wsl:{}", "d".repeat(77))), false),
        ("env", s("wsl:"), false),
        ("env", s("docker:x"), false),
        ("source", s("io.example.other"), true),
        ("source", s("ssh-manager"), false),
        ("source", s("IO.Example.X"), false),
        ("marks", s(body2::MARKS_PLAIN), true),
        ("marks", s(body2::MARKS_FALLBACK_ENTER), true),
        ("marks", s("sometimes"), false),
        ("via", s("telnet"), false),
        ("run", s("00000000000000AA"), false),
        ("run", s("short"), false),
        // A command carries no slice start; a slice carries one.
        ("from", Val::U(5), false),
    ];
    for (name, v, good) in cases {
        let got = ok(&with(&r, name, v.clone()));
        assert_eq!(got.is_ok(), good, "{name} = {v:?}: {got:?}");
        if let Err(e) = got {
            assert_eq!(e.0, name, "{name} = {v:?}");
        }
    }
    let slice = with(&with(&r, "cmd", Val::U(0)), "from", Val::Null);
    assert_eq!(ok(&slice).unwrap_err().0, "from");
    assert!(ok(&with(&with(&r, "cmd", Val::U(0)), "from", Val::U(9))).is_ok());
    // The constructor of the facts cleans and cuts what it may, and refuses
    // what a record could not hold.
    let v = body2::Via::new(
        "web1",
        Some("wsl:Ubuntu\u{7}"),
        Some(&format!("{}\u{202e}", "t".repeat(400))),
        Some("jump\n1"),
        Some(&"g".repeat(80)),
        body2::MARKS_PLAIN,
        SSH_MANAGER,
    )
    .unwrap();
    assert_eq!(v.env.as_deref(), Some("wsl:Ubuntu"));
    assert_eq!(v.target.as_deref().map(str::len), Some(300));
    assert_eq!(v.jump.as_deref(), Some("jump1"));
    assert_eq!(v.group.as_deref().map(str::len), Some(64));
    assert_eq!(v.wsl(), Some("Ubuntu"));
    for bad in [
        body2::Via::new(
            "-x",
            None,
            None,
            None,
            None,
            body2::MARKS_PLAIN,
            SSH_MANAGER,
        ),
        body2::Via::new("web1", None, None, None, None, "maybe", SSH_MANAGER),
        body2::Via::new("web1", None, None, None, None, body2::MARKS_PLAIN, "nope"),
        body2::Via::new(
            "web1",
            Some("linux"),
            None,
            None,
            None,
            body2::MARKS_PLAIN,
            SSH_MANAGER,
        ),
    ] {
        assert!(bad.is_none());
    }
}

#[test]
fn a_remote_record_with_a_field_more_less_or_moved_is_refused() {
    // Broken: the strict parser takes a `remote` line that is not exactly
    // the kind's fields in their order (two verifiers could read it two
    // ways).
    let line = remote_record().to_line();
    let mut extra = line.clone();
    extra.pop();
    extra.push_str(",\"extra\":1}");
    assert!(record::parse_line(extra.as_bytes()).is_err());
    let missing = line.replace("\"jump\":null,", "");
    assert_ne!(missing, line);
    assert!(record::parse_line(missing.as_bytes()).is_err());
    let moved = line.replace(
        "\"jump\":null,\"group\":\"acme\"",
        "\"group\":\"acme\",\"jump\":null",
    );
    assert_ne!(moved, line);
    assert!(record::parse_line(moved.as_bytes()).is_err());
    // A record of another kind is not a `remote` record.
    let other = Record::new(1, 2, [0; 32], &body2::begin(&begin(1, 1, "x", "h", 1)));
    assert!(body2::Remote::decode(&other).is_err());
    // Revision 1 reads the line as a kind it does not know: header only.
    let old = record::parse_line_rev(line.as_bytes(), 1).unwrap();
    assert!(old.fields.is_empty());
    assert!(record::schema_rev(record::V2, "remote", 1).is_none());
    assert!(record::schema_rev(record::V2, "remote", record::REVISION).is_some());
    assert!(record::schema_rev(record::V2, "begin", 1).is_some());
}

// ----------------------------------------------------------- the verifier

/// A chain with commands over ssh, a slice, and a plain command.
fn chain_with_remotes() -> MemStore {
    let store = MemStore::new();
    let mut w = W::new(Box::new(store.clone()));
    let v = via("web1", Some("acme"));
    w.cmd(1, 1, "uptime", "web1", Some(&v));
    w.slice(1, Some(&v));
    w.cmd(2, 1, "ls", "laptop", None);
    let b = w.start(1, 2, "make", "web1", Some(&v));
    w.stop(&b);
    w.log.close().unwrap();
    store
}

fn remote_lines(segs: &[(String, Vec<u8>)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (si, (_, d)) in segs.iter().enumerate() {
        for (li, l) in common::lines(d).iter().enumerate() {
            if record::parse_line(l).is_ok_and(|r| r.kind == "remote") {
                out.push((si, li));
            }
        }
    }
    out
}

#[test]
fn a_chain_with_remote_records_verifies_without_findings() {
    // Broken: the verifier does not know the kind (it would count it as
    // unknown), or reports a `remote` record after its `begin` as a finding.
    let s = common::segs(&chain_with_remotes());
    assert_eq!(remote_lines(&s).len(), 3);
    let r = common::check(&s, &Options::default());
    assert!(r.ok(), "{r}");
    assert!(r.sealed);
    assert_eq!(r.unknown_kinds, 0, "{r}");
    assert_eq!(r.findings_total, 0, "{r}");
    assert!(r.findings.is_empty());
}

#[test]
fn a_changed_remote_record_breaks_the_chain_at_the_next_record() {
    // Broken: a `remote` record can be changed without the chain saying so
    // (its alias is what the terminal vouches for).
    let s = common::segs(&chain_with_remotes());
    let (si, li) = remote_lines(&s)[0];
    let mut ls = common::lines(&s[si].1);
    let text = String::from_utf8(ls[li].clone()).unwrap();
    assert!(text.contains("\"alias\":\"web1\""));
    ls[li] = text
        .replace("\"alias\":\"web1\"", "\"alias\":\"web9\"")
        .into_bytes();
    // The changed line is still a valid record on its own.
    assert!(body2::Remote::from_line(&ls[li]).is_ok());
    let mut t = s.clone();
    t[si].1 = common::join(&ls);
    let r = common::check(&t, &Options::default());
    let b = r.broken.clone().expect("broken");
    assert_eq!(b.kind, BreakKind::Tampered, "{r}");
    assert_eq!(b.line, li + 2, "the record after the changed one: {r}");
    // A verifier of revision 1 finds the same break.
    let old = verify::verify_segments_as_of(&t, Mode::Directory, &Options::default(), 1);
    assert_eq!(
        old.broken.map(|b| (b.kind, b.line)),
        Some((BreakKind::Tampered, li + 2))
    );
}

#[test]
fn a_remote_record_naming_no_running_command_is_its_own_finding() {
    // Broken: such a record goes unreported, or it breaks the verification
    // (it is a finding; the chain is intact and the rest is still checked).
    let store = MemStore::new();
    let mut w = W::new(Box::new(store.clone()));
    let v = via("web1", None);
    // A `remote` record for a command that never began.
    let ghost = begin(1, 9, "ghost", "web1", 1);
    w.log
        .append(&body2::remote(&body2::Remote::after_begin(
            &ghost, &v, None,
        )))
        .unwrap();
    // One for a command that had ended already.
    let b = w.start(1, 1, "done", "web1", None);
    w.stop(&b);
    w.log
        .append(&body2::remote(&body2::Remote::after_begin(&b, &v, None)))
        .unwrap();
    // A slice's record names no command: never a finding.
    w.slice(1, Some(&v));
    // A proper one.
    w.cmd(1, 2, "fine", "web1", Some(&v));
    w.log.close().unwrap();
    let s = common::segs(&store);
    let r = common::check(&s, &Options::default());
    assert!(r.ok(), "{r}");
    assert!(r.sealed, "verification went on to the end: {r}");
    assert_eq!(r.findings_total, 2, "{r}");
    let lines = remote_lines(&s);
    for (f, (_, li)) in r.findings.iter().zip(&lines) {
        assert_eq!(f.kind, FindingKind::OrphanRemote);
        assert_eq!(f.place.line, li + 1);
    }
    assert!(format!("{r}").contains("orphan-remote"), "{r}");
}

#[test]
fn a_verifier_of_revision_1_passes_a_chain_with_remote_records() {
    // Broken: the claim the format rests on (an older verifier accepts the
    // new kind and still checks its link in the chain) does not hold.
    let s = common::segs(&chain_with_remotes());
    let n = remote_lines(&s).len() as u64;
    let r = verify::verify_segments_as_of(&s, Mode::Directory, &Options::default(), 1);
    assert!(r.ok(), "{r}");
    assert!(r.sealed);
    assert_eq!(r.unknown_kinds, n, "{r}");
    assert!(r.findings.is_empty(), "revision 1 has no findings: {r}");
    // Its link is checked: a `remote` record taken out is a break there too.
    let (si, li) = remote_lines(&s)[1];
    let mut ls = common::lines(&s[si].1);
    ls.remove(li);
    let mut t = s.clone();
    t[si].1 = common::join(&ls);
    let r = verify::verify_segments_as_of(&t, Mode::Directory, &Options::default(), 1);
    assert!(!r.ok(), "{r}");
}

// -------------------------------------------------------------- the index

fn engine(data: &Path) -> Engine {
    Engine::new(data, Arc::new(NoOutput))
}

fn search(e: &mut Engine, f: &Filter) -> Vec<String> {
    let mut v: Vec<String> = e
        .search(f, None, 500)
        .unwrap()
        .rows
        .iter()
        .filter_map(|r| r.command.clone())
        .collect();
    v.sort();
    v
}

#[test]
fn layout_2_labels_begin_command_and_slice_rows_with_their_connection() {
    // Broken: a `remote` record does not reach the rows of its command
    // (same read or a later read than its `begin`), of its slice, or the
    // layout number did not change.
    let data = temp_dir("rk-layout2");
    let mut w = W::on_disk(&data);
    let v = via("web1", Some("acme"));
    w.cmd(1, 1, "uptime", "prox1", Some(&v));
    let running = w.start(1, 2, "tail -f log", "prox1", Some(&v));
    w.log.end_batch().unwrap();
    let mut e = engine(&data);
    // The running command is found by its connection.
    let f = Filter {
        via: Some("WEB1".into()),
        ..Filter::default()
    };
    assert_eq!(search(&mut e, &f), ["tail -f log", "uptime"]);
    // Its end comes in a later read than its `begin` and its record.
    w.stop(&running);
    w.slice(1, Some(&v));
    w.cmd(2, 1, "ls", "laptop", None);
    assert_eq!(search(&mut e, &f), ["tail -f log", "uptime"]);
    let h = e.search(&f, None, 500).unwrap();
    for r in &h.rows {
        assert_eq!(
            r.via,
            Some(RowVia {
                alias: "web1".into(),
                target: Some("alice@web1.example:22".into()),
                group: Some("acme".into()),
            }),
            "{r:?}"
        );
    }
    let ix = e.index("log2").unwrap();
    let mut rows = Vec::new();
    ix.rows_range(0, ix.rows(), &mut rows).unwrap();
    let slices: Vec<_> = rows.iter().filter(|r| r.has(flag::SLICE)).collect();
    assert_eq!(slices.len(), 1);
    assert!(slices[0].has(flag::VIA));
    assert_eq!(
        ix.via(slices[0]).unwrap().map(|x| x.0),
        Some("web1".to_owned())
    );
    // Every begin and command over ssh carries the flag; the local one not.
    let labelled = rows
        .iter()
        .filter(|r| !r.has(flag::SLICE) && r.kind() != index::kind::SESSION)
        .filter(|r| r.has(flag::VIA))
        .count();
    assert_eq!(labelled, 4, "two begins, two commands");
    // A slice is never a search hit.
    assert_eq!(
        e.search(&Filter::default(), None, 500).unwrap().rows.len(),
        3
    );
    let b = std::fs::read(data.join(index::INDEX_DIR).join("log2.rows")).unwrap();
    // The layout is the one this program writes (2 brought the `via` field,
    // 3 the `parent` field of the `nested` kind); never the layout 1 that
    // had no connection.
    assert_eq!(&b[8..12], &index::VERSION.to_le_bytes());
    assert_ne!(&b[8..12], &1u32.to_le_bytes());
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn an_index_of_layout_1_is_built_again_by_its_owner() {
    // Broken: an index written before the `via` field is used as it is (no
    // row would carry the connection), or the owner cannot replace it.
    let data = temp_dir("rk-layout1");
    let mut w = W::on_disk(&data);
    let v = via("web1", None);
    w.cmd(1, 1, "uptime", "prox1", Some(&v));
    let mut e = engine(&data);
    assert_eq!(search(&mut e, &Filter::default()), ["uptime"]);
    drop(e);
    let rows = data.join(index::INDEX_DIR).join("log2.rows");
    let mut b = std::fs::read(&rows).unwrap();
    b[8..12].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(&rows, &b).unwrap();
    let mut e = engine(&data);
    let f = Filter {
        host: Some("web1".into()),
        ..Filter::default()
    };
    assert_eq!(search(&mut e, &f), ["uptime"]);
    assert!(e.index("log2").unwrap().rebuilds >= 1);
    let b = std::fs::read(&rows).unwrap();
    assert_eq!(&b[8..12], &index::VERSION.to_le_bytes());
    let _ = std::fs::remove_dir_all(&data);
}

/// Four commands: on host alpha (no connection), over ssh to beta (group
/// acme, the host says it is x), on host gamma, over ssh to delta (group
/// other).
fn four(data: &Path) -> W {
    let mut w = W::on_disk(data);
    w.cmd(1, 1, "one", "alpha", None);
    w.cmd(2, 1, "two", "x", Some(&via("beta", Some("acme"))));
    w.cmd(3, 1, "three", "gamma", None);
    w.cmd(4, 1, "four", "y", Some(&via("delta", Some("other"))));
    w
}

#[test]
fn host_hosts_via_and_group_filters_use_the_connection() {
    // Broken: `host:` misses a command whose connection names the alias,
    // `hosts` matches a part of a name or a name it was not given, or
    // `via`/`group` match a command without a connection.
    let data = temp_dir("rk-filters");
    let _w = four(&data);
    let mut e = engine(&data);
    let f = |host: Option<&str>, hosts: &[&str], via: Option<&str>, group: Option<&str>| Filter {
        host: host.map(str::to_owned),
        hosts: hosts.iter().map(|s| (*s).to_owned()).collect(),
        via: via.map(str::to_owned),
        group: group.map(str::to_owned),
        ..Filter::default()
    };
    assert_eq!(search(&mut e, &f(Some("beta"), &[], None, None)), ["two"]);
    assert_eq!(search(&mut e, &f(Some("ALPH"), &[], None, None)), ["one"]);
    // The target and group are in the connection's text too.
    assert_eq!(
        search(&mut e, &f(Some("delta.example"), &[], None, None)),
        ["four"]
    );
    assert_eq!(
        search(&mut e, &f(None, &["ALPHA", "beta"], None, None)),
        ["one", "two"]
    );
    // Whole names only, never a part of one; the host a command's host
    // reported is a name as well.
    assert!(search(&mut e, &f(None, &["alph", "bet"], None, None)).is_empty());
    assert_eq!(search(&mut e, &f(None, &["x"], None, None)), ["two"]);
    assert_eq!(search(&mut e, &f(None, &[], Some("Delta"), None)), ["four"]);
    assert!(search(&mut e, &f(None, &[], Some("alpha"), None)).is_empty());
    assert_eq!(search(&mut e, &f(None, &[], None, Some("ACME"))), ["two"]);
    assert!(search(&mut e, &f(None, &[], None, Some("acm"))).is_empty());
    assert_eq!(
        search(&mut e, &f(None, &["delta", "gamma"], None, Some("other"))),
        ["four"]
    );
    // A plain word finds the connection's alias as well.
    assert_eq!(search(&mut e, &Filter::text("delta")), ["four"]);
    // At most 64 names, each cleaned.
    let many = Filter {
        hosts: (0..100).map(|i| format!("h{i}\u{7}")).collect(),
        ..Filter::default()
    }
    .bounded();
    assert_eq!(many.hosts.len(), MAX_HOSTS);
    assert_eq!(many.hosts[0], "h0");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn the_slow_path_over_rows_agrees_with_the_index() {
    // Broken: a row from another log filtered on this side (an older log's
    // answers) is kept or dropped differently from the index's search.
    let data = temp_dir("rk-slow");
    let _w = four(&data);
    let mut e = engine(&data);
    let all: Vec<Row> = e.search(&Filter::default(), None, 500).unwrap().rows;
    assert_eq!(all.len(), 4);
    let filters = [
        Filter::text("o"),
        Filter::text("delta"),
        Filter {
            host: Some("beta".into()),
            ..Filter::default()
        },
        Filter {
            host: Some("gamma".into()),
            ..Filter::default()
        },
        Filter {
            hosts: vec!["alpha".into(), "BETA".into()],
            ..Filter::default()
        },
        Filter {
            via: Some("delta".into()),
            ..Filter::default()
        },
        Filter {
            group: Some("acme".into()),
            ..Filter::default()
        },
        Filter {
            user: Some("ali".into()),
            hosts: vec!["y".into(), "x".into()],
            ..Filter::default()
        },
    ];
    for f in filters {
        let mut by_index: Vec<String> = e
            .search(&f, None, 500)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r.id)
            .collect();
        let mut by_rows: Vec<String> = all
            .iter()
            .filter(|r| f.matches_row(r))
            .map(|r| r.id.clone())
            .collect();
        by_index.sort();
        by_rows.sort();
        assert_eq!(by_index, by_rows, "{f:?}");
    }
    let _ = std::fs::remove_dir_all(&data);
}

// ---------------------------------------------------------------- Details

#[test]
fn details_show_what_this_terminal_knows_apart_from_what_the_host_reported() {
    // Broken: the words of the two blocks differ from these, a jump host or
    // WSL is left out or put in the wrong place, or the marks are told
    // wrongly for a mode.
    let make = |jump: Option<&str>, env: Option<&str>, marks: &str| {
        body2::Via::new(
            "web1",
            env,
            Some("alice@web1.example:22"),
            jump,
            None,
            marks,
            SSH_MANAGER,
        )
        .unwrap()
    };
    let host =
        "Reported by the host (it can forge these): host, folder, command, exit status and output.";
    let cases = [
        (
            None,
            None,
            body2::MARKS_INJECTED,
            "Known to this terminal: connected with ssh to web1 (alice@web1.example:22) from the SSH Manager. Command marks: sent to the host.",
        ),
        (
            Some("bastion"),
            None,
            body2::MARKS_PLAIN,
            "Known to this terminal: connected with ssh to web1 (alice@web1.example:22, through bastion) from the SSH Manager. Command marks: not sent.",
        ),
        (
            None,
            Some("wsl:Ubuntu"),
            body2::MARKS_FALLBACK_ENTER,
            "Known to this terminal: connected with ssh in WSL (Ubuntu) to web1 (alice@web1.example:22) from the SSH Manager. Command marks: not sent; entries are cut at each Enter.",
        ),
        (
            Some("bastion"),
            Some("wsl:Debian"),
            body2::MARKS_INJECTED,
            "Known to this terminal: connected with ssh in WSL (Debian) to web1 (alice@web1.example:22, through bastion) from the SSH Manager. Command marks: sent to the host.",
        ),
    ];
    for (jump, env, marks, want) in cases {
        let v = make(jump, env, marks);
        let [known, reported] = describe::remote_sentences(&v);
        assert_eq!(known, want);
        assert_eq!(reported, host);
        let blocks = describe::remote_blocks(&v);
        assert_eq!(blocks[0].0, "Known to this terminal");
        assert_eq!(blocks[1].0, "Reported by the host (it can forge these)");
    }
    // No target: no brackets; another plugin is not called the SSH Manager.
    let v = body2::Via::new(
        "web1",
        None,
        None,
        Some("j"),
        None,
        body2::MARKS_PLAIN,
        "io.example.other",
    )
    .unwrap();
    assert_eq!(
        describe::remote_sentences(&v)[0],
        "Known to this terminal: connected with ssh to web1 (through j) from another plugin. Command marks: not sent."
    );
    // The engine's Details carry the record, and the fields show both
    // blocks after the command line.
    let data = temp_dir("rk-details");
    let mut w = W::on_disk(&data);
    w.cmd(
        1,
        1,
        "uptime",
        "prox1",
        Some(&make(Some("bastion"), None, body2::MARKS_INJECTED)),
    );
    w.cmd(1, 2, "local", "laptop", None);
    let mut e = engine(&data);
    let id = |e: &mut Engine, q: &str| {
        e.search(&Filter::text(q), None, 5).unwrap().rows[0]
            .id
            .clone()
    };
    let up = id(&mut e, "uptime");
    let d = e.details(&up).unwrap();
    let fact = d.remote.clone().expect("the remote record");
    assert_eq!(fact.remote.via.alias, "web1");
    assert_eq!(fact.remote.cmd, 1);
    assert_eq!(d.row.via.as_ref().map(|v| v.alias.as_str()), Some("web1"));
    let rec = record::parse_line(d.proof.lines[0].as_bytes()).unwrap();
    let f = fields_with(&rec, Some(&fact.remote));
    let labels: Vec<&str> = f.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(
        &labels[..3],
        [
            "Command",
            "Known to this terminal",
            "Reported by the host (it can forge these)"
        ]
    );
    // The line travels as it is and reads back the same.
    assert_eq!(RemoteFact::from_line(&fact.line).unwrap(), fact);
    let local = id(&mut e, "local");
    let d = e.details(&local).unwrap();
    assert!(d.remote.is_none() && d.row.via.is_none());
    // The record list says it in words too.
    let r = common::chain_records(&data.join("log2"))
        .into_iter()
        .find(|r| r.kind == "remote")
        .unwrap();
    let t = describe::describe(&r, None).text;
    assert_eq!(t.title, "Connected with ssh to web1");
    assert!(
        t.more
            .unwrap()
            .starts_with("Known to this terminal: connected with ssh to web1")
    );
    let _ = std::fs::remove_dir_all(&data);
}
