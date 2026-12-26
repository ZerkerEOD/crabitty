use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use super::*;

const NOW: u64 = 1_766_750_400_000; // 26 Dec 2025 12:00 UTC

fn os(w: &[&str]) -> Vec<OsString> {
    w.iter().map(OsString::from).collect()
}

fn usage_of(w: &[&str]) -> String {
    match parse(&os(w)) {
        Err(Bad::Usage(m)) => m,
        other => panic!("{w:?}: {other:?}"),
    }
}

fn a_run(n: u64) -> Run {
    Run {
        id: format!("r{n}"),
        agent: "claude".into(),
        title: "Claude Code".into(),
        cwd: "/srv/work/parser".into(),
        started_ms: NOW - 3_600_000,
        start_from: StartFrom::Command,
        ended_ms: Some(NOW - 1_800_000),
        end_known: true,
        state: RunState::Ended,
        session_ids: vec!["5f2c1d7e".into()],
        resume: Some(vec!["claude".into(), "--resume".into(), "5f2c1d7e".into()]),
        in_pane: true,
        changed_ms: NOW - 1_800_000 - n,
    }
}

fn hello() -> Vec<u8> {
    RunsReply::Hello {
        schema: runs_schema::SCHEMA,
        keep_days: 90,
    }
    .encode()
}

fn page(runs: Vec<Run>, next: Option<&str>) -> Vec<u8> {
    RunsReply::Runs {
        runs,
        next: next.map(str::to_owned),
        as_of_ms: NOW,
    }
    .encode()
}

type Asked = Rc<RefCell<Vec<RunsRequest>>>;

/// The plugin's side of the channel: answers each request by a function of
/// the test, and keeps what it was asked.
struct Fake<F> {
    answer: F,
    waiting: VecDeque<Vec<u8>>,
    asked: Asked,
}

impl<F: FnMut(&RunsRequest) -> Vec<Vec<u8>>> Pipe for Fake<F> {
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        let m = RunsRequest::decode(data).expect("a request of the channel");
        self.waiting.extend((self.answer)(&m));
        self.asked.borrow_mut().push(m);
        Ok(())
    }
    fn recv(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        Ok(self.waiting.pop_front())
    }
}

/// A command run in a world of the test.
struct Ran {
    code: u8,
    out: String,
    err: String,
    asked: Vec<RunsRequest>,
}

fn run_with(
    w: &[&str],
    off: Option<&'static str>,
    width: usize,
    open: &mut Open<'_>,
) -> (u8, String, String) {
    let a = parse(&os(w)).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut o = Out {
        out: &mut out,
        err: &mut err,
        json: a.json,
    };
    let mut world = World {
        off,
        cwd: None,
        now_ms: NOW,
        local: LocalTime::fixed(0),
        width,
        open,
    };
    let code = run(&a, &mut world, &mut o);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

/// Runs `w` against a plugin that answers by `answer`.
fn asked_of(
    w: &[&str],
    width: usize,
    answer: impl FnMut(&RunsRequest) -> Vec<Vec<u8>> + 'static,
) -> Ran {
    let asked: Asked = Asked::default();
    let mut fake = Some(Fake {
        answer,
        waiting: VecDeque::new(),
        asked: Rc::clone(&asked),
    });
    let (code, out, err) = run_with(w, None, width, &mut |_, _| {
        Ok(Box::new(fake.take().expect("one channel")))
    });
    let asked = asked.borrow().clone();
    Ran {
        code,
        out,
        err,
        asked,
    }
}

/// A plugin with these runs, which pages and limits as the channel says:
/// `next` is the position to go on from.
fn plugin(runs: Vec<Run>) -> impl FnMut(&RunsRequest) -> Vec<Vec<u8>> + 'static {
    move |m| {
        vec![match m {
            RunsRequest::Hello { .. } => hello(),
            RunsRequest::Runs {
                under,
                since_ms,
                after,
                limit,
            } => {
                let from: usize = after.as_deref().map_or(0, |a| a.parse().unwrap());
                let all: Vec<Run> = runs
                    .iter()
                    .filter(|r| {
                        under
                            .as_deref()
                            .is_none_or(|u| r.cwd == u || r.cwd.starts_with(&format!("{u}/")))
                    })
                    .filter(|r| since_ms.is_none_or(|s| r.changed_ms >= s))
                    .cloned()
                    .collect();
                let bound = all.len().min(usize::from(*limit));
                let to = (from + runs_schema::MAX_RUNS)
                    .min(bound)
                    .max(from.min(bound));
                // As the service: `next` whenever runs are left, also when
                // the limit is used up.
                let next = (to < all.len()).then(|| to.to_string());
                page(all[from.min(to)..to].to_vec(), next.as_deref())
            }
            RunsRequest::Agents => RunsReply::Agents {
                agents: vec![
                    AgentInfo {
                        name: "claude".into(),
                        title: "Claude Code".into(),
                        start: vec!["claude".into()],
                    },
                    AgentInfo {
                        name: "agy".into(),
                        title: "Antigravity".into(),
                        start: vec!["agy".into()],
                    },
                ],
            }
            .encode(),
        }]
    }
}

