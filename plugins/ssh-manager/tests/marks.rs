//! The marks against the in-memory host: command marks only where the
//! person switched them on (host or group), `ssh -G` before a connection
//! that would send them and every setting that makes it plain, the
//! `Match exec` question, profiles, the form that saves marks without a
//! review, the group actions, a failed connection, the row badges and the
//! published host list of the history search.

use std::cell::RefCell;
use std::rc::Rc;

use crabitty_plugin_rpc::api::{Command, Output};
use crabitty_plugin_rpc::hosts::{Profile2, SshMarks, SshOpen};
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_ssh_manager::app::{
    App, BADGE_MARKS, BADGE_SEARCH, MARKS_HELP, SEARCH_HELP, panels,
};
use crabitty_plugin_ssh_manager::fake::FakeHost;
use crabitty_plugin_ssh_manager::host::{MemStore, Store};
use crabitty_plugin_ssh_manager::meta::{HostMeta, MarkMode};
use crabitty_plugin_ssh_manager::ui::{
    Field, FieldKind, FormEvent, ListRow, Placement, Prompt, UiEvent,
};

fn granted() -> Vec<String> {
    [
        "fs.read:~/.ssh/config,~/.ssh/config.d/*,~/.ssh/known_hosts,~/.ssh/*.pub",
        "fs.write:~/.ssh/config.d/x.conf,~/.ssh/config,~/.ssh/known_hosts",
        "process.spawn:ssh,ssh-keygen,ssh-add",
        "pane.open:ssh,wsl",
        "profiles",
        "ui.panel",
        "ui.prompt",
        "ui.notify",
        "ui.status",
    ]
    .map(str::to_owned)
    .to_vec()
}

const CONFIG: &[u8] = b"Host ok\n  HostName ok.example\n  User deploy\n  Port 2222\n  ProxyJump bastion\n\nHost rc\nHost notty\nHost sess\nHost stdin\nHost fork\nHost bad\nHost grp1\nHost grp2\nHost ps\n\nHost db\n  HostName db.example\n  Port 2222\n";

type Runs = Rc<RefCell<Vec<Command>>>;

/// What the fake ssh says for `ssh -G <alias>`: one host per setting that
/// refuses a command at login, one that fails, the rest ordinary.
fn ssh_g(alias: &str) -> Output {
    let ok = |extra: &str, host: &str, user: &str, port: &str| {
        Output {
        code: Some(0),
        stdout: format!(
            "{extra}host {alias}\nhostname {host}\nuser {user}\nport {port}\nrequesttty auto\nsessiontype default\nstdinnull no\nforkafterauthentication no\nproxyjump none\n"
        )
        .into_bytes(),
        stderr: Vec::new(),
        timed_out: false,
    }
    };
    match alias {
        "ok" => ok("proxyjump bastion\n", "ok.example", "deploy", "2222"),
        "rc" => ok("remotecommand tmux new -A\n", "rc.example", "u", "22"),
        "notty" => ok("requesttty false\n", "notty.example", "u", "22"),
        "sess" => ok("sessiontype none\n", "sess.example", "u", "22"),
        "stdin" => ok("stdinnull yes\n", "stdin.example", "u", "22"),
        "fork" => ok("forkafterauthentication yes\n", "fork.example", "u", "22"),
        "bad" => Output {
            code: Some(255),
            stdout: Vec::new(),
            stderr: b"ssh: Could not resolve hostname bad: Name or service not known\n".to_vec(),
            timed_out: false,
        },
        other => ok("", &format!("{other}.example"), "u", "22"),
    }
}

fn setup(config: &[u8]) -> (FakeHost, Runs) {
    let g = granted();
    let refs: Vec<&str> = g.iter().map(String::as_str).collect();
    let mut h = FakeHost::new(&refs);
    h.file("~/.ssh/config", config);
    let runs: Runs = Rc::default();
    let r = runs.clone();
    h.runner = Box::new(move |c: &Command| {
        r.borrow_mut().push(c.clone());
        let args: Vec<&str> = c.args.iter().map(String::as_str).collect();
        Ok(match (c.program.as_str(), args.as_slice()) {
            ("ssh", [.., "-G", "--", alias]) => ssh_g(alias),
            _ => Output {
                code: Some(255),
                ..Output::default()
            },
        })
    });
    (h, runs)
}

