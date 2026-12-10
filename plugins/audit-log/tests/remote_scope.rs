//! A search over a scope: marked computers contacted quietly within the
//! budgets, after the scope rested, never through the interactive call
//! but for a sign-in; why one could not be read, remembered for two
//! minutes; this computer's rows first; one host's answers never push out
//! another's; a row of this computer folded into the host's own; the names
//! sent only to this computer's session daemon (or applied here when it is
//! older); the published host list read through the host.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::directory::{self, Directory, header_word};
use crabitty_plugin_audit_log::proto::{self, HelloInfo, Reply, Request};
use crabitty_plugin_audit_log::query::{Filter, Hits, Row, RowKind, RowParent, RowVia};
use crabitty_plugin_audit_log::remote::{
    self, DIAL_CONCURRENCY, MAX_OPEN_HOSTS, NOTE_FILTERED_HERE, PER_SOURCE_CACHE, QueryApi, Reach,
    SearchPage,
};
use crabitty_plugin_audit_log::scope::{LocalSource, Scope};
use crabitty_plugin_audit_log::service::Host;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::hosts::ReachKind;
use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelOpened, ClientRole, CloseReason, names};
use crabitty_plugin_rpc::value::{Bytes, Value};

/// A window: channels to hosts (quiet or interactive) and to the session
/// daemon, what was sent on each, what closed, why.
#[derive(Default)]
struct Win {
    next: u64,
    /// Channel → its host (`None`: the session daemon).
    chans: BTreeMap<u64, Option<String>>,
    /// Channels open now.
    open: BTreeSet<u64>,
    quiet: Vec<String>,
    interactive: Vec<Option<String>>,
    sent: Vec<(u64, Vec<u8>)>,
    closed: Vec<u64>,
    kinds: BTreeMap<u64, ReachKind>,
    share: Option<Result<Vec<u8>, WitError>>,
    share_reads: usize,
}

impl Win {
    fn chan_of(&self, alias: &str) -> Option<u64> {
        self.chans
            .iter()
            .rev()
            .find(|(c, h)| h.as_deref() == Some(alias) && self.open.contains(c))
            .map(|(c, _)| *c)
    }

    /// The requests sent on `chan`, decoded.
    fn requests(&self, chan: u64) -> Vec<(u32, Request)> {
        self.sent
            .iter()
            .filter(|(c, _)| *c == chan)
            .filter_map(|(_, b)| proto::decode_request(b).ok())
            .collect()
    }
}

impl Host for Win {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let ok = || Ok::<(), WitError>(()).to_bytes();
        Ok(match name {
            "channels4.open-host-quiet" => {
                let (h, _, _, t) = <(String, String, String, u32)>::from_bytes(args).unwrap();
                assert_eq!(t, remote::QUIET_TIMEOUT_MS);
                self.next += 1;
                self.quiet.push(h.clone());
                self.chans.insert(self.next, Some(h));
                self.open.insert(self.next);
                Ok::<u64, WitError>(self.next).to_bytes()
            }
            "channels3.open-host" => {
                let (h, _, _) = <(Option<String>, String, String)>::from_bytes(args).unwrap();
                self.next += 1;
                self.interactive.push(h.clone());
                self.chans.insert(self.next, h);
                self.open.insert(self.next);
                Ok::<u64, WitError>(self.next).to_bytes()
            }
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                self.sent.push((c, b));
                ok()
            }
            n if n == names::CHANNELS_CLOSE => {
                let (c,) = <(u64,)>::from_bytes(args).unwrap();
                self.open.remove(&c);
                self.closed.push(c);
                Vec::new()
            }
            "channels4.close-kind" => {
                let (c,) = <(u64,)>::from_bytes(args).unwrap();
                self.kinds.remove(&c).to_bytes()
            }
            "channels3.close-detail" => None::<String>.to_bytes(),
            "shares.read" => {
                let (p, n) = <(String, String)>::from_bytes(args).unwrap();
                assert_eq!(
                    (p.as_str(), n.as_str()),
                    (directory::SSH_MANAGER, directory::SHARE)
                );
                self.share_reads += 1;
                match self.share.clone() {
                    Some(Ok(b)) => Ok::<Bytes, WitError>(Bytes(b)).to_bytes(),
                    Some(Err(e)) => Err::<Bytes, WitError>(e).to_bytes(),
                    None => Err::<Bytes, WitError>(WitError::Gone).to_bytes(),
                }
            }
            _ => ok(),
        })
    }
}

