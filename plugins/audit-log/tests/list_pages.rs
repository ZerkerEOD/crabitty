//! The record list as a person reads it: one row per app run, sentences
//! instead of raw names, pages of 500 rows read from a cursor, a quit that
//! is not a gap, and the status item's texts.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use crabitty_plugin_audit_log::clock::{LocalTime, ManualClock};
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::pager::{self, Chain, Cursor, PAGE_ROWS, View};
use crabitty_plugin_audit_log::recorder::Recorder;
use crabitty_plugin_audit_log::service::{Filter, Host, Service, list_title, status_of};
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{MemStore, Store};
use crabitty_plugin_audit_log::verify::{self, Mode, Options};
use crabitty_plugin_audit_log::wit::{self, Event, ListRow, Tone};
use crabitty_plugin_rpc::api::{Activation, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::value::Value;

const KEYRING_DOWN: &str = "keychain unavailable: the keychain failed";

fn start(store: &MemStore, clock: &ManualClock, cfg: LogConfig, key: &KeyState) -> Recorder {
    let (log, recovery) = AuditLog::open(
        Box::new(store.clone()),
        Box::new(clock.clone()),
        cfg,
        key.signer(),
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(MemStore::new()),
        Box::new(clock.clone()),
        Settings::default(),
    );
    r.start("1.0.0-draft.1", &recovery, key);
    r
}

fn loaded() -> KeyState {
    KeyState::Loaded(signer())
}

fn cmd(clock: &ManualClock, i: u64, exit: i32) -> Event {
    clock.advance(1000);
    Event::CommandFinished(wit::Command {
        pane: 1 + i % 3,
        tab: 1,
        window: 1,
        command_line: Some(format!("make step-{i}")),
        cwd: Some("/home/u/src".into()),
        exit_code: Some(exit),
        started: None,
        finished: 0,
        duration_ms: Some(1500),
    })
}

/// Every row of the list, all pages, newest first.
fn rows(store: &MemStore, filter: &Filter, running: Option<u64>, now: u64) -> Vec<ListRow> {
    let local = LocalTime::fixed(0);
    let view = View {
        filter,
        local: &local,
        now,
        running: running.map(|s| ("log2", s)),
    };
    let chains = [Chain {
        name: "log2",
        store,
        foreign: &[],
    }];
    let mut out = Vec::new();
    let mut at: Option<Cursor> = None;
    loop {
        let p = pager::page(&chains, at.as_ref(), &view, PAGE_ROWS).unwrap();
        assert!(p.rows.len() <= PAGE_ROWS);
        out.extend(p.rows);
        match p.next {
            Some(c) => at = Some(c),
            None => return out,
        }
    }
}

fn titles(rows: &[ListRow]) -> Vec<String> {
    rows.iter().map(|r| r.title.clone()).collect()
}

fn no_raw_names(rows: &[ListRow]) {
    for r in rows {
        let text = format!("{} {}", r.title, r.detail.clone().unwrap_or_default());
        for raw in [
            "signing-unavailable",
            "plugin-disabled",
            "unclean-shutdown",
            "events-lost",
            "Gap:",
            "seq",
            "Record of kind",
        ] {
            assert!(!text.contains(raw), "{text}");
        }
    }
}

#[test]
fn a_complete_run_and_the_running_one_fold_into_one_row_each() {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 13 * 3_600_000);
    let mut r = start(&store, &clock, LogConfig::default(), &loaded());
    for i in 0..3 {
        r.on_events(&[cmd(&clock, i, 0)]);
    }
    clock.advance(60_000);
    r.end("1.0.0-draft.1", true).unwrap();
    drop(r);
    clock.advance(60_000);
    let mut r = start(&store, &clock, LogConfig::default(), &loaded());
    r.on_events(&[cmd(&clock, 10, 0), cmd(&clock, 11, 2)]);
    let all = rows(
        &store,
        &Filter::default(),
        r.started_seq(),
        clock_now(&clock),
    );
    let t = titles(&all);
    assert_eq!(
        t,
        vec![
            "make step-11",
            "make step-10",
            "Running since 13:02 \u{b7} 2 commands \u{b7} signed",
            "make step-2",
            "make step-1",
            "make step-0",
            "Ran 13:00 to 13:01 \u{b7} 3 commands \u{b7} signed",
        ],
        "{all:#?}"
    );
    no_raw_names(&all);
    // A failed command: the error tone and its exit status as a badge.
    assert_eq!(all[0].tone, Tone::Error);
    assert_eq!(all[0].badges, vec!["Exit 2".to_owned()]);
    assert!(
        all[0].detail.as_deref().unwrap().contains("1.5 s"),
        "{all:#?}"
    );
    assert_eq!(all[1].tone, Tone::Normal);
    assert_eq!(all[2].tone, Tone::Normal);
    assert_eq!(all[0].group.as_deref(), Some("Today"));

    // Housekeeping brings the raw rows back, in words.
    let raw = rows(
        &store,
        &Filter {
            housekeeping: true,
            ..Filter::default()
        },
        r.started_seq(),
        clock_now(&clock),
    );
    let t = titles(&raw);
    for want in [
        "Audit log started",
        "Audit log stopped",
        "The audit log was switched off",
        "Command text stored, logs kept for 90 days",
    ] {
        assert!(t.iter().any(|x| x == want), "{want}: {t:#?}");
    }
    no_raw_names(&raw);
}