fn g_runs(runs: &Runs) -> Vec<String> {
    runs.borrow()
        .iter()
        .filter(|c| c.args.iter().any(|a| a == "-G"))
        .map(|c| c.args.last().cloned().unwrap_or_default())
        .collect()
}

fn app() -> App<MemStore> {
    App::new(&granted(), MemStore::default())
}

fn host<'a>(a: &'a mut App<MemStore>, alias: &str) -> &'a mut HostMeta {
    a.meta.hosts.entry(alias.into()).or_default()
}

fn opened(h: &FakeHost) -> SshOpen {
    h.last_call::<(SshOpen,)>("terminal3.open-ssh")
        .unwrap_or_else(|| panic!("no open-ssh in {:?}", h.call_names()))
        .0
}

fn connect(a: &mut App<MemStore>, h: &mut FakeHost, alias: &str) -> SshOpen {
    a.run_action(h, "connect", Some(alias), None).unwrap();
    opened(h)
}

fn last_prompt(h: &FakeHost) -> (u64, Prompt) {
    let (_, args) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == "ui.open-prompt")
        .expect("a prompt");
    let (_, p): (Option<u64>, Prompt) = Value::from_bytes(args).unwrap();
    (h.next_id - 1, p)
}

fn form(h: &FakeHost) -> Vec<Field> {
    let (_, a) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == "ui.show-form-panel")
        .expect("a form panel");
    let mut r = crabitty_plugin_rpc::value::Reader::new(a);
    let _ = String::decode(&mut r).unwrap();
    let _ = Option::<u64>::decode(&mut r).unwrap();
    let _ = String::decode(&mut r).unwrap();
    Vec::<Field>::decode(&mut r).unwrap()
}

fn rows(h: &FakeHost) -> Vec<ListRow> {
    let (_, a) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == "ui.show-list-panel")
        .expect("a list panel");
    let mut r = crabitty_plugin_rpc::value::Reader::new(a);
    let _ = String::decode(&mut r).unwrap();
    let _ = Option::<u64>::decode(&mut r).unwrap();
    let _ = String::decode(&mut r).unwrap();
    Vec::<ListRow>::decode(&mut r).unwrap()
}

fn submit(fields: &[(&str, &str)]) -> UiEvent {
    UiEvent::Submitted(FormEvent {
        panel: panels::EDIT.into(),
        button: "save".into(),
        values: fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    })
}

/// The published list as text.
fn published(a: &App<MemStore>) -> String {
    String::from_utf8(
        a.store
            .load("shared/search-hosts")
            .expect("the published list"),
    )
    .unwrap()
}

/// The `marked` field of `alias` in the published list.
fn marked(a: &App<MemStore>, alias: &str) -> Option<String> {
    published(a)
        .lines()
        .skip(1)
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .find(|f| f[0] == alias)
        .map(|f| f[4].to_owned())
}

/// Broken, this shows command marks sent to a host nobody switched them
/// on for, or `ssh -G` run (and its `Match exec` lines with it) for a
/// connection that sends nothing.
#[test]
fn marks_are_off_by_default_and_need_no_ssh_g() {
    let (mut h, runs) = setup(CONFIG);
    let mut a = app();
    a.activate(&mut h).unwrap();
    for alias in ["ok", "rc", "db"] {
        let o = connect(&mut a, &mut h, alias);
        assert_eq!(o.launch.marks, SshMarks::Plain, "{alias}");
        assert_eq!(o.launch.target, None);
    }
    assert!(g_runs(&runs).is_empty(), "{:?}", g_runs(&runs));
    let (profiles,): (Vec<Profile2>,) = h.last_call("profiles2.set-profiles").unwrap();
    assert!(
        profiles
            .iter()
            .all(|p| p.ssh.as_ref().is_some_and(|s| s.marks == SshMarks::Plain))
    );
}