fn api(tag: &str) -> (QueryApi, Win, ManualClock, std::path::PathBuf) {
    let dir = common::temp_dir(tag);
    let mut api = QueryApi::new(&dir);
    let clock = ManualClock::new(common::T0);
    api.set_clock(Box::new(clock.clone()));
    (api, Win::default(), clock, dir)
}

fn hello(machine: &str, can: &[&str]) -> Vec<u8> {
    proto::encode_reply(
        0,
        &Reply::Hello(HelloInfo {
            proto: 1,
            plugin_version: "0.3.0".into(),
            machine: Some(machine.into()),
            user: None,
            chains: vec!["log2".into()],
            public_key: Some(crabitty_plugin_audit_log::chain::hex(&[7; 32])),
            anchor: None,
            can: can.iter().map(|s| (*s).to_owned()).collect(),
        }),
    )
}

/// Opens and greets `chan` (the host says `machine` and `can`).
fn greet(api: &mut QueryApi, w: &mut Win, chan: u64, machine: &str, can: &[&str]) {
    api.on_channel(
        w,
        &ChannelEvent::Opened(ChannelOpened {
            chan,
            client: 0,
            role: ClientRole::ReadWrite,
            name: "audit".into(),
        }),
    );
    api.on_channel(w, &ChannelEvent::Data(chan, hello(machine, can)));
}

/// Answers every search on `chan` not answered yet with `rows`.
fn answer_searches(
    api: &mut QueryApi,
    w: &mut Win,
    chan: u64,
    answered: &mut BTreeSet<(u64, u32)>,
    rows: &[Row],
) {
    for (rid, req) in w.requests(chan) {
        if !answered.insert((chan, rid)) {
            continue;
        }
        let hits = Hits {
            rows: rows.to_vec(),
            next: None,
            done: true,
            note: None,
        };
        let reply = match req {
            Request::Search { .. } => Reply::Hits(hits),
            Request::SearchIn { .. } => Reply::HitsVia(hits),
            Request::Parents(inner) if matches!(*inner, Request::SearchIn { .. }) => {
                Reply::Parents(Box::new(Reply::HitsVia(hits)))
            }
            _ => continue,
        };
        api.on_channel(
            w,
            &ChannelEvent::Data(chan, proto::encode_reply(rid, &reply)),
        );
    }
}

fn row(id: &str, at: u64, command: &str, host: Option<&str>, via: Option<&str>) -> Row {
    Row {
        id: id.into(),
        kind: RowKind::Command,
        at,
        ended: Some(at + 1),
        exit: Some(0),
        run: String::new(),
        pane: 1,
        cmd: 1,
        state: None,
        command: Some(command.into()),
        cwd: Some("/srv".into()),
        host: host.map(str::to_owned),
        user: None,
        session_name: None,
        window_title: None,
        tab_title: None,
        elevated: None,
        elevated_by: None,
        out: None,
        text: None,
        excerpt: None,
        parent: None,
        via: via.map(|a| RowVia {
            alias: a.into(),
            target: None,
            group: None,
        }),
    }
}

fn remote_only(hosts: &[&str]) -> Scope {
    Scope {
        remote: hosts.iter().map(|h| (*h).to_owned()).collect(),
        ..Scope::default()
    }
}

fn reach(page: &SearchPage, alias: &str) -> Reach {
    page.reach
        .iter()
        .find(|(a, _)| a == alias)
        .map(|(_, r)| r.clone())
        .unwrap()
}