fn clock_now(c: &ManualClock) -> u64 {
    use crabitty_plugin_audit_log::clock::Clock;
    c.now_ms()
}

#[test]
fn a_crashed_run_says_it_did_not_shut_down_cleanly() {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 13 * 3_600_000);
    let mut r = start(&store, &clock, LogConfig::default(), &loaded());
    r.on_events(&[cmd(&clock, 0, 0)]);
    r.tick().unwrap();
    // No end: the app was killed.
    drop(r);
    clock.advance(600_000);
    let r = start(&store, &clock, LogConfig::default(), &loaded());
    let all = rows(
        &store,
        &Filter::default(),
        r.started_seq(),
        clock_now(&clock),
    );
    let t = titles(&all);
    assert_eq!(
        t,
        vec![
            "Running since 13:10 \u{b7} 0 commands \u{b7} signed",
            "make step-0",
            "Ran 13:00 to 13:00 \u{b7} 1 command \u{b7} not shut down cleanly",
        ],
        "{all:#?}"
    );
    assert_eq!(all[2].tone, Tone::Warning);
    assert!(
        all[2]
            .detail
            .as_deref()
            .unwrap()
            .contains("The end of this run may be missing"),
        "{all:#?}"
    );
    no_raw_names(&all);
}

#[test]
fn a_run_without_the_keyring_is_one_quiet_row_that_says_not_signed() {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 13 * 3_600_000);
    let key = KeyState::Unavailable(KEYRING_DOWN.into());
    let mut r = start(&store, &clock, LogConfig::default(), &key);
    r.on_events(&[cmd(&clock, 0, 0)]);
    r.end("x", true).unwrap();
    drop(r);
    let r = start(&store, &clock, LogConfig::default(), &key);
    let all = rows(
        &store,
        &Filter::default(),
        r.started_seq(),
        clock_now(&clock),
    );
    let t = titles(&all);
    assert_eq!(
        t,
        vec![
            "Running since 13:00 \u{b7} 0 commands \u{b7} not signed",
            "make step-0",
            "Ran 13:00 to 13:00 \u{b7} 1 command \u{b7} not signed",
        ],
        "{all:#?}"
    );
    assert_eq!(
        all[2].detail.as_deref(),
        Some("Not signed: the keyring could not be reached")
    );
    assert!(all.iter().all(|r| r.tone == Tone::Normal), "{all:#?}");
    no_raw_names(&all);
}