/// Broken, this shows command marks sent beside a `RemoteCommand`, with
/// `RequestTTY no`, to a session type other than the default, with
/// `StdinNull` or `ForkAfterAuthentication`, or after `ssh -G` failed;
/// or a host that allows them connected plainly, or the facts ssh gave
/// (target, jump hosts) lost on the way.
#[test]
fn each_setting_that_refuses_a_command_connects_plainly() {
    let (mut h, runs) = setup(CONFIG);
    let mut a = app();
    for alias in ["ok", "rc", "notty", "sess", "stdin", "fork", "bad"] {
        host(&mut a, alias).marks = Some(MarkMode::On);
    }
    a.activate(&mut h).unwrap();
    let o = connect(&mut a, &mut h, "ok");
    assert_eq!(o.launch.marks, SshMarks::Posix);
    assert_eq!(o.launch.target.as_deref(), Some("deploy@ok.example:2222"));
    assert_eq!(o.launch.jump.as_deref(), Some("bastion"));
    assert_eq!(o.launch.group, None);
    for alias in ["rc", "notty", "sess", "stdin", "fork"] {
        let o = connect(&mut a, &mut h, alias);
        assert_eq!(o.launch.marks, SshMarks::Plain, "{alias}");
        assert_eq!(
            o.launch.target.as_deref(),
            Some(format!("u@{alias}.example:22").as_str()),
            "the facts still go with a plain connection"
        );
        assert!(
            a.messages
                .last()
                .is_some_and(|m| m.contains(alias) && m.contains("without command marks")),
            "{:?}",
            a.messages.last()
        );
    }
    let o = connect(&mut a, &mut h, "bad");
    assert_eq!(o.launch.marks, SshMarks::Plain);
    assert_eq!(o.launch.target, None);
    // Every connection asked ssh -G afresh, the plain ones too.
    let asked = g_runs(&runs);
    for alias in ["ok", "rc", "notty", "sess", "stdin", "fork", "bad"] {
        assert!(
            asked.iter().filter(|a| *a == alias).count() >= 2,
            "{alias}: {asked:?}"
        );
    }
}

/// Broken, this shows the Windows form not sent to a host set to it, a
/// group's command marks not honoured, a host's own Off overridden by its
/// group, or the group name not passed with the connection.
#[test]
fn powershell_and_the_group_mark() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "ps").marks = Some(MarkMode::PowerShell);
    host(&mut a, "grp1").group = "Clients".into();
    host(&mut a, "grp2").group = "Clients".into();
    host(&mut a, "grp2").marks = Some(MarkMode::Off);
    a.activate(&mut h).unwrap();
    assert_eq!(
        connect(&mut a, &mut h, "ps").launch.marks,
        SshMarks::PowerShell
    );
    let o = connect(&mut a, &mut h, "grp1");
    assert_eq!(o.launch.marks, SshMarks::Plain, "the group has no mark yet");
    assert_eq!(o.launch.group.as_deref(), Some("Clients"));
    a.run_action(&mut h, "marks-group", Some("Clients"), None)
        .unwrap();
    assert_eq!(
        connect(&mut a, &mut h, "grp1").launch.marks,
        SshMarks::Posix
    );
    assert_eq!(
        connect(&mut a, &mut h, "grp2").launch.marks,
        SshMarks::Plain
    );
    // "auto" is as the group says.
    host(&mut a, "grp2").marks = Some(MarkMode::Auto);
    assert_eq!(
        connect(&mut a, &mut h, "grp2").launch.marks,
        SshMarks::Posix
    );
}

/// Broken, this shows `ssh -G` (and so the configuration's `Match exec`
/// commands) run for a marked connection without asking, a declined
/// question sending marks anyway, or an accepted one not checking first.
#[test]
fn match_exec_is_asked_about_before_a_marked_connection() {
    let mut cfg = b"Match exec \"test -f /tmp/vpn\"\n  User v\n".to_vec();
    cfg.extend_from_slice(CONFIG);
    let (mut h, runs) = setup(&cfg);
    let mut a = app();
    host(&mut a, "ok").marks = Some(MarkMode::On);
    a.activate(&mut h).unwrap();
    // The profile does not ask (it is published at every reload): plain.
    let (profiles,): (Vec<Profile2>,) = h.last_call("profiles2.set-profiles").unwrap();
    let ok = profiles.iter().find(|p| p.name == "ok").unwrap();
    assert_eq!(ok.ssh.as_ref().unwrap().marks, SshMarks::Plain);
    assert!(g_runs(&runs).is_empty());
    a.run_action(&mut h, "connect", Some("ok"), Some(4))
        .unwrap();
    let (id, p) = last_prompt(&h);
    let Prompt::Confirm(c) = p else {
        panic!("a question")
    };
    assert!(c.detail.contains("without command marks"), "{c:?}");
    assert!(h.last_call::<(SshOpen,)>("terminal3.open-ssh").is_none());
    a.on_ui(&mut h, UiEvent::Confirmed(id, false)).unwrap();
    let o = opened(&h);
    assert_eq!(o.launch.marks, SshMarks::Plain);
    assert_eq!(o.window, Some(4));
    assert!(g_runs(&runs).is_empty(), "declined: nothing ran");
    a.run_action(&mut h, "connect", Some("ok"), None).unwrap();
    let (id, _) = last_prompt(&h);
    a.on_ui(&mut h, UiEvent::Confirmed(id, true)).unwrap();
    assert_eq!(g_runs(&runs), ["ok"]);
    assert_eq!(opened(&h).launch.marks, SshMarks::Posix);
    // Dismissed: no connection at all.
    let before = h.calls.len();
    a.run_action(&mut h, "connect", Some("ok"), None).unwrap();
    let (id, _) = last_prompt(&h);
    a.on_ui(&mut h, UiEvent::Cancelled(id)).unwrap();
    assert!(
        !h.calls[before..]
            .iter()
            .any(|(n, _)| n == "terminal3.open-ssh")
    );
}