#[test]
fn forty_marked_hosts_stay_within_the_budgets_and_are_contacted_quietly() {
    // Broken, more than 6 contacts run at once, more than 12 channels are
    // open, a host is contacted before the scope rested, or the
    // interactive call (a password window) is used.
    let (mut api, mut w, clock, _dir) = api("scope-budget");
    let hosts: Vec<String> = (0..40).map(|i| format!("h{i}")).collect();
    let refs: Vec<&str> = hosts.iter().map(String::as_str).collect();
    let scope = remote_only(&refs);
    let page = api.search_scope(&mut w, &scope, &Filter::default(), None, 50);
    assert!(page.pending);
    assert!(w.quiet.is_empty(), "contacted before the scope rested");
    assert!(page.reach.iter().all(|(_, r)| *r == Reach::Waiting));
    clock.advance(remote::REST_MS);
    let mut greeted = BTreeSet::new();
    let mut answered = BTreeSet::new();
    let mut done = false;
    for _ in 0..200 {
        api.pump(&mut w);
        let page = api.search_scope(&mut w, &scope, &Filter::default(), None, 50);
        let dialing = w.open.iter().filter(|c| !greeted.contains(*c)).count();
        assert!(dialing <= DIAL_CONCURRENCY, "{dialing} contacts at once");
        assert!(
            w.open.len() <= MAX_OPEN_HOSTS,
            "{} channels open",
            w.open.len()
        );
        if !page.pending {
            assert_eq!(page.summary.as_deref(), Some("40 computers searched."));
            done = true;
            break;
        }
        let open: Vec<u64> = w.open.iter().copied().collect();
        for c in open {
            if greeted.insert(c) {
                let h = w.chans[&c].clone().unwrap();
                greet(&mut api, &mut w, c, &h, &[]);
            }
            answer_searches(&mut api, &mut w, c, &mut answered, &[]);
        }
    }
    assert!(done, "the search never finished");
    let mut q = w.quiet.clone();
    q.sort();
    q.dedup();
    assert_eq!(q.len(), 40, "every host contacted");
    assert!(w.interactive.is_empty(), "the interactive call was used");
    // Only the sign-in opens it.
    api.sign_in(&mut w, "h3").unwrap();
    assert_eq!(w.interactive, vec![Some("h3".to_owned())]);
    assert!(api.sign_in(&mut w, "-x").is_err());
}

#[test]
fn each_kind_has_its_sentence_and_the_summary_counts_them() {
    // Broken, a kind reads as another or a generic sentence, the 8-second
    // wording is wrong, or the summary miscounts.
    let product = crabitty_brand::PRODUCT_NAME;
    let cases = [
        (ReachKind::Offline, 0, "Offline: a1 could not be reached.".to_owned()),
        (
            ReachKind::Offline,
            8_000,
            "Offline: a1 did not answer within 8 seconds.".to_owned(),
        ),
        (
            ReachKind::NeedsSignIn,
            0,
            "Needs sign-in: a1 asks for a password or a key that is not loaded.".to_owned(),
        ),
        (
            ReachKind::HostKeyUnknown,
            0,
            "Needs sign-in: the SSH host key of a1 is not known yet. Connect to it once to check the key.".to_owned(),
        ),
        (
            ReachKind::HostKeyChanged,
            0,
            "The SSH host key of a1 has changed, so it was not contacted.".to_owned(),
        ),
        (
            ReachKind::NoProgram,
            0,
            format!("No {product} there: a1 has no {product} session daemon, so it keeps no audit log."),
        ),
        (
            ReachKind::TooOld,
            0,
            format!("Too old: {product} on a1 is too old to share its audit log; update it."),
        ),
        (
            ReachKind::NoPlugin,
            0,
            "Audit switched off: the audit log on a1 is switched off.".to_owned(),
        ),
        (
            ReachKind::Refused,
            0,
            "Only an administrator connection can read the audit log of a1.".to_owned(),
        ),
    ];
    for (kind, wait, sentence) in cases {
        let (mut api, mut w, clock, _dir) = api("scope-kinds");
        api.set_rest_ms(0);
        let scope = remote_only(&["a1"]);
        api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
        let c = w.chan_of("a1").expect("contacted");
        clock.advance(wait);
        w.kinds.insert(c, kind);
        api.on_channel(&mut w, &ChannelEvent::Closed(c, CloseReason::Refused));
        let page = api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
        assert_eq!(reach(&page, "a1"), Reach::Failed(kind, sentence.clone()));
        assert_eq!(
            page.parts,
            vec![(
                "host:a1".to_owned(),
                remote::PartState::Failed(sentence.clone())
            )]
        );
        assert_eq!(remote::reach_sentence(kind, "a1", wait), sentence);
    }
    let r = |k| Reach::Failed(k, String::new());
    let all = vec![
        ("a".to_owned(), r(ReachKind::Offline)),
        ("b".to_owned(), r(ReachKind::NeedsSignIn)),
        ("c".to_owned(), Reach::Ready(3)),
    ];
    // A computer that could not be read is not counted as searched.
    assert_eq!(
        remote::summary(&all),
        "1 of 3 computers searched, 1 offline, 1 needs sign-in."
    );
    let two = vec![
        ("a".to_owned(), r(ReachKind::NeedsSignIn)),
        ("b".to_owned(), r(ReachKind::HostKeyUnknown)),
    ];
    assert_eq!(
        remote::summary(&two),
        "0 of 2 computers searched, 2 need sign-in."
    );
    let mixed = vec![
        ("a".to_owned(), Reach::Ready(1)),
        ("b".to_owned(), Reach::Connecting),
        ("c".to_owned(), r(ReachKind::NoPlugin)),
        ("d".to_owned(), r(ReachKind::TooOld)),
        ("e".to_owned(), r(ReachKind::Offline)),
    ];
    assert_eq!(
        remote::summary(&mixed),
        "2 of 5 computers searched, 1 offline, 2 could not be read."
    );
    assert_eq!(
        remote::summary(&[("a".to_owned(), r(ReachKind::Offline))]),
        "0 of 1 computer searched, 1 offline."
    );
    assert_eq!(
        remote::summary(&[("a".to_owned(), Reach::Ready(0))]),
        "1 computer searched."
    );
}