#[test]
fn a_settings_change_in_the_middle_of_a_run_is_its_own_row_in_words() {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 13 * 3_600_000);
    let mut r = start(&store, &clock, LogConfig::default(), &loaded());
    r.on_events(&[cmd(&clock, 0, 0)]);
    r.apply_settings(Settings {
        command_text: false,
        ..Settings::default()
    });
    r.on_events(&[cmd(&clock, 1, 0)]);
    let all = rows(
        &store,
        &Filter::default(),
        r.started_seq(),
        clock_now(&clock),
    );
    assert_eq!(
        titles(&all),
        vec![
            "Command text not stored",
            "Command text switched off",
            "make step-0",
            "Running since 13:00 \u{b7} 2 commands \u{b7} signed",
        ],
        "{all:#?}"
    );
}

/// A store that remembers which files were read.
#[derive(Clone)]
struct Counting(MemStore, Arc<Mutex<Vec<String>>>);

impl Store for Counting {
    fn list(&self) -> std::io::Result<Vec<String>> {
        self.0.list()
    }
    fn read(&self, name: &str) -> std::io::Result<Vec<u8>> {
        self.1.lock().unwrap().push(name.to_owned());
        self.0.read(name)
    }
    fn len(&self, name: &str) -> std::io::Result<u64> {
        self.0.len(name)
    }
    fn append(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
        self.0.append(name, data)
    }
    fn truncate(&mut self, name: &str, len: u64) -> std::io::Result<()> {
        self.0.truncate(name, len)
    }
    fn remove(&mut self, name: &str) -> std::io::Result<()> {
        self.0.remove(name)
    }
    fn sync(&mut self, name: &str) -> std::io::Result<()> {
        self.0.sync(name)
    }
    fn sync_dir(&mut self) -> std::io::Result<()> {
        self.0.sync_dir()
    }
}

#[test]
fn three_thousand_records_page_by_page_with_and_without_a_filter() {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 13 * 3_600_000);
    let cfg = LogConfig {
        segment_max: 64 << 10,
        ..LogConfig::default()
    };
    let mut r = start(&store, &clock, cfg, &loaded());
    let mut failed = 0;
    for i in 0..3000u64 {
        let exit = i32::from(i % 7 == 0);
        failed += u64::from(exit != 0);
        clock.advance(10);
        r.on_events(&[Event::CommandFinished(wit::Command {
            pane: 1,
            command_line: Some(format!("step {i}")),
            exit_code: Some(exit),
            ..Default::default()
        })]);
    }
    let segs = crabitty_plugin_audit_log::log::segments(&store).unwrap();
    assert!(segs.len() > 4, "{}", segs.len());
    let running = r.started_seq();
    let now = clock_now(&clock);

    // Page by page, with the reads counted.
    let reads = Arc::new(Mutex::new(Vec::new()));
    let counting = Counting(store.clone(), reads.clone());
    let local = LocalTime::fixed(0);
    let filter = Filter::default();
    let view = View {
        filter: &filter,
        local: &local,
        now,
        running: running.map(|s| ("log2", s)),
    };
    let chains = [Chain {
        name: "log2",
        store: &counting,
        foreign: &[],
    }];
    let mut at: Option<Cursor> = None;
    let mut all = Vec::new();
    let mut pages = 0;
    let newest = segs.last().unwrap().file();
    loop {
        reads.lock().unwrap().clear();
        let p = pager::page(&chains, at.as_ref(), &view, PAGE_ROWS).unwrap();
        pages += 1;
        let read = reads.lock().unwrap().clone();
        if pages > 1 {
            // Never back to the newest segment: the cursor continues.
            assert!(!read.contains(&newest), "page {pages}: {read:?}");
        }
        // A page plus a peek: never the whole log.
        assert!(read.len() < segs.len(), "page {pages}: {read:?}");
        match p.next {
            Some(c) => {
                assert_eq!(p.rows.len(), PAGE_ROWS);
                at = Some(c);
                all.extend(p.rows);
            }
            None => {
                all.extend(p.rows);
                break;
            }
        }
    }
    // 3000 commands and the run's row.
    assert_eq!(pages, 7);
    assert_eq!(all.len(), 3001);
    let numbers: Vec<u64> = all[..3000]
        .iter()
        .map(|r| r.title.strip_prefix("step ").unwrap().parse().unwrap())
        .collect();
    assert!(numbers.windows(2).all(|w| w[0] == w[1] + 1), "newest first");
    assert_eq!(
        all[3000].title,
        "Running since 13:00 \u{b7} 3000 commands \u{b7} signed"
    );

    // Filtered: the failed commands only, across pages.
    let only_failed = Filter {
        exit: "failed".into(),
        ..Filter::default()
    };
    let f = rows(&store, &only_failed, running, now);
    assert_eq!(f.len() as u64, failed);
    assert!(f.iter().all(|r| r.tone == Tone::Error));

    // The heading.
    assert_eq!(
        list_title(0, PAGE_ROWS, false, Some(3021)),
        "Audit log, rows 1 to 500 \u{b7} 3021 records kept"
    );
    assert_eq!(
        list_title(500, 500, true, None),
        "Audit log, rows 501 to 1000 matching the filter"
    );
    assert_eq!(list_title(0, 7, false, None), "Audit log, 7 rows");
    assert_eq!(
        list_title(0, 0, true, None),
        "Audit log: no rows match the filter"
    );
}