/// Broken, this shows a contributed profile of a marked host opened
/// without its marks, one with a setting that refuses a command opened
/// with them, `ssh -G` run for unmarked hosts, or an old answer kept past
/// a reload.
#[test]
fn profiles_carry_the_marks_ssh_g_allows() {
    let (mut h, runs) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "ok").marks = Some(MarkMode::On);
    host(&mut a, "rc").marks = Some(MarkMode::On);
    a.activate(&mut h).unwrap();
    let (profiles,): (Vec<Profile2>,) = h.last_call("profiles2.set-profiles").unwrap();
    let get = |n: &str| profiles.iter().find(|p| p.name == n).unwrap().clone();
    let ok = get("ok").ssh.unwrap();
    assert_eq!(ok.marks, SshMarks::Posix);
    assert_eq!(ok.target.as_deref(), Some("deploy@ok.example:2222"));
    assert_eq!(get("rc").ssh.unwrap().marks, SshMarks::Plain);
    assert_eq!(get("db").ssh.unwrap().marks, SshMarks::Plain);
    let mut asked = g_runs(&runs);
    asked.sort();
    assert_eq!(asked, ["ok", "rc"]);
    // A save of hosts.meta republishes without asking again; a reload asks
    // again.
    a.run_action(&mut h, "search-group", Some("Nobody"), None)
        .unwrap();
    assert_eq!(g_runs(&runs).len(), 2);
    a.run_action(&mut h, "reload", None, None).unwrap();
    assert_eq!(g_runs(&runs).len(), 4);
}