#[test]
fn a_failure_is_remembered_for_two_minutes_unless_tried_again() {
    // Broken, a host that could not be read is contacted on every search
    // (a connection, and a record on the host, each time), or "Try again"
    // does not contact it.
    let (mut api, mut w, clock, _dir) = api("scope-memory");
    api.set_rest_ms(0);
    let scope = remote_only(&["a1"]);
    api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    let c = w.chan_of("a1").unwrap();
    w.kinds.insert(c, ReachKind::Offline);
    api.on_channel(&mut w, &ChannelEvent::Closed(c, CloseReason::Refused));
    assert_eq!(w.quiet.len(), 1);
    clock.advance(remote::FAILURE_MEMORY_MS - 1);
    let page = api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    api.pump(&mut w);
    assert_eq!(w.quiet.len(), 1, "contacted again within two minutes");
    assert!(!page.pending);
    assert!(matches!(
        reach(&page, "a1"),
        Reach::Failed(ReachKind::Offline, _)
    ));
    // "Try again" forgets it.
    api.try_again("a1");
    api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    assert_eq!(w.quiet.len(), 2);
    // Failing again, then two minutes later, it is contacted again.
    let c = w.chan_of("a1").unwrap();
    w.kinds.insert(c, ReachKind::NeedsSignIn);
    api.on_channel(&mut w, &ChannelEvent::Closed(c, CloseReason::Refused));
    clock.advance(remote::FAILURE_MEMORY_MS);
    api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    assert_eq!(w.quiet.len(), 3);
}

#[test]
fn parents_are_asked_only_of_a_daemon_that_says_it_and_kept_only_from_it() {
    // Broken, an older daemon (one that does not say `parents`) gets a
    // request with the parents bit it cannot read, a daemon that says it
    // is not asked, the parent of a row read from the daemon is lost, or
    // a host is asked for parents.
    let scope = Scope {
        local: vec![LocalSource::Service],
        hosts_filter: vec!["web1".into()],
        ..Scope::default()
    };
    let f = Filter::text("uname");
    let mut entry = row("local|log2|0|1", 10, "uname", Some("web1"), None);
    entry.parent = Some(RowParent {
        cmd: 1,
        command: Some("ssh web1".into()),
    });
    for (can, asked) in [
        (&[proto::can::SEARCH_IN][..], false),
        (&[proto::can::SEARCH_IN, proto::can::PARENTS][..], true),
    ] {
        let (mut api, mut w, _clock, _dir) = api(&format!("scope-parents-{asked}"));
        api.set_rest_ms(0);
        api.search_scope(&mut w, &scope, &f, None, 10);
        let svc = *w.chans.keys().next().unwrap();
        greet(&mut api, &mut w, svc, "here", can);
        let reqs = w.requests(svc);
        match reqs.last() {
            Some((_, Request::SearchIn { .. })) => assert!(!asked, "{reqs:?}"),
            Some((_, Request::Parents(inner))) => {
                assert!(asked, "{reqs:?}");
                assert!(matches!(**inner, Request::SearchIn { .. }), "{reqs:?}");
            }
            other => panic!("not op 11: {other:?}"),
        }
        let mut answered = BTreeSet::new();
        answer_searches(
            &mut api,
            &mut w,
            svc,
            &mut answered,
            std::slice::from_ref(&entry),
        );
        let page = api.search_scope(&mut w, &scope, &f, None, 10);
        assert_eq!(page.rows.len(), 1, "{page:?}");
        // Op 11 without the bit carries no parent; with it, the parent.
        let want = if asked { entry.parent.clone() } else { None };
        assert_eq!(page.rows[0].1.parent, want);
    }
    // A host that says `parents` is still asked op 2.
    let (mut api, mut w, _clock, _dir) = api("scope-parents-host");
    api.add_host(&mut w, "web1").unwrap();
    let c = w.chan_of("web1").unwrap();
    greet(
        &mut api,
        &mut w,
        c,
        "web1",
        &[proto::can::SEARCH_IN, proto::can::PARENTS],
    );
    api.search(&mut w, &["host:web1".to_owned()], &f, None, 10);
    let reqs = w.requests(c);
    assert!(
        reqs.iter()
            .all(|(_, r)| !matches!(r, Request::Parents(_) | Request::SearchIn { .. })),
        "{reqs:?}"
    );
    assert!(
        reqs.iter()
            .any(|(_, r)| matches!(r, Request::Search { .. })),
        "{reqs:?}"
    );
}