/// The lines of a `--json` answer, each held to the schema file; a key the
/// schema does not name is an error too.
fn lines(text: &str) -> Vec<serde_json::Value> {
    let schema: serde_json::Value = serde_json::from_str(SCHEMA).unwrap();
    text.lines()
        .map(|l| {
            assert!(l.starts_with("{\"v\":1,"), "{l}");
            let v = super::super::control_tests::valid(SCHEMA, l);
            for k in v.as_object().unwrap().keys() {
                assert!(
                    schema["properties"].get(k).is_some(),
                    "{k} is not in the schema: {l}"
                );
            }
            v
        })
        .collect()
}

#[test]
fn every_usage_error_says_what_is_wrong() {
    // Broken, a mistyped command would run with something left out, or
    // fail without saying why.
    assert!(usage_of(&["find"]).contains("runs or list"));
    assert!(usage_of(&["--json"]).contains("runs or list"));
    assert!(usage_of(&["runs", "--under"]).contains("needs a value"));
    assert!(usage_of(&["runs", "--under", ""]).contains("needs a value"));
    assert!(usage_of(&["runs", "--since"]).contains("needs a value"));
    for bad in ["0", "5001", "70000", "x", "-1"] {
        assert!(
            usage_of(&["runs", "--limit", bad]).contains("from 1 to 5000"),
            "{bad}"
        );
    }
    assert!(usage_of(&["runs", "-H", "-oProxyCommand=x"]).contains("not an SSH alias"));
    assert!(usage_of(&["runs", "--all"]).contains("is not an option of agents runs"));
    assert!(usage_of(&["runs", "claude"]).contains("is not a word of agents runs"));
    for o in ["--under", "--since", "--since-ms", "--limit", "-H"] {
        assert!(
            usage_of(&["list", o, "1"]).contains("is not an option of agents list"),
            "{o}"
        );
    }
    let a = parse(&os(&[
        "runs", "--under", "x", "--since", "2h", "--limit", "5000", "-H", "box", "--json",
    ]))
    .unwrap();
    assert_eq!(
        a,
        Args {
            sub: Sub::Runs,
            under: Some("x".into()),
            since: Some("2h".into()),
            since_ms: None,
            limit: Some(5000),
            host: Some("box".into()),
            json: true,
        }
    );
    for bad in ["2h", "-1", "1.5", "253402300800000", "99999999999999999999"] {
        assert!(
            usage_of(&["runs", "--since-ms", bad]).contains("milliseconds since 1970"),
            "{bad}"
        );
    }
    assert!(
        usage_of(&["runs", "--since-ms", "1", "--since", "2h"]).contains("not both"),
        "either way round"
    );
    // A time that is not one is a usage error before anything is opened.
    let (code, _, err) = run_with(&["runs", "--since", "soon"], None, 80, &mut |_, _| {
        panic!("opened")
    });
    assert_eq!(code, exit_code::USAGE);
    assert!(err.contains("30m, 2h, 3d"), "{err}");
}