/// Broken, this shows a mark that waits for the review of `ssh_config`
/// changes (or is lost when that review is cancelled), a change to the
/// person's SSH config made for a mark, or the group toggles not shown or
/// not saved.
#[test]
fn saving_a_mark_writes_meta_and_no_ssh_config_diff() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "db").group = "Data".into();
    a.activate(&mut h).unwrap();
    a.show_form(&mut h, Some("db"), None).unwrap();
    let f = form(&h);
    let field = |id: &str| f.iter().find(|x| x.id == id).cloned();
    let search = field("search").unwrap();
    assert_eq!(search.label, "Include in history search");
    assert_eq!(search.help.as_deref(), Some(SEARCH_HELP));
    assert_eq!(
        (search.kind, search.value.as_str()),
        (FieldKind::Toggle, "false")
    );
    let marks = field("marks").unwrap();
    assert_eq!(marks.label, "Command marks");
    assert_eq!(marks.help.as_deref(), Some(MARKS_HELP));
    assert_eq!(marks.value, "auto");
    let FieldKind::Choice(choices) = marks.kind else {
        panic!("a choice")
    };
    let labels: Vec<&str> = choices.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(
        labels,
        ["As the group", "On", "Off", "Windows (PowerShell)"]
    );
    assert_eq!(
        field("search_group").unwrap().label,
        "Include every host in group Data in history search"
    );
    assert_eq!(
        field("marks_group").unwrap().label,
        "Send command marks to every host in group Data"
    );
    // The marks sit right after the group.
    let ids: Vec<&str> = f.iter().map(|x| x.id.as_str()).collect();
    let at = ids.iter().position(|i| *i == "group").unwrap();
    assert_eq!(
        ids[at..at + 5],
        ["group", "search", "search_group", "marks", "marks_group"]
    );

    // Only marks change: saved at once, no review, the file untouched.
    a.on_ui(
        &mut h,
        submit(&[
            ("alias", "db"),
            ("hostname", "db.example"),
            ("port", "2222"),
            ("group", "Data"),
            ("search", "true"),
            ("marks", "on"),
            ("search_group", "false"),
            ("marks_group", "true"),
        ]),
    )
    .unwrap();
    assert_eq!(h.files["~/.ssh/config"], CONFIG);
    assert!(!h.accesses.iter().any(|(k, _)| k == "replace"));
    assert!(a.pending.is_none(), "no review");
    let saved = String::from_utf8(a.store.load("hosts.meta").unwrap()).unwrap();
    assert!(saved.contains("db\tsearch\t1\n"), "{saved}");
    assert!(saved.contains("db\tmarks\ton\n"), "{saved}");
    assert!(saved.contains("!group\tData\tmarks\n"), "{saved}");
    assert!(!saved.contains("!group\tData\tsearch"), "{saved}");
    assert_eq!(marked(&a, "db").as_deref(), Some("1"));

    // A change to the SSH config and a mark together: the mark is saved
    // now, the config waits for the review; cancelling it keeps the mark.
    a.show_form(&mut h, Some("db"), None).unwrap();
    a.on_ui(
        &mut h,
        submit(&[
            ("alias", "db"),
            ("hostname", "db2.example"),
            ("port", "2222"),
            ("group", "Data"),
            ("search", "false"),
            ("marks", "off"),
        ]),
    )
    .unwrap();
    assert!(
        a.pending.is_some(),
        "the config change waits for the review"
    );
    assert_eq!(a.meta.hosts["db"].marks, Some(MarkMode::Off));
    assert!(!a.meta.hosts["db"].search);
    assert_eq!(marked(&a, "db").as_deref(), Some("0"));
    a.on_ui(
        &mut h,
        UiEvent::Button(panels::DIFF.into(), "cancel".into()),
    )
    .unwrap();
    assert_eq!(h.files["~/.ssh/config"], CONFIG);
    assert_eq!(a.meta.hosts["db"].marks, Some(MarkMode::Off));
    // Applying the change later keeps the marks that hold then.
    a.show_form(&mut h, Some("db"), None).unwrap();
    a.on_ui(
        &mut h,
        submit(&[
            ("alias", "db"),
            ("hostname", "db2.example"),
            ("port", "2222"),
            ("group", "Data"),
            ("marks", "powershell"),
        ]),
    )
    .unwrap();
    host(&mut a, "db").marks = Some(MarkMode::AutoOff);
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    assert!(String::from_utf8_lossy(&h.files["~/.ssh/config"]).contains("db2.example"));
    assert_eq!(a.meta.hosts["db"].marks, Some(MarkMode::AutoOff));
    // "Off" on a host that is auto-off stays auto-off; "As the group"
    // clears it.
    a.show_form(&mut h, Some("db"), None).unwrap();
    assert_eq!(
        form(&h).iter().find(|x| x.id == "marks").unwrap().value,
        "off"
    );
    let same = [
        ("alias", "db"),
        ("hostname", "db2.example"),
        ("port", "2222"),
        ("group", "Data"),
    ];
    let with = |m: &'static str| {
        let mut v = same.to_vec();
        v.push(("marks", m));
        submit(&v)
    };
    a.on_ui(&mut h, with("off")).unwrap();
    assert_eq!(a.meta.hosts["db"].marks, Some(MarkMode::AutoOff));
    a.show_form(&mut h, Some("db"), None).unwrap();
    a.on_ui(&mut h, with("auto")).unwrap();
    assert_eq!(a.meta.hosts["db"].marks, None);
    // A value the form never offers is refused.
    a.show_form(&mut h, Some("db"), None).unwrap();
    a.on_ui(&mut h, with("always")).unwrap();
    assert!(
        form(&h)
            .iter()
            .find(|x| x.id == "marks")
            .unwrap()
            .error
            .is_some()
    );
}