fn verify_ok(store: &MemStore) -> verify::Report {
    let rep = check(&segs(store), &Options::default());
    assert!(rep.ok() && rep.sealed, "{rep}");
    rep
}

#[test]
fn a_quit_is_not_a_gap_and_old_and_new_logs_verify() {
    // Written before: every end has a `plugin-disabled` gap.
    let old = MemStore::new();
    let clock = ManualClock::new(T0 + 1000);
    for _ in 0..2 {
        let mut r = start(&old, &clock, LogConfig::default(), &loaded());
        r.on_events(&[cmd(&clock, 0, 0)]);
        r.end("x", true).unwrap();
    }
    let rep = verify_ok(&old);
    assert_eq!(rep.gaps.get("plugin-disabled"), Some(&2), "{rep}");

    // The same log continued by quits: no new gap, still one chain.
    for _ in 0..2 {
        let mut r = start(&old, &clock, LogConfig::default(), &loaded());
        r.on_events(&[cmd(&clock, 1, 0)]);
        r.end("x", false).unwrap();
    }
    let rep = verify_ok(&old);
    assert_eq!(rep.gaps.get("plugin-disabled"), Some(&2), "{rep}");
    assert_eq!(rep.gaps.get("unclean-shutdown"), None, "{rep}");

    // Both kinds of end fold into run rows.
    let all = rows(&old, &Filter::default(), None, clock_now(&clock));
    assert_eq!(
        all.iter().filter(|r| r.title.starts_with("Ran ")).count(),
        4,
        "{all:#?}"
    );
    no_raw_names(&all);
}

#[derive(Default)]
struct Fake;

impl Host for Fake {
    fn call(&mut self, name: &str, _args: &[u8]) -> Result<Vec<u8>, String> {
        Ok(match name {
            "secrets.get" => Ok::<Option<String>, WitError>(None).to_bytes(),
            "settings.get-all" => {
                let mut w = vec![0u8];
                wit::encode_key_values(&[], &mut w);
                w
            }
            "timers.start" => Ok::<u64, WitError>(3).to_bytes(),
            "log.write" => Vec::new(),
            _ => Ok::<(), WitError>(()).to_bytes(),
        })
    }
}