#[test]
fn shared_accounts_and_paired_devices_are_refused() {
    // Broken, a connection that may not read the record would be tried, or
    // refused with a usage error instead of exit 7.
    for w in [
        &["runs", "--of", "dana"][..],
        &["runs", "-D", "phone", "--json"],
        &["list", "--of", "dana"],
        &["runs", "--of"],
    ] {
        let b = parse(&os(w)).unwrap_err();
        assert!(matches!(b, Bad::Refused(_)), "{w:?}: {b:?}");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut o = Out {
            out: &mut out,
            err: &mut err,
            json: true,
        };
        assert_eq!(o.bad(&b), exit_code::REFUSED);
        let l = lines(std::str::from_utf8(&out).unwrap());
        assert_eq!(l[0]["error"]["name"], "refused");
    }
}

#[test]
fn the_folder_is_absolute_and_names_no_dots() {
    // Broken, the plugin would be asked for a folder no run can have (a
    // relative one, one with `..`), and `--under .` would find nothing.
    assert_eq!(
        usage_of_folder("work", None, false),
        "The folder this command runs in cannot be read: give --under a whole path."
    );
    #[cfg(unix)]
    {
        let here = Path::new("/no/such/place");
        let f = |d: &str| folders(d, Some(here), false).unwrap();
        assert_eq!(f("."), ["/no/such/place"]);
        assert_eq!(f("./a/"), ["/no/such/place/a"]);
        assert_eq!(f("../x"), ["/no/such/x"]);
        assert_eq!(f("/no/such/a//b/."), ["/no/such/a/b"]);
        assert_eq!(f("/"), ["/"]);
    }
    #[cfg(windows)]
    {
        let here = Path::new(r"C:\no\such\place");
        let f = |d: &str| folders(d, Some(here), false).unwrap();
        assert_eq!(f("."), [r"C:\no\such\place"]);
        assert_eq!(f(r"..\x"), [r"C:\no\such\x"]);
        assert_eq!(f(r"C:/no/such/a\"), [r"C:\no\such\a"]);
    }
    // On another computer it goes as it is, and has to be a whole path of
    // any system.
    assert_eq!(folders("/srv/x", None, true).unwrap(), ["/srv/x"]);
    assert_eq!(folders(r"C:\x", None, true).unwrap(), [r"C:\x"]);
    assert!(usage_of_folder("x", Some(Path::new("/srv")), true).contains("whole path"));
    let long = format!("/{}", "a".repeat(MAX_FOLDER));
    assert!(usage_of_folder(&long, None, true).contains("too long"));
    assert_eq!(without_verbatim(r"\\?\C:\x"), r"C:\x");
    assert_eq!(without_verbatim(r"\\?\UNC\srv\x"), r"\\srv\x");
    assert_eq!(without_verbatim(r"C:\x"), r"C:\x");
}

fn usage_of_folder(d: &str, cwd: Option<&Path>, remote: bool) -> String {
    match folders(d, cwd, remote) {
        Err(Bad::Usage(m)) => m,
        other => panic!("{d}: {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn a_folder_reached_through_a_link_is_asked_for_by_both_its_names() {
    // Broken, runs the system reports in the real folder would be missing
    // when the person names the link they work through (or the reverse).
    let root = std::env::temp_dir().join(format!("agents-under-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("real/a")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    let text = |p: PathBuf| p.into_os_string().into_string().unwrap();
    let real = text(std::fs::canonicalize(root.join("real/a")).unwrap());
    let link = text(root.join("link/a"));
    let got = folders(&link, None, false).unwrap();
    assert_eq!(got, [link.clone(), real.clone()]);
    // `..` after a link: where the system goes, not what the text says.
    let up = folders(&text(root.join("link/..")), None, false).unwrap();
    assert_eq!(up, [text(std::fs::canonicalize(&root).unwrap())]);

    let mut first = a_run(1);
    first.cwd = link.clone();
    let mut second = a_run(0);
    second.cwd = real;
    let r = asked_of(
        &["runs", "--under", &link, "--json"],
        80,
        plugin(vec![first, second]),
    );
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(r.code, 0, "{}", r.err);
    // One list, the latest change first.
    let l = lines(&r.out);
    let ids: Vec<_> = l.iter().filter(|v| v["type"] == "run").collect();
    assert_eq!(ids.len(), 2);
    assert_eq!((&ids[0]["id"], &ids[1]["id"]), (&"r0".into(), &"r1".into()));
}

#[test]
fn off_is_said_without_opening_anything() {
    // Broken, a plugin that was switched off would read as a failure (or
    // the session daemon would be asked and start it).
    let mut c = crabitty_config::Config::default();
    assert_eq!(switched_off(&c), None);
    c.plugins.disabled = vec!["io.zerkersec.agents-ui".into()];
    assert_eq!(switched_off(&c), None, "the window's part only");
    c.plugins.disabled.push(PLUGIN_ID.into());
    assert_eq!(switched_off(&c), Some(PLUGIN_OFF));
    c.plugins.enabled = false;
    assert_eq!(switched_off(&c), Some(PLUGINS_OFF));
    let mut c = crabitty_config::Config::default();
    c.sessiond.plugins = false;
    assert_eq!(switched_off(&c), Some(DAEMON_PLUGINS_OFF));

    let never: &mut Open<'_> = &mut |_, _| panic!("opened");
    let (code, out, _) = run_with(&["runs", "--json"], Some(PLUGIN_OFF), 80, never);
    assert_eq!(code, exit_code::NOT_RUNNING);
    let l = lines(&out);
    assert_eq!(l.len(), 2);
    assert_eq!(
        (&l[0]["type"], &l[0]["state"]),
        (&"status".into(), &"off".into())
    );
    assert_eq!(l[0]["message"], PLUGIN_OFF);
    assert_eq!((&l[1]["type"], &l[1]["count"]), (&"end".into(), &0.into()));
    let (code, out, err) = run_with(&["list"], Some(PLUGIN_OFF), 80, never);
    assert_eq!((code, out.as_str()), (exit_code::NOT_RUNNING, ""));
    assert!(err.contains(PLUGIN_OFF), "{err}");
    // This computer's configuration says nothing about a host.
    let mut asked = None;
    let (code, _, _) = run_with(&["runs", "-H", "box"], Some(PLUGIN_OFF), 80, &mut |h, _| {
        asked = h.map(str::to_owned);
        Err(Stop::NotReachable("x".into()))
    });
    assert_eq!(
        (code, asked.as_deref()),
        (exit_code::TRANSPORT, Some("box"))
    );
}

#[test]
fn no_daemon_not_reachable_and_refused_have_their_states() {
    // Broken, a program could not tell a daemon that does not run from a
    // plugin that failed, or either from a refusal.
    let daemon = |m: &str| ClientError::Daemon {
        code: crabitty_session_proto::msg::ErrorCode::Failed,
        message: m.into(),
    };
    for (stop, code, state) in [
        (Stop::NoDaemon, 4, "no-daemon"),
        (
            not_opened(&daemon("the plugin is not running")),
            6,
            "not-reachable",
        ),
        (not_opened(&daemon("too many channels")), 6, "not-reachable"),
        (not_opened(&ClientError::Timeout), 6, "not-reachable"),
    ] {
        let s = stop.clone();
        let (c, out, _) = run_with(&["runs", "--json"], None, 80, &mut |_, _| Err(s.clone()));
        assert_eq!(c, code, "{stop:?}");
        let l = lines(&out);
        assert_eq!(l[0]["state"], state, "{stop:?}");
        assert!(l[0]["message"].is_string());
        assert_eq!(l.last().unwrap()["type"], "end");
    }
    // Every sentence of a daemon without the plugin is passed on.
    for w in NO_PLUGIN_WORDS {
        match not_opened(&daemon(w)) {
            Stop::NotReachable(m) => assert!(m.contains(w), "{m}"),
            other => panic!("{w}: {other:?}"),
        }
    }
    let refused = not_opened(&daemon("read-only clients cannot open this channel"));
    assert!(matches!(refused, Stop::Refused(_)), "{refused:?}");
    let (c, out, _) = run_with(&["runs", "--json"], None, 80, &mut |_, _| {
        Err(refused.clone())
    });
    assert_eq!(c, exit_code::REFUSED);
    assert_eq!(lines(&out)[0]["error"]["name"], "refused");
}

#[test]
fn the_json_lines_keep_their_golden_form_and_their_schema() {
    // Broken, a key would be renamed, moved, dropped or added without the
    // schema saying so, and programs reading version 1 would break.
    let r = asked_of(&["runs", "--json"], 80, plugin(vec![a_run(0)]));
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(
        r.out,
        concat!(
            r#"{"v":1,"type":"status","state":"on","message":null,"keep_days":90,"as_of_ms":1766750400000}"#,
            "\n",
            r#"{"v":1,"type":"run","id":"r0","agent":"claude","title":"Claude Code","cwd":"/srv/work/parser","#,
            r#""started_ms":1766746800000,"start_from":"command","ended_ms":1766748600000,"end_known":true,"#,
            r#""state":"ended","session_ids":["5f2c1d7e"],"resume":["claude","--resume","5f2c1d7e"],"#,
            r#""in_pane":true,"changed_ms":1766748600000,"#,
            r#""untrusted":["agent","title","cwd","session_ids","resume"]}"#,
            "\n",
            r#"{"v":1,"type":"end","count":1,"more":false,"left_out":0}"#,
            "\n",
        )
    );
    lines(&r.out);
    // A run that still runs, as the plugin's own file writes it: the same
    // fields with the same values (but for `v`, `type` and `untrusted`).
    let mut live = a_run(1);
    live.ended_ms = None;
    live.resume = None;
    live.state = RunState::Waiting;
    live.start_from = StartFrom::Seen;
    let mut v = lines(&format!("{}\n", json_run(&live))).remove(0);
    let o = v.as_object_mut().unwrap();
    for k in ["v", "type", "untrusted"] {
        assert!(o.remove(k).is_some());
    }
    assert_eq!(v, serde_json::to_value(&live).unwrap());

    let r = asked_of(&["list", "--json"], 80, plugin(vec![]));
    assert_eq!(r.code, 0);
    let l = lines(&r.out);
    assert_eq!(
        r.out.lines().nth(2).unwrap(),
        r#"{"v":1,"type":"agent","name":"agy","title":"Antigravity","start":["agy"]}"#
    );
    assert_eq!(l.last().unwrap()["count"], 2);
}

#[test]
fn runs_are_asked_for_page_by_page_up_to_the_limit() {
    // Broken, the command would show the first page only, more than was
    // asked for, or not say that there are more.
    let many: Vec<Run> = (0..300).map(a_run).collect();
    let count = |r: &Ran| lines(&r.out).last().unwrap().clone();
    let r = asked_of(&["runs", "--json"], 80, plugin(many.clone()));
    let end = count(&r);
    assert_eq!((&end["count"], &end["more"]), (&200.into(), &true.into()));
    // `hello`, then as many pages as 201 runs need, each with the same limit.
    assert_eq!(r.asked[0], RunsRequest::Hello { schema: 1 });
    assert_eq!(r.asked.len(), 5);
    for (i, m) in r.asked[1..].iter().enumerate() {
        let RunsRequest::Runs { after, limit, .. } = m else {
            panic!("{m:?}");
        };
        assert_eq!(*limit, 201);
        let want = (i > 0).then(|| (i * 64).to_string());
        assert_eq!(*after, want);
    }
    let r = asked_of(
        &["runs", "--json", "--limit", "300"],
        80,
        plugin(many.clone()),
    );
    let end = count(&r);
    assert_eq!((&end["count"], &end["more"]), (&300.into(), &false.into()));
    let r = asked_of(&["runs", "--limit", "3"], 80, plugin(many));
    assert_eq!(r.out.lines().count(), 4);
    assert!(r.err.contains(MORE), "{}", r.err);
    // The channel's own bound: never more than it allows is asked for, and
    // the plugin's `next` on the last page says whether runs are left.
    let most: Vec<Run> = (0..5100).map(a_run).collect();
    let r = asked_of(
        &["runs", "--json", "--limit", "5000"],
        80,
        plugin(most.clone()),
    );
    let end = count(&r);
    assert_eq!((&end["count"], &end["more"]), (&5000.into(), &true.into()));
    assert!(
        r.asked[1..]
            .iter()
            .all(|m| matches!(m, RunsRequest::Runs { limit: 5000, .. }))
    );
    let r = asked_of(
        &["runs", "--json", "--limit", "5000"],
        80,
        plugin(most[..4999].to_vec()),
    );
    let end = count(&r);
    assert_eq!((&end["count"], &end["more"]), (&4999.into(), &false.into()));
    // Exactly as many as the bound: all of them, and nothing is left.
    let r = asked_of(
        &["runs", "--json", "--limit", "5000"],
        80,
        plugin(most[..5000].to_vec()),
    );
    let end = count(&r);
    assert_eq!((&end["count"], &end["more"]), (&5000.into(), &false.into()));
}

#[test]
fn the_question_carries_the_folder_and_the_time() {
    // Broken, `--under` or `--since` would be dropped, and every run of the
    // computer would be shown as if it had been asked for.
    let r = asked_of(
        &["runs", "-H", "box", "--under", "/srv/work", "--since", "2h"],
        80,
        plugin(vec![a_run(0)]),
    );
    assert_eq!(r.code, 0);
    assert_eq!(
        r.asked[1],
        RunsRequest::Runs {
            under: Some("/srv/work".into()),
            since_ms: Some(NOW - 2 * 3_600_000),
            after: None,
            limit: 201,
        }
    );
    // An exact time goes to the plugin as it is: what an earlier answer
    // gave as `as_of_ms` finds everything that changed since.
    let r = asked_of(
        &["runs", "--since-ms", "1766748600000", "--json"],
        80,
        plugin(vec![a_run(0), a_run(1)]),
    );
    assert!(matches!(
        r.asked[1],
        RunsRequest::Runs {
            since_ms: Some(1_766_748_600_000),
            ..
        }
    ));
    let l = lines(&r.out);
    assert_eq!(l.last().unwrap()["count"], 1, "at that time or later");
    // Nothing there: exit 1 and a sentence, no table.
    let r = asked_of(
        &["runs", "-H", "box", "--under", "/srv/wor"],
        80,
        plugin(vec![a_run(0)]),
    );
    assert_eq!((r.code, r.out.as_str()), (1, ""));
    assert!(r.err.contains("No agent runs were found."), "{}", r.err);
}

#[test]
fn a_hostile_plugin_ends_the_question_and_prints_nothing_harmful() {
    // Broken, an answer nobody should trust would hang the command, fill
    // its memory, move the cursor of the person's terminal, or hand a
    // program a command line that is not one.
    let odd = |what: &str, r: Ran| {
        assert_eq!(r.code, exit_code::TRANSPORT, "{what}: {}", r.err);
        let l = lines(&r.out);
        assert_eq!(l[0]["state"], "not-reachable", "{what}");
        assert!(l.iter().all(|v| v["type"] != "run"), "{what}");
    };
    let answer = |second: Vec<u8>| {
        move |m: &RunsRequest| {
            vec![match m {
                RunsRequest::Hello { .. } => hello(),
                _ => second.clone(),
            }]
        }
    };
    let cmd = &["runs", "--json"][..];
    for (what, bytes) in [
        ("not JSON", b"\xff\xfe{".to_vec()),
        ("nothing", Vec::new()),
        (
            "wrong types",
            br#"{"type":"runs","runs":{"id":1},"as_of_ms":"x"}"#.to_vec(),
        ),
        (
            "negative time",
            br#"{"type":"runs","runs":[],"as_of_ms":-1}"#.to_vec(),
        ),
        ("another answer", hello()),
        (
            "more runs than a page holds",
            page(
                (0..=runs_schema::MAX_RUNS as u64)
                    .map(|n| Run {
                        session_ids: vec![],
                        resume: None,
                        ..a_run(n)
                    })
                    .collect(),
                None,
            ),
        ),
        ("a long next", page(vec![a_run(0)], Some(&"n".repeat(2000)))),
        ("an oversized message", {
            let mut r = a_run(0);
            r.title = "t".repeat(runs_schema::MAX_MESSAGE);
            page(vec![r], None)
        }),
        ("deep nesting", "[".repeat(60_000).into_bytes()),
    ] {
        odd(what, asked_of(cmd, 80, answer(bytes)));
    }
    // The same page for ever, and empty pages for ever.
    let r = asked_of(cmd, 80, answer(page(vec![a_run(0)], Some("again"))));
    assert_eq!(r.asked.len(), 3, "{:?}", r.asked);
    odd("the same page for ever", r);
    let r = asked_of(cmd, 80, answer(page(vec![], Some("again"))));
    assert_eq!(r.asked.len(), 2);
    odd("empty pages for ever", r);
    // New runs for ever: ends at the limit.
    let mut n = 0;
    let r = asked_of(cmd, 80, move |m| {
        vec![match m {
            RunsRequest::Hello { .. } => hello(),
            _ => {
                n += 1;
                page(vec![a_run(n)], Some("more"))
            }
        }]
    });
    assert_eq!(r.code, 0);
    assert_eq!(lines(&r.out).last().unwrap()["count"], 200);
    // No answer at all, and a plugin that says it cannot.
    odd("silence", asked_of(cmd, 80, |_| Vec::new()));
    let r = asked_of(cmd, 80, |m| {
        vec![match m {
            RunsRequest::Hello { .. } => hello(),
            _ => RunsReply::Result {
                op: "runs".into(),
                ok: false,
                message: "No \x1b[31mrecord\u{202e} here.".into(),
            }
            .encode(),
        }]
    });
    assert!(!r.out.contains('\x1b') && !r.out.contains('\u{202e}'));
    odd("a refusal of its own", r);

    // Runs that are not valid are left out and counted; the others stay.
    let bad = |f: fn(&mut Run)| {
        let mut r = a_run(1);
        f(&mut r);
        r
    };
    let runs = vec![
        a_run(0),
        bad(|r| r.id = String::new()),
        bad(|r| r.id = "../x".into()),
        bad(|r| r.cwd = "work".into()),
        bad(|r| r.title = "a\x1b]0;x\x07".into()),
        bad(|r| r.agent = "x".repeat(65)),
        bad(|r| r.session_ids = vec!["s".into(); 17]),
        bad(|r| r.started_ms = i64::MAX as u64),
        bad(|r| r.ended_ms = Some(u64::MAX)),
        bad(|r| r.resume = Some(vec![])),
        bad(|r| r.resume = Some(vec!["/tmp/claude".into()])),
        bad(|r| r.resume = Some(vec!["-c".into()])),
        bad(|r| r.resume = Some(vec!["claude".into(), "a\nb".into()])),
    ];
    let n = runs.len() - 1;
    let r = asked_of(cmd, 80, answer(page(runs.clone(), None)));
    assert_eq!(r.code, 0);
    let l = lines(&r.out);
    assert_eq!(l.iter().filter(|v| v["type"] == "run").count(), 1);
    assert_eq!(l.last().unwrap()["left_out"], n);
    let r = asked_of(&["runs"], 80, answer(page(runs, None)));
    assert!(r.err.contains("12 entries"), "{}", r.err);
    // A folder may hold any character: it is cleaned, not refused.
    let odd_folder = bad(|r| r.cwd = "/srv/\x1b[2J\u{202e}x".into());
    for w in [&["runs"][..], &["runs", "--json"]] {
        let r = asked_of(w, 80, answer(page(vec![odd_folder.clone()], None)));
        assert_eq!(r.code, 0);
        assert!(r.out.contains("/srv/[2Jx"), "{}", r.out);
        assert!(!r.out.contains(['\x1b', '\u{202e}']), "{}", r.out);
    }
    // An end before the start does not stop anything.
    let wild = bad(|r| r.ended_ms = Some(0));
    let r = asked_of(&["runs"], 80, answer(page(vec![wild], None)));
    assert_eq!(r.code, 0);
}

#[test]
fn a_damaged_answer_never_panics() {
    // Broken, one changed or missing byte of an answer could end the
    // command with a crash instead of a sentence.
    let good = page(vec![a_run(0)], None);
    for i in 0..good.len() {
        for change in [b'"', b'0', b'\\', 0x00, 0xff] {
            let mut b = good.clone();
            b[i] = change;
            let short = good[..i].to_vec();
            for bytes in [b, short] {
                let r = asked_of(&["runs", "--json"], 80, move |m| {
                    vec![match m {
                        RunsRequest::Hello { .. } => hello(),
                        _ => bytes.clone(),
                    }]
                });
                assert!(matches!(r.code, 0 | 1 | 6), "{i}: {}", r.code);
                lines(&r.out);
            }
        }
    }
}

#[test]
fn the_table_fits_its_width_and_keeps_the_end_of_a_folder() {
    // Broken, rows would wrap in a narrow window, columns would not line up
    // after a wide character, or a cut folder would lose the part that says
    // which one it is.
    let mut deep = a_run(1);
    deep.cwd = format!("/srv/{}/last-part", "long-name/".repeat(12));
    deep.title = "\u{4ee3}\u{7406}".into();
    deep.start_from = StartFrom::Seen;
    deep.end_known = false;
    let mut live = a_run(2);
    live.state = RunState::Working;
    live.ended_ms = None;
    let runs = [a_run(0), deep.clone(), live];
    let local = LocalTime::fixed(0);

    let wide = table(&runs, &local, NOW, 200);
    let l: Vec<&str> = wide.lines().collect();
    assert_eq!(l.len(), 4);
    assert_eq!(
        l[0].split_whitespace().collect::<Vec<_>>(),
        ["AGENT", "STATE", "START", "LENGTH", "FOLDER"]
    );
    assert!(l[1].starts_with("Claude Code  ended    11:00"), "{}", l[1]);
    assert!(l[1].contains("30m"), "{}", l[1]);
    assert!(l[2].contains("~11:00"), "{}", l[2]);
    assert!(l[2].contains('+') && l[2].ends_with(&deep.cwd), "{}", l[2]);
    assert!(l[3].contains("working") && l[3].contains("1h"), "{}", l[3]);
    // The folders start in the same cell.
    let at = |s: &str| width_of(&s[..s.find("/srv/").unwrap()]);
    assert_eq!(at(l[1]), at(l[2]));
    assert_eq!(at(l[1]), at(l[3]));

    let narrow = table(&runs, &local, NOW, 70);
    for l in narrow.lines() {
        assert!(width_of(l) <= 70, "{} cells: {l}", width_of(l));
    }
    let l = narrow.lines().nth(2).unwrap();
    assert!(l.contains('\u{2026}') && l.ends_with("last-part"), "{l}");
    // `fit` never gives more cells than asked, whatever the characters.
    for w in 1..8 {
        assert_eq!(
            width_of(&fit("\u{4ee3}\u{7406}\u{4ee3}\u{7406}\u{4ee3}", w)),
            w
        );
    }

    let r = asked_of(&["list"], 80, plugin(vec![]));
    let l: Vec<&str> = r.out.lines().collect();
    assert_eq!(l[0], "AGENT        NAME    STARTED WITH");
    assert_eq!(l[2], "Antigravity  agy     agy");
}

#[test]
fn usage_and_help_name_every_command_and_option() {
    // Broken, a command, an option or a mark of the table would be missing
    // from the help a person reads.
    let u = usage();
    for w in [
        "agents runs",
        "agents list",
        "--under DIR",
        "--since WHEN",
        "--since-ms N",
        "--limit N",
        "-H HOST",
        "--json",
        "keep_runs_days",
        "Exit status",
        "~",
        "+",
    ] {
        assert!(u.contains(w), "{w}");
    }
    assert!(!u.contains('\t'));
    assert!(u.lines().all(|l| l.chars().count() <= 90), "{u}");
    // `--help` anywhere gives it, as for every command of `ctl`.
    let h = super::super::help(&os(&["agents", "runs", "--help"])).unwrap();
    assert_eq!(h, format!("{u}\n"));
}