/// Broken, this shows the published host list missing after a reload,
/// stale after a save of `hosts.meta`, missing a host that is not marked,
/// or a marked host written as unmarked.
#[test]
fn the_list_is_republished_on_reload_and_meta_save() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "grp1").group = "Clients".into();
    host(&mut a, "grp2").group = "Clients".into();
    host(&mut a, "grp2").tags = vec!["eu".into()];
    host(&mut a, "grp2").env = "prod".into();
    host(&mut a, "ps").search = true;
    // Nothing is written before the configuration was read.
    assert!(a.store.load("shared/search-hosts").is_none());
    a.activate(&mut h).unwrap();
    let text = published(&a);
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some(format!("{}-search-hosts 1", crabitty_brand::DIR_NAME).as_str())
    );
    // Every host, the marked one first.
    let aliases: Vec<&str> = lines.map(|l| l.split('\t').next().unwrap()).collect();
    assert_eq!(
        aliases,
        [
            "ps", "ok", "rc", "notty", "sess", "stdin", "fork", "bad", "grp1", "grp2", "db"
        ]
    );
    assert!(text.contains("ok\t\t\t\t0\tok,ok.example\t\n"), "{text}");
    assert!(
        text.contains("grp2\tClients\tprod\teu\t0\tgrp2\t\n"),
        "{text}"
    );
    // A meta save (the group action) republishes at once.
    a.run_action(&mut h, "search-group", Some("Clients"), None)
        .unwrap();
    assert_eq!(marked(&a, "grp1").as_deref(), Some("1"));
    assert_eq!(marked(&a, "grp2").as_deref(), Some("1"));
    assert_eq!(marked(&a, "db").as_deref(), Some("0"));
    // A reload republishes with the configuration as it is now.
    h.file("~/.ssh/config", &[CONFIG, b"Host added\n"].concat());
    a.run_action(&mut h, "reload", None, None).unwrap();
    assert_eq!(marked(&a, "added").as_deref(), Some("0"));
    // Nothing marked is still a list.
    let (mut h2, _) = setup(b"");
    let mut b = app();
    b.activate(&mut h2).unwrap();
    assert_eq!(
        published(&b),
        format!("{}-search-hosts 1\n", crabitty_brand::DIR_NAME)
    );
}

/// Broken, this shows a group action that marks without saying which
/// group, switches a marked group off without asking, or leaves the mark
/// unsaved.
#[test]
fn group_actions_pick_set_and_ask_before_switching_off() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "grp1").group = "Clients".into();
    host(&mut a, "db").group = "Data".into();
    a.activate(&mut h).unwrap();
    // Without a group: a pick of the groups in use.
    a.run_action(&mut h, "marks-group", None, Some(2)).unwrap();
    let (id, p) = last_prompt(&h);
    let Prompt::Pick(items) = p else {
        panic!("a pick")
    };
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["Clients", "Data"]);
    a.on_ui(&mut h, UiEvent::Picked(id, "Clients".into()))
        .unwrap();
    assert!(a.meta.groups["Clients"].marks);
    assert!(
        String::from_utf8(a.store.load("hosts.meta").unwrap())
            .unwrap()
            .contains("!group\tClients\tmarks\n")
    );
    let (title, body, _): (String, String, crabitty_plugin_ssh_manager::ui::Urgency) =
        h.last_call("ui.notify").unwrap();
    assert_eq!(title, "Command marks");
    assert!(body.contains("every host in group Clients"), "{body}");
    // Again on the same group: asked, and only a yes switches it off.
    a.run_action(&mut h, "marks-group", Some("Clients"), None)
        .unwrap();
    let (id, p) = last_prompt(&h);
    assert!(
        matches!(p, Prompt::Confirm(ref c) if c.title == "Stop sending command marks to group Clients?")
    );
    a.on_ui(&mut h, UiEvent::Confirmed(id, false)).unwrap();
    assert!(a.meta.groups["Clients"].marks);
    a.run_action(&mut h, "marks-group", Some("Clients"), None)
        .unwrap();
    let (id, _) = last_prompt(&h);
    a.on_ui(&mut h, UiEvent::Confirmed(id, true)).unwrap();
    assert!(!a.meta.groups.contains_key("Clients"));
    // The search mark, the same way.
    a.run_action(&mut h, "search-group", Some(" Data "), None)
        .unwrap();
    assert!(a.meta.groups["Data"].search);
    a.run_action(&mut h, "search-group", Some("Data"), None)
        .unwrap();
    let (_, p) = last_prompt(&h);
    assert!(
        matches!(p, Prompt::Confirm(ref c) if c.title == "Take group Data out of history search?")
    );
    // An empty name is refused; no groups at all says what to do.
    assert!(
        a.run_action(&mut h, "search-group", Some("  "), None)
            .is_err()
    );
    let (mut h2, _) = setup(CONFIG);
    let mut b = app();
    b.activate(&mut h2).unwrap();
    assert!(
        b.run_action(&mut h2, "search-group", None, None)
            .unwrap_err()
            .contains("No host has a group yet")
    );
}