#[test]
fn this_computers_rows_come_first_and_the_names_go_only_to_its_daemon() {
    // Broken, a page waits for a host before showing this computer's rows,
    // the names reach a remote computer, or the daemon is not asked with
    // them.
    let (mut api, mut w, _clock, _dir) = api("scope-local-first");
    api.set_rest_ms(0);
    let scope = Scope {
        local: vec![LocalSource::Service],
        hosts_filter: vec!["web1".into(), "web1.acme.example".into()],
        remote: vec!["web1".into()],
        ..Scope::default()
    };
    let f = Filter::text("make");
    api.search_scope(&mut w, &scope, &f, None, 10);
    let svc = *w
        .chans
        .iter()
        .find(|(_, h)| h.is_none())
        .map(|(c, _)| c)
        .unwrap();
    greet(&mut api, &mut w, svc, "here", &[proto::can::SEARCH_IN]);
    let reqs = w.requests(svc);
    let Some((_, Request::SearchIn { filter, .. })) = reqs.last() else {
        panic!("the daemon was not asked with op 11: {reqs:?}");
    };
    assert_eq!(filter.hosts, scope.hosts_filter);
    let mut answered = BTreeSet::new();
    answer_searches(
        &mut api,
        &mut w,
        svc,
        &mut answered,
        &[row("local|log2|0|1", 10, "make", Some("web1"), None)],
    );
    let page = api.search_scope(&mut w, &scope, &f, None, 10);
    assert!(page.pending, "the host is still being contacted");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].0, remote::SERVICE);
    assert_eq!(reach(&page, "web1"), Reach::Connecting);
    // The host is asked with op 2, never with the names.
    let c = w.chan_of("web1").unwrap();
    greet(&mut api, &mut w, c, "web1", &[proto::can::SEARCH_IN]);
    let host_bytes: Vec<&Vec<u8>> = w
        .sent
        .iter()
        .filter(|(ch, _)| *ch == c)
        .map(|(_, b)| b)
        .collect();
    assert!(!host_bytes.is_empty());
    for b in host_bytes {
        assert!(!b.windows(17).any(|x| x == b"web1.acme.example"));
        assert_ne!(b.get(3), Some(&proto::op::SEARCH_IN));
    }
}

#[test]
fn a_search_narrowed_to_a_group_and_the_same_search_without_it_are_asked_apart() {
    // Broken, the answer kept for a search narrowed to a group's names is
    // given again to the same words without the names (or the other way
    // round): this computer's commands on other computers go missing, or a
    // group shows another group's hosts.
    let (mut api, mut w, _clock, _dir) = api("scope-names-key");
    api.set_rest_ms(0);
    let narrowed = Scope {
        local: vec![LocalSource::Service],
        hosts_filter: vec!["web1".into()],
        ..Scope::default()
    };
    let everything = Scope {
        local: vec![LocalSource::Service],
        ..Scope::default()
    };
    let f = Filter::text("deploy");
    api.search_scope(&mut w, &narrowed, &f, None, 10);
    let svc = *w.chans.keys().next().unwrap();
    greet(&mut api, &mut w, svc, "here", &[proto::can::SEARCH_IN]);
    let mut answered = BTreeSet::new();
    let web1 = row("local|log2|0|1", 10, "deploy", Some("web1"), None);
    let db9 = row("local|log2|0|2", 9, "deploy", Some("db9"), None);
    answer_searches(
        &mut api,
        &mut w,
        svc,
        &mut answered,
        std::slice::from_ref(&web1),
    );
    let page = api.search_scope(&mut w, &narrowed, &f, None, 10);
    assert_eq!(page.rows.len(), 1, "{page:?}");
    let asked = w.requests(svc).len();
    // The same words over every computer: asked again, not the kept answer.
    let page = api.search_scope(&mut w, &everything, &f, None, 10);
    assert!(page.pending, "the narrowed answer was reused: {page:?}");
    let reqs = w.requests(svc);
    assert_eq!(reqs.len(), asked + 1, "{reqs:?}");
    let Some((_, Request::SearchIn { filter, .. })) = reqs.last() else {
        panic!("not op 11: {reqs:?}");
    };
    assert!(filter.hosts.is_empty(), "{filter:?}");
    answer_searches(&mut api, &mut w, svc, &mut answered, &[web1.clone(), db9]);
    let page = api.search_scope(&mut w, &everything, &f, None, 10);
    assert_eq!(page.rows.len(), 2, "{page:?}");
    // And back: the narrowed search keeps its own answer.
    let page = api.search_scope(&mut w, &narrowed, &f, None, 10);
    assert_eq!(page.rows.len(), 1, "{page:?}");
    assert_eq!(page.rows[0].1.id, web1.id);
}