fn kinds_of(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut files: Vec<_> = std::fs::read_dir(dir.join("log2"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for f in files {
        for l in std::fs::read(f).unwrap().split(|&b| b == b'\n') {
            if let Ok(r) = crabitty_plugin_audit_log::record::parse_line(l) {
                out.push(format!(
                    "{}:{}",
                    r.kind,
                    r.str("reason").or(r.str("event")).unwrap_or("")
                ));
            }
        }
    }
    out
}

#[test]
fn the_service_writes_the_gap_on_deactivate_and_not_on_a_quit() {
    let dir = std::env::temp_dir().join(format!("audit-quit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let act = (Activation::default(),).to_bytes();
    let mut host = Fake;
    // Switched off: the host deactivates it.
    let mut svc = Service::new(&dir);
    assert!(matches!(
        svc.handle(&mut host, "guest.activate", &act),
        Response::Returned(_)
    ));
    svc.handle(&mut host, "guest.deactivate", &[]);
    svc.quit(&mut host);
    let k = kinds_of(&dir);
    let n = k.len();
    assert!(
        k.ends_with(&[
            "session:end".into(),
            "gap:plugin-disabled".into(),
            "checkpoint:shutdown".into()
        ]),
        "{k:?}"
    );
    // Quit: the host ends the service without deactivating it.
    let mut svc = Service::new(&dir);
    svc.handle(&mut host, "guest.activate", &act);
    svc.quit(&mut host);
    let k = kinds_of(&dir);
    assert!(
        k.ends_with(&["session:end".into(), "checkpoint:shutdown".into()]),
        "{k:?}"
    );
    assert!(!k[n..].iter().any(|x| x == "gap:plugin-disabled"), "{k:?}");
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok() && rep.primary().sealed, "{rep}");
    // The verifier reads a log of both in export mode too.
    let mut all = Vec::new();
    let mut files: Vec<_> = std::fs::read_dir(dir.join("log2"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for f in files {
        all.extend(std::fs::read(f).unwrap());
    }
    let rep = verify::verify_segments(&[("export".into(), all)], Mode::Export, &Options::default());
    assert!(rep.ok(), "{rep}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_texts_and_tooltip_without_an_output_store() {
    let clock = ManualClock::new(T0 + 1000);
    let mut r = start(&MemStore::new(), &clock, LogConfig::default(), &loaded());
    let st = status_of(&r);
    assert_eq!(
        (st.text.as_str(), st.tone),
        ("Audit: commands only", Tone::Normal)
    );
    assert_eq!(
        st.tooltip.as_deref(),
        Some(
            "0 commands logged since the app started. Command text is stored. Output is not stored: this terminal cannot pass it on."
        )
    );
    r.on_events(&[cmd(&clock, 0, 0)]);
    r.apply_settings(Settings {
        command_text: false,
        ..Settings::default()
    });
    let st = status_of(&r);
    assert_eq!(st.text, "Audit, no text");
    assert!(
        st.tooltip
            .as_deref()
            .unwrap()
            .starts_with("1 command logged since the app started. Command text is not stored"),
        "{st:?}"
    );
    r.toggle_recording(1);
    r.toggle_recording(2);
    let st = status_of(&r);
    assert_eq!(
        (st.text.as_str(), st.tone),
        ("\u{25cf} Recording 2 panes", Tone::Error)
    );
    assert!(
        st.tooltip
            .unwrap()
            .ends_with("Recording the output of 2 panes.")
    );

    let r = start(
        &MemStore::new(),
        &clock,
        LogConfig::default(),
        &KeyState::Unavailable(KEYRING_DOWN.into()),
    );
    let st = status_of(&r);
    assert_eq!(
        (st.text.as_str(), st.tone),
        ("Audit not signed", Tone::Warning)
    );
    assert_eq!(
        st.tooltip.as_deref(),
        Some(
            "0 commands logged since the app started. Command text is stored. Output is not stored: this terminal cannot pass it on. Checkpoints are not signed because the keyring could not be reached."
        )
    );
}

/// Broken, one of the six states would show another icon than the one meant for
/// it (the recording dot while recording, the shield otherwise), would lose
/// its two words ("not signed", "not stored") beside the icon, would put
/// words beside the icon where all is well, or the words of the status
/// would change.
#[test]
fn each_state_names_its_icon_and_short_text() {
    use crabitty_plugin_audit_log::service::AuditState as S;
    use crabitty_plugin_audit_log::wit::StatusIcon as I;
    let cases = [
        // recording, unsigned, stored, failed, text
        (
            (2, true, true, true, true),
            S::Recording(2),
            "\u{25cf} Recording 2 panes",
            Tone::Error,
            I::Record,
            None,
        ),
        (
            (0, true, true, true, true),
            S::NotSigned,
            "Audit not signed",
            Tone::Warning,
            I::Shield,
            Some("not signed"),
        ),
        (
            (0, false, true, true, true),
            S::OutputNotStored,
            "Audit: output not stored",
            Tone::Warning,
            I::Shield,
            Some("not stored"),
        ),
        (
            (0, false, true, false, false),
            S::NoText,
            "Audit, no text",
            Tone::Normal,
            I::Shield,
            None,
        ),
        (
            (0, false, false, false, true),
            S::CommandsOnly,
            "Audit: commands only",
            Tone::Normal,
            I::Shield,
            None,
        ),
        (
            (0, false, true, false, true),
            S::On,
            "Audit on",
            Tone::Normal,
            I::Shield,
            None,
        ),
    ];
    for ((n, unsigned, stored, failed, text), state, words, tone, icon, short) in cases {
        let got = S::from_parts(n, unsigned, stored, failed, text);
        assert_eq!(got, state);
        assert_eq!(got.text(), (words.to_owned(), tone), "{state:?}");
        assert_eq!(got.icon(), (icon, short), "{state:?}");
        if let Some(t) = short {
            assert!(
                t.chars().count() <= 12,
                "{t:?} is longer than the host keeps"
            );
        }
    }
    // The recorder's own state agrees with the status it sends.
    let clock = ManualClock::new(T0 + 1000);
    let mut r = start(&MemStore::new(), &clock, LogConfig::default(), &loaded());
    assert_eq!(
        crabitty_plugin_audit_log::service::state_with(&r, 0),
        S::CommandsOnly
    );
    r.toggle_recording(1);
    assert_eq!(
        crabitty_plugin_audit_log::service::state_with(&r, 2),
        S::Recording(3)
    );
    assert_eq!(status_of(&r).text, "\u{25cf} Recording 1 pane");
}

/// Broken, the service would not send the icon call with the status, or
/// would send it with another item, icon or short text than its state's.
#[test]
fn the_service_sends_the_icon_beside_the_status() {
    use crabitty_plugin_rpc::status::{SetStatusIconArgs, StatusIcon, names};
    let dir = std::env::temp_dir().join(format!("audit-icon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut h = common::FakeHost::default();
    let mut svc = Service::new(&dir);
    svc.handle(&mut h, "guest.activate", &common::activation());
    let (_, a) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == names::SET_STATUS_ICON)
        .expect("no icon call");
    let (item, window, icon, short) = SetStatusIconArgs::from_bytes(a).unwrap();
    assert_eq!(item, "state");
    assert_eq!(window, None);
    // A fresh, signed log with nothing wrong: the shield alone.
    assert_eq!((icon, short), (Some(StatusIcon::Shield), None));
    svc.handle(&mut h, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn details_are_a_labelled_list_then_the_raw_record() {
    let dir = std::env::temp_dir().join(format!("audit-details-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut host = Fake;
    let mut svc = Service::new(&dir).with_local_time(LocalTime::fixed(3600));
    svc.handle(
        &mut host,
        "guest.activate",
        &(Activation::default(),).to_bytes(),
    );
    let batch = wit::encode_batch(&[Event::CommandFinished(wit::Command {
        pane: 4,
        tab: 2,
        window: 1,
        command_line: Some("false".into()),
        cwd: Some("file://web1/home/u".into()),
        exit_code: Some(1),
        finished: 1,
        duration_ms: Some(2300),
        ..Default::default()
    })]);
    svc.handle(&mut host, "guest.on-events", &batch);
    let id = svc.last_row_id().unwrap();
    assert!(id.starts_with("local|log2|0|"), "{id}");
    let text = svc.details_text(&id);
    for want in [
        "false\n",
        "UTC",
        "Command: false",
        "Exit status: 1, failed",
        "Duration: 2.3 s",
        "Working folder: /home/u",
        "Host: web1",
        "Pane: 4, in tab 2 of window 1",
        "Signed: not yet",
        "Log folder: ",
        "\nRaw record\n",
        "\"kind\": \"command\"",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert!(!text.contains(" UTC\nZ"), "{text}");
    svc.deactivate(&mut host);
    let _ = std::fs::remove_dir_all(&dir);
}