/// Broken, this shows a host whose marks failed through its group still
/// sent them, a host set to On changed behind the person's back, the
/// person told more than once, or a pane's report about an unknown alias
/// written into `hosts.meta`.
#[test]
fn failed_marks_turn_a_group_host_off_and_tell_an_explicit_one_once() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "grp1").group = "Clients".into();
    host(&mut a, "ok").marks = Some(MarkMode::On);
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "marks-group", Some("Clients"), None)
        .unwrap();
    assert_eq!(
        connect(&mut a, &mut h, "grp1").launch.marks,
        SshMarks::Posix
    );
    let pane = h.next_id - 1;
    a.on_ssh_marks_failed(&mut h, pane, "grp1");
    assert_eq!(a.meta.hosts["grp1"].marks, Some(MarkMode::AutoOff));
    assert!(
        String::from_utf8(a.store.load("hosts.meta").unwrap())
            .unwrap()
            .contains("grp1\tmarks\tauto-off\n")
    );
    assert_eq!(
        connect(&mut a, &mut h, "grp1").launch.marks,
        SshMarks::Plain
    );
    // Explicit On stays, and the person is told once.
    let notes = |h: &FakeHost| h.call_names().iter().filter(|n| *n == "ui.notify").count();
    let before = notes(&h);
    a.on_ssh_marks_failed(&mut h, 9, "ok");
    a.on_ssh_marks_failed(&mut h, 10, "ok");
    assert_eq!(a.meta.hosts["ok"].marks, Some(MarkMode::On));
    assert_eq!(notes(&h), before + 1);
    let (_, body, _): (String, String, crabitty_plugin_ssh_manager::ui::Urgency) =
        h.last_call("ui.notify").unwrap();
    assert_eq!(
        body,
        "Command marks did not work on ok. Set Command marks to Off for it to connect without them."
    );
    // A host without marks, an unknown alias and a hostile one: nothing.
    let saved = a.meta.clone();
    a.on_ssh_marks_failed(&mut h, 11, "db");
    a.on_ssh_marks_failed(&mut h, 12, "not-configured");
    a.on_ssh_marks_failed(&mut h, 13, "-oProxyCommand=x");
    assert_eq!(a.meta, saved);
}

/// Broken, this shows a host in the history search or with command marks
/// that the list does not show as such, or a badge on a host without the
/// mark.
#[test]
fn rows_carry_the_mark_badges() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    host(&mut a, "ok").search = true;
    host(&mut a, "ok").marks = Some(MarkMode::On);
    host(&mut a, "ok").env = "prod".into();
    host(&mut a, "grp1").group = "Clients".into();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "search-group", Some("Clients"), None)
        .unwrap();
    a.run_action(&mut h, "hosts", None, None).unwrap();
    let r = rows(&h);
    let badges = |id: &str| r.iter().find(|x| x.id == id).unwrap().badges.clone();
    assert_eq!(badges("ok"), [BADGE_SEARCH, BADGE_MARKS, "prod"]);
    assert_eq!(badges("grp1"), [BADGE_SEARCH]);
    assert!(badges("db").is_empty());
    assert!(BADGE_SEARCH.chars().count() <= 16 && BADGE_MARKS.chars().count() <= 16);
}

/// Broken, this shows the connection opened somewhere else than asked
/// (the split, the window) when it goes through the host's ssh call.
#[test]
fn placement_and_window_pass_through() {
    let (mut h, _) = setup(CONFIG);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.connect(&mut h, "db", Placement::SplitDown, Some(5))
        .unwrap();
    let o = opened(&h);
    assert_eq!(o.placement, Placement::SplitDown.wire());
    assert_eq!(o.window, Some(5));
}