#[test]
fn a_search_narrowed_to_names_is_never_answered_with_the_one_without() {
    // Broken, the answer kept for a search without names is given to the
    // same words narrowed to some names (or the other way round): a group
    // or a name that matches nothing still shows every command of this
    // computer, and the daemon is never asked with the names.
    let (mut api, mut w, _clock, _dir) = api("scope-names-key-plain-first");
    let plain = Scope {
        local: vec![LocalSource::Service],
        ..Scope::default()
    };
    let named = Scope {
        hosts_filter: vec!["no-such-name.example".into()],
        ..plain.clone()
    };
    let f = Filter::text("make");
    api.search_scope(&mut w, &plain, &f, None, 10);
    let svc = *w.chans.keys().next().unwrap();
    greet(&mut api, &mut w, svc, "here", &[proto::can::SEARCH_IN]);
    let mut answered = BTreeSet::new();
    answer_searches(
        &mut api,
        &mut w,
        svc,
        &mut answered,
        &[row("local|log2|0|1", 10, "make", None, None)],
    );
    let page = api.search_scope(&mut w, &plain, &f, None, 10);
    assert!(!page.pending, "{page:?}");
    assert_eq!(page.rows.len(), 1);
    // The same words with a name: asked again, with the name.
    let page = api.search_scope(&mut w, &named, &f, None, 10);
    assert!(
        page.pending,
        "answered from the search without names: {page:?}"
    );
    assert!(page.rows.is_empty(), "{page:?}");
    let reqs = w.requests(svc);
    let Some((_, Request::SearchIn { filter, .. })) = reqs.last() else {
        panic!("the daemon was not asked again with op 11: {reqs:?}");
    };
    assert_eq!(filter.hosts, named.hosts_filter);
    answer_searches(&mut api, &mut w, svc, &mut answered, &[]);
    let page = api.search_scope(&mut w, &named, &f, None, 10);
    assert!(!page.pending, "{page:?}");
    assert!(page.rows.is_empty(), "{page:?}");
    // The search without names keeps its own answer.
    let page = api.search_scope(&mut w, &plain, &f, None, 10);
    assert_eq!(page.rows.len(), 1, "{page:?}");
}

#[test]
fn an_older_daemon_is_asked_plainly_and_its_rows_narrowed_here() {
    // Broken, an older daemon gets a request it cannot read, or its rows
    // of other computers stay in the page.
    let (mut api, mut w, _clock, _dir) = api("scope-older");
    let scope = Scope {
        local: vec![LocalSource::Service],
        hosts_filter: vec!["web1".into()],
        ..Scope::default()
    };
    api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    let svc = *w.chans.keys().next().unwrap();
    greet(&mut api, &mut w, svc, "here", &[]);
    assert!(matches!(
        w.requests(svc).last(),
        Some((_, Request::Search { .. }))
    ));
    let mut answered = BTreeSet::new();
    answer_searches(
        &mut api,
        &mut w,
        svc,
        &mut answered,
        &[
            row("local|log2|0|1", 10, "make", Some("WEB1"), None),
            row("local|log2|0|2", 9, "make", Some("other"), None),
        ],
    );
    let page = api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    assert_eq!(page.rows.len(), 1, "{page:?}");
    assert_eq!(page.rows[0].1.id, "local|log2|0|1");
    assert_eq!(page.note.as_deref(), Some(NOTE_FILTERED_HERE));
}

#[test]
fn one_host_cannot_push_out_anothers_answers() {
    // Broken, a host that answers much drops another host's pages (they
    // would be asked again, and the other host contacted again).
    let (mut api, mut w, _clock, _dir) = api("scope-cache");
    api.add_host(&mut w, "a").unwrap();
    api.add_host(&mut w, "b").unwrap();
    let (ca, cb) = (w.chan_of("a").unwrap(), w.chan_of("b").unwrap());
    greet(&mut api, &mut w, ca, "a", &[]);
    greet(&mut api, &mut w, cb, "b", &[]);
    let mut answered = BTreeSet::new();
    let small = [row("local|log2|0|1", 1, "ls", None, None)];
    let b_src = vec!["host:b".to_owned()];
    api.search(&mut w, &b_src, &Filter::text("first"), None, 10);
    answer_searches(&mut api, &mut w, cb, &mut answered, &small);
    let kept = api.cached_bytes("host:b");
    assert!(kept > 0);
    // Host a: about 40 KiB an answer, over 6 MiB in all.
    let big: Vec<Row> = (0..10)
        .map(|i| {
            row(
                &format!("local|log2|0|{i}"),
                i,
                &"x".repeat(4000),
                None,
                None,
            )
        })
        .collect();
    let a_src = vec!["host:a".to_owned()];
    for i in 0..160 {
        api.search(&mut w, &a_src, &Filter::text(&format!("w{i}")), None, 10);
        answer_searches(&mut api, &mut w, ca, &mut answered, &big);
    }
    assert!(api.cached_bytes("host:a") <= PER_SOURCE_CACHE + (64 << 10));
    assert_eq!(
        api.cached_bytes("host:b"),
        kept,
        "b's answer was pushed out"
    );
    let before = w.requests(cb).len();
    let page = api.search(&mut w, &b_src, &Filter::text("first"), None, 10);
    assert!(!page.pending);
    assert_eq!(w.requests(cb).len(), before, "b was asked again");
}

#[test]
fn a_row_of_this_computer_folds_into_the_hosts_own_but_a_forged_twin_does_not() {
    // Broken, the same command shows twice, a row of this computer without
    // a twin of that host disappears, or a host copying another machine's
    // row hides it.
    let (mut api, mut w, _clock, _dir) = api("scope-fold");
    api.set_rest_ms(0);
    let scope = Scope {
        local: vec![LocalSource::Service],
        remote: vec!["web1".into()],
        ..Scope::default()
    };
    api.search_scope(&mut w, &scope, &Filter::default(), None, 20);
    let svc = *w
        .chans
        .iter()
        .find(|(_, h)| h.is_none())
        .map(|(c, _)| c)
        .unwrap();
    greet(&mut api, &mut w, svc, "here", &[proto::can::SEARCH_IN]);
    let c = w.chan_of("web1").unwrap();
    greet(&mut api, &mut w, c, "web1", &[]);
    let t = 1_000_000;
    let mut answered = BTreeSet::new();
    answer_searches(
        &mut api,
        &mut w,
        svc,
        &mut answered,
        &[
            // Ran over this terminal's ssh to web1.
            row("local|log2|0|1", t, "make", Some("web1"), Some("web1")),
            // Ran on another computer; web1 copies it below.
            row(
                "local|log2|0|2",
                t - 10_000,
                "deploy",
                Some("db9"),
                Some("db9"),
            ),
            // Ran over ssh to web1, no twin there.
            row(
                "local|log2|0|3",
                t - 20_000,
                "ls",
                Some("web1"),
                Some("web1"),
            ),
        ],
    );
    answer_searches(
        &mut api,
        &mut w,
        c,
        &mut answered,
        &[
            row("local|log2|0|7", t + 1_500, "make", Some("web1"), None),
            row("local|log2|0|8", t - 10_000, "deploy", Some("db9"), None),
            // Another start, more than 2 seconds apart: not a twin.
            row("local|log2|0|9", t - 23_000, "ls", Some("web1"), None),
        ],
    );
    let page = api.search_scope(&mut w, &scope, &Filter::default(), None, 20);
    assert!(!page.pending);
    let ids: Vec<(&str, &str)> = page
        .rows
        .iter()
        .map(|(s, r)| (s.as_str(), r.id.as_str()))
        .collect();
    assert!(
        !ids.contains(&(remote::SERVICE, "local|log2|0|1")),
        "{ids:?}"
    );
    assert!(ids.contains(&("host:web1", "local|log2|0|7")));
    assert!(
        ids.contains(&(remote::SERVICE, "local|log2|0|2")),
        "forged twin hid it"
    );
    assert!(ids.contains(&(remote::SERVICE, "local|log2|0|3")));
    assert_eq!(page.rows.len(), 5);
    assert_eq!(page.folded.len(), 1);
    let f = &page.folded[0];
    assert_eq!(page.rows[f.row].1.id, "local|log2|0|7");
    assert_eq!(
        (f.source.as_str(), f.id.as_str()),
        (remote::SERVICE, "local|log2|0|1")
    );
    // A host's row never carries a connection of its own.
    assert!(
        page.rows
            .iter()
            .filter(|(s, _)| s.starts_with("host:"))
            .all(|(_, r)| r.via.is_none())
    );
}

#[test]
fn the_machine_name_a_host_gives_is_kept_privately() {
    // Broken, the name is not kept (this computer's records of the host
    // are not found by its group), kept uncleaned, or readable by others.
    let (mut api, mut w, _clock, dir) = api("scope-learned");
    api.add_host(&mut w, "web1").unwrap();
    let c = w.chan_of("web1").unwrap();
    greet(&mut api, &mut w, c, "box-\u{1b}a\u{202e}", &[]);
    assert_eq!(remote::read_learned(&dir, "web1").as_deref(), Some("box-a"));
    api.set_directory(Directory::parse(
        format!("{} 1\nweb1\tacme\t\t\t1\tweb1\n", header_word()).as_bytes(),
    ));
    assert_eq!(
        api.learned_names().get("web1").map(String::as_str),
        Some("box-a")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let f = dir
            .join(remote::REMOTES)
            .join(remote::learned_name_file("web1"));
        assert_eq!(
            std::fs::metadata(f).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn the_host_list_is_read_through_the_host_at_most_every_ten_seconds() {
    // Broken, the list is read on every keystroke, the SSH Manager switched
    // off is not said, or a list is not taken.
    let (mut api, mut w, clock, _dir) = api("scope-share");
    w.share = Some(Err(WitError::Unsupported("unavailable".into())));
    api.refresh_directory(&mut w);
    assert_eq!(
        api.directory().note.as_deref(),
        Some(directory::NOTE_MANAGER_OFF)
    );
    w.share = Some(Ok(format!(
        "{} 1\nweb1\tacme\t\t\t1\tweb1\n",
        header_word()
    )
    .into_bytes()));
    assert!(!api.refresh_directory(&mut w));
    assert_eq!(w.share_reads, 1);
    clock.advance(remote::DIRECTORY_EVERY_MS);
    assert!(api.refresh_directory(&mut w));
    assert_eq!(api.directory().marked().count(), 1);
    clock.advance(remote::DIRECTORY_EVERY_MS);
    w.share = Some(Err(WitError::Denied("shares".into())));
    api.refresh_directory(&mut w);
    assert_eq!(
        api.directory().note.as_deref(),
        Some(directory::NOTE_UNREADABLE)
    );
    clock.advance(remote::DIRECTORY_EVERY_MS);
    w.share = None;
    api.refresh_directory(&mut w);
    assert_eq!(api.directory(), &Directory::default());
}

#[test]
fn an_idle_channel_closes_after_five_minutes_and_a_typed_scope_rests() {
    // Broken, a channel stays open with no question, or a scope still
    // being typed contacts hosts.
    let (mut api, mut w, clock, _dir) = api("scope-idle");
    let scope = remote_only(&["web1"]);
    api.search_scope(&mut w, &scope, &Filter::default(), None, 10);
    clock.advance(remote::REST_MS - 1);
    // The scope changes before it rested: the wait starts again.
    let scope2 = remote_only(&["web1", "web2"]);
    api.search_scope(&mut w, &scope2, &Filter::default(), None, 10);
    clock.advance(remote::REST_MS - 1);
    api.pump(&mut w);
    assert!(w.quiet.is_empty(), "contacted before the scope rested");
    clock.advance(1);
    assert!(api.pump(&mut w), "the view is told to ask again");
    assert_eq!(w.quiet.len(), 2);
    let c = w.chan_of("web1").unwrap();
    greet(&mut api, &mut w, c, "web1", &[]);
    let mut answered = BTreeSet::new();
    answer_searches(&mut api, &mut w, c, &mut answered, &[]);
    assert!(api.hosts_open());
    clock.advance(remote::IDLE_CLOSE_MS);
    api.pump(&mut w);
    assert!(w.closed.contains(&c));
}
