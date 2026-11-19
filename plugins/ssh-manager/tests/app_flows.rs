//! The plugin's behaviour against an in-memory host (the broker's grant
//! rule applied, programs scripted): profiles and palette entries, the
//! host list within the panel limits, connecting, the add/edit/delete
//! flows with review, backup, concurrent-modification refusal and
//! `ssh -G` before/after, validation, the host-key flow, keys and the
//! agent, and a host that does not serve UI calls yet.

use std::cell::RefCell;
use std::rc::Rc;

use crabitty_plugin_rpc::api::{Command, Output, WitError};
use crabitty_plugin_rpc::value::Value;
use crabitty_plugin_ssh_manager::app::{App, panels};
use crabitty_plugin_ssh_manager::fake::FakeHost;
use crabitty_plugin_ssh_manager::host::{MemStore, Store};
use crabitty_plugin_ssh_manager::keys::AskpassSeam;
use crabitty_plugin_ssh_manager::ui::{
    self, Button, Entry, Field, FormEvent, ListRow, OpenRequest, Placement, Profile, Prompt,
    RowEvent, UiEvent, limits,
};

/// `~/.ssh/config.d/<dir>.conf`.
fn managed() -> String {
    crabitty_plugin_ssh_manager::app::default_managed_file()
}

fn granted() -> Vec<String> {
    let mut g = vec![
        "fs.read:~/.ssh/config,~/.ssh/config.d/*,~/.ssh/known_hosts,~/.ssh/*.pub".to_owned(),
        format!(
            "fs.write:{},~/.ssh/config,~/.ssh/known_hosts,~/.ssh/id_ed25519_*,~/.ssh/id_ecdsa_sk_*",
            managed()
        ),
    ];
    g.extend(
        [
            "process.spawn:ssh,ssh-keygen,ssh-add",
            "pane.open:ssh",
            "profiles",
            "ui.panel",
            "ui.prompt",
            "ui.notify",
            "ui.status",
        ]
        .map(str::to_owned),
    );
    g
}

type Runs = Rc<RefCell<Vec<Command>>>;

/// A host with a typical configuration and a scripted ssh whose `-G`
/// answers from the fake's current managed file.
fn setup(main: &[u8]) -> (FakeHost, Runs) {
    let g = granted();
    let refs: Vec<&str> = g.iter().map(String::as_str).collect();
    let mut h = FakeHost::new(&refs);
    h.file("~/.ssh/config", main);
    h.dirs.push("~/.ssh/config.d".into());
    let runs: Runs = Rc::default();
    let r = runs.clone();
    h.runner = Box::new(move |c: &Command| {
        r.borrow_mut().push(c.clone());
        Ok(script(c))
    });
    (h, runs)
}

fn script(c: &Command) -> Output {
    let ok = |s: &str| Output {
        code: Some(0),
        stdout: s.as_bytes().to_vec(),
        stderr: Vec::new(),
        timed_out: false,
    };
    let args: Vec<&str> = c.args.iter().map(String::as_str).collect();
    match (c.program.as_str(), args.as_slice()) {
        ("ssh", ["-v", "-G", ..]) => Output {
            stderr: b"debug1: Reading configuration data /home/u/.ssh/config\n".to_vec(),
            ..ok("host localhost\n")
        },
        ("ssh", [.., "-G", "--", alias]) => ok(&format!(
            "host {alias}\nhostname {alias}.resolved\nport 22\nuserknownhostsfile /home/u/.ssh/known_hosts /home/u/.ssh/known_hosts2\n"
        )),
        ("ssh-add", ["-l"]) => {
            ok("256 SHA256:kJZLTDgyyNT5LbQRW7DwF7kbSFWDOFbVymU1a/1A8zY me@laptop (ED25519)\n")
        }
        ("ssh-keygen", ["-l", "-f", f]) => ok(&format!(
            "256 SHA256:kJZLTDgyyNT5LbQRW7DwF7kbSFWDOFbVymU1a/1A8zY {f} (ED25519)\n"
        )),
        ("ssh-keygen", _) => ok(""),
        _ => Output {
            code: Some(255),
            ..ok("")
        },
    }
}

fn app() -> App<MemStore> {
    App::new(&granted(), MemStore::default())
}

fn last<T: Value>(h: &FakeHost, name: &str) -> T {
    h.last_call(name)
        .unwrap_or_else(|| panic!("no {name} call in {:?}", h.call_names()))
}

/// Decodes the last `ui.show-list-panel`.
fn list(h: &FakeHost) -> (String, Vec<ListRow>, Vec<Button>, Vec<Button>) {
    let (_, a) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == "ui.show-list-panel")
        .expect("a list panel");
    let mut r = crabitty_plugin_rpc::value::Reader::new(a);
    let panel = String::decode(&mut r).unwrap();
    let _ = Option::<u64>::decode(&mut r).unwrap();
    let _title = String::decode(&mut r).unwrap();
    let rows = Vec::<ListRow>::decode(&mut r).unwrap();
    let actions = Vec::<Button>::decode(&mut r).unwrap();
    let buttons = Vec::<Button>::decode(&mut r).unwrap();
    r.finish().unwrap();
    (panel, rows, actions, buttons)
}

/// Decodes the last `ui.show-text-panel`: (panel, title, text, buttons).
fn text(h: &FakeHost) -> (String, String, String, Vec<Button>) {
    let (_, a) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == "ui.show-text-panel")
        .expect("a text panel");
    let mut r = crabitty_plugin_rpc::value::Reader::new(a);
    let panel = String::decode(&mut r).unwrap();
    let _ = Option::<u64>::decode(&mut r).unwrap();
    let title = String::decode(&mut r).unwrap();
    let body = String::decode(&mut r).unwrap();
    let buttons = Vec::<Button>::decode(&mut r).unwrap();
    (panel, title, body, buttons)
}

/// Decodes the last `ui.show-form-panel`'s fields.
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

fn submit(panel: &str, button: &str, fields: &[(&str, &str)]) -> UiEvent {
    UiEvent::Submitted(FormEvent {
        panel: panel.into(),
        button: button.into(),
        values: fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    })
}

fn last_prompt(h: &FakeHost) -> (u64, Prompt) {
    let (_, a) = h
        .calls
        .iter()
        .rev()
        .find(|(n, _)| n == "ui.open-prompt")
        .expect("a prompt");
    let (_, p): (Option<u64>, Prompt) = Value::from_bytes(a).unwrap();
    (h.next_id - 1, p)
}

const MAIN: &[u8] = b"# my config\n\nHost web1 web2\n  HostName 10.0.0.1\n  User deploy\n\nHost *.internal\n  ProxyJump bastion\n\nHost db\n  HostName db.example\n  Port 2222\n";

#[test]
fn activation_publishes_profiles_palette_and_status() {
    let (mut h, _) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    let (profiles,): (Vec<Profile>,) = last(&h, "profiles.set-profiles");
    let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["web1", "web2", "db"]);
    assert_eq!(profiles[0].argv, ["ssh", "--", "web1"]);
    let (entries,): (Vec<Entry>,) = last(&h, "palette.set-entries");
    assert_eq!(entries[2].action, "connect");
    assert_eq!(entries[2].argument.as_deref(), Some("db"));
    assert_eq!(entries[2].title, "SSH: Connect to db");
    let (item, _, status): (String, Option<u64>, Option<ui::Status>) = last(&h, "ui.set-status");
    assert_eq!(item, "summary");
    assert_eq!(status.unwrap().text, "SSH 3");
}

#[test]
fn connecting_opens_a_pane_running_the_users_ssh() {
    let (mut h, runs) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "connect", Some("db"), Some(7))
        .unwrap();
    let (req,): (OpenRequest,) = last(&h, "terminal.open");
    assert_eq!(
        req.argv.as_deref(),
        Some(&["ssh".to_owned(), "--".into(), "db".into()][..])
    );
    assert_eq!(req.placement, Placement::NewTab);
    assert_eq!(req.window, Some(7));
    assert!(a.meta.hosts["db"].last_connected.is_some());
    assert!(a.store.load("hosts.meta").is_some());
    // Option injection through an alias is refused before anything runs.
    assert!(
        a.run_action(&mut h, "connect", Some("-oProxyCommand=x"), None)
            .is_err()
    );
    // Split from the list.
    a.on_ui(
        &mut h,
        UiEvent::Row(RowEvent {
            panel: panels::HOSTS.into(),
            row: "web2".into(),
            action: "split".into(),
        }),
    )
    .unwrap();
    let (req,): (OpenRequest,) = last(&h, "terminal.open");
    assert_eq!(req.placement, Placement::SplitRight);
    // Pick prompt: "SSH: Connect to…" without an argument.
    a.run_action(&mut h, "connect", None, None).unwrap();
    let (id, p) = last_prompt(&h);
    let Prompt::Pick(items) = p else {
        panic!("pick")
    };
    assert_eq!(items.len(), 3);
    a.on_ui(&mut h, UiEvent::Picked(id, "web1".into())).unwrap();
    let (req,): (OpenRequest,) = last(&h, "terminal.open");
    assert_eq!(req.argv.unwrap()[2], "web1");
    // The plugin never spawned ssh itself for a connection.
    assert!(runs.borrow().is_empty());
}

/// "Attach sessions" (remote-sessions spec 10.1): a host's sessions are
/// listed through the user's ssh in batch mode, what the host sends is
/// untrusted, and the chosen one opens through the launcher's
/// `attach --window`.
#[test]
fn attach_sessions_lists_a_host_and_opens_the_chosen_session() {
    let launcher = crabitty_brand::BINARY_NAME;
    let mut g = granted();
    g.push(format!("pane.open:ssh,{launcher}"));
    let refs: Vec<&str> = g.iter().map(String::as_str).collect();
    let mut h = FakeHost::new(&refs);
    h.file("~/.ssh/config", MAIN);
    h.dirs.push("~/.ssh/config.d".into());
    let runs: Runs = Rc::default();
    let r = runs.clone();
    h.runner = Box::new(move |c: &Command| {
        r.borrow_mut().push(c.clone());
        let args: Vec<&str> = c.args.iter().map(String::as_str).collect();
        let out = |code: i32, stdout: &str, stderr: &str| Output {
            code: Some(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            timed_out: false,
        };
        Ok(match args.as_slice() {
            [.., "--", "web1", _, "ls", "--json"] => out(
                0,
                "motd line\n{\"v\":1,\"sessions\":[\
                 {\"id\":1,\"name\":\"work\",\"tabs\":2,\"panes\":3,\"clients\":1},\
                 {\"id\":2,\"name\":\"--window\",\"tabs\":1},\
                 {\"id\":3,\"name\":\"a;id\",\"tabs\":1}]}\n",
                "",
            ),
            [.., "--", "db", _, "ls", "--json"] => out(4, "", ""),
            [.., "--", "web2", _, "ls", "--json"] => {
                out(255, "", "deploy@10.0.0.1: Permission denied (publickey).\n")
            }
            _ => script(c),
        })
    });
    let mut a = App::new(&g, MemStore::default());
    a.activate(&mut h).unwrap();
    // A row action of the host list.
    a.show_hosts(&mut h).unwrap();
    let (_, _, actions, _) = list(&h);
    assert!(actions.iter().any(|b| b.id == "attach"), "{actions:?}");

    a.run_action(&mut h, "attach", Some("web1"), Some(3))
        .unwrap();
    let ran = runs.borrow().last().cloned().unwrap();
    assert_eq!(ran.program, "ssh");
    assert_eq!(
        ran.args,
        [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "--",
            "web1",
            launcher,
            "ls",
            "--json"
        ]
    );
    let (id, p) = last_prompt(&h);
    let Prompt::Pick(items) = p else {
        panic!("pick")
    };
    // Names that are no session names (an option, shell syntax) are left
    // out; a new session is always offered.
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["s:work", "new"]);
    assert_eq!(
        items[0].detail.as_deref(),
        Some("2 tabs, 3 panes, 1 attached")
    );
    a.on_ui(&mut h, UiEvent::Picked(id, "s:work".into()))
        .unwrap();
    let (req,): (OpenRequest,) = last(&h, "terminal.open");
    assert_eq!(
        req.argv.unwrap(),
        [launcher, "attach", "-H", "web1", "-t", "work", "--window"]
    );
    assert_eq!(req.placement, Placement::NewTab);
    assert_eq!(req.window, Some(3));
    let opened = h.calls.iter().filter(|(n, _)| n == "terminal.open").count();

    // A pick answer the plugin did not offer opens nothing.
    a.run_action(&mut h, "attach", Some("web1"), None).unwrap();
    let (id, _) = last_prompt(&h);
    assert!(a.on_ui(&mut h, UiEvent::Picked(id, "s:-t".into())).is_err());
    assert_eq!(
        h.calls.iter().filter(|(n, _)| n == "terminal.open").count(),
        opened
    );

    // No daemon there yet: the most recent and a new one, with the reason.
    a.run_action(&mut h, "attach", Some("db"), None).unwrap();
    let (id, Prompt::Pick(items)) = last_prompt(&h) else {
        panic!("pick")
    };
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["recent", "new"]);
    assert!(
        items[1]
            .detail
            .as_deref()
            .unwrap()
            .contains("no session daemon")
    );
    a.on_ui(&mut h, UiEvent::Picked(id, "new".into())).unwrap();
    let (req,): (OpenRequest,) = last(&h, "terminal.open");
    assert_eq!(req.argv.unwrap(), [launcher, "new", "-H", "db", "--window"]);

    // Not listable without a prompt: the classifier's reason.
    a.run_action(&mut h, "attach", Some("web2"), None).unwrap();
    let (_, Prompt::Pick(items)) = last_prompt(&h) else {
        panic!("pick")
    };
    assert!(
        items[0].detail.as_deref().unwrap().contains("refused"),
        "{:?}",
        items[0].detail
    );

    // Option injection through the alias is refused before anything runs;
    // so is a host without the launcher grant.
    let before = runs.borrow().len();
    assert!(
        a.run_action(&mut h, "attach", Some("-oProxyCommand=x"), None)
            .is_err()
    );
    let mut plain = app();
    plain.activate(&mut h).unwrap();
    assert!(
        plain
            .run_action(&mut h, "attach", Some("web1"), None)
            .unwrap_err()
            .contains("not granted")
    );
    assert_eq!(runs.borrow().len(), before);
}

#[test]
fn the_list_stays_within_the_panel_limits() {
    let mut big = Vec::new();
    for i in 0..12_000 {
        big.extend_from_slice(
            format!("Host h{i:05}-{}\n  HostName x\n", "y".repeat(200)).as_bytes(),
        );
    }
    let (mut h, _) = setup(&big);
    let mut a = app();
    a.activate(&mut h).unwrap();
    for i in 0..20 {
        let m = a
            .meta
            .hosts
            .entry(format!("h{i:05}-{}", "y".repeat(200)))
            .or_default();
        m.tags = (0..10).map(|t| format!("tag-number-{t}-long")).collect();
        m.env = "prod".into();
    }
    a.show_hosts(&mut h).unwrap();
    let (panel, rows, actions, buttons) = list(&h);
    assert_eq!(panel, "hosts");
    assert!(rows.len() <= limits::ROWS);
    let ids: std::collections::BTreeSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), rows.len(), "unique ids");
    for r in &rows {
        assert!(r.id.len() <= limits::ID);
        assert!(r.title.chars().count() <= limits::ROW_TITLE);
        assert!(
            r.detail
                .as_ref()
                .is_none_or(|d| d.chars().count() <= limits::ROW_DETAIL)
        );
        assert!(
            r.group
                .as_ref()
                .is_none_or(|g| g.chars().count() <= limits::GROUP)
        );
        assert!(r.badges.len() <= limits::BADGES);
        assert!(r.badges.iter().all(|b| b.chars().count() <= limits::BADGE));
    }
    assert!(rows.iter().any(|r| r.id == "!more"));
    assert!(actions.len() <= limits::BUTTONS && buttons.len() <= limits::BUTTONS);
    // Profiles and palette entries are capped too.
    let (profiles,): (Vec<Profile>,) = last(&h, "profiles.set-profiles");
    assert!(
        profiles.is_empty(),
        "aliases over 64 characters get no profile"
    );
    let (entries,): (Vec<Entry>,) = last(&h, "palette.set-entries");
    assert_eq!(entries.len(), 0, "arguments over 200 bytes get no entry");
    // Filtering.
    a.filter = "h00007".into();
    a.show_hosts(&mut h).unwrap();
    let (_, rows, _, _) = list(&h);
    assert_eq!(rows.iter().filter(|r| !r.id.starts_with('!')).count(), 1);
}

#[test]
fn adding_a_host_reviews_backs_up_writes_and_compares() {
    let (mut h, runs) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "add-host", None, None).unwrap();
    assert_eq!(form(&h).len(), 12);
    a.on_ui(
        &mut h,
        submit(
            panels::EDIT,
            "save",
            &[
                ("alias", "new-box"),
                ("hostname", "192.0.2.7"),
                ("user", "me"),
                ("port", "2200"),
                ("identity", "~/.ssh/id_ed25519_new"),
                ("identities_only", "true"),
                ("group", "Lab"),
                ("tags", "a, b"),
                ("env", "lab"),
                ("notes", "rack 4"),
            ],
        ),
    )
    .unwrap();
    // Nothing is written before the review.
    assert!(!h.files.contains_key(&managed()));
    let (panel, _, review, buttons) = text(&h);
    assert_eq!(panel, panels::DIFF);
    assert!(review.contains("+Host new-box"), "{review}");
    assert!(review.contains(&format!("+Include {}", managed())));
    assert!(review.contains("~/.ssh/config is your own file"));
    assert_eq!(buttons[0].id, "apply");
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    let written = String::from_utf8(h.files[&managed()].clone()).unwrap();
    assert!(written.ends_with(
        "Host new-box\n    HostName 192.0.2.7\n    User me\n    Port 2200\n    IdentityFile ~/.ssh/id_ed25519_new\n    IdentitiesOnly yes\n"
    ), "{written}");
    // The main file: one line inserted at the top, every other byte kept.
    let main = h.files["~/.ssh/config"].clone();
    let mut expected = format!("# my config\n\nInclude {}\n", managed()).into_bytes();
    expected.extend_from_slice(&MAIN[b"# my config\n\n".len()..]);
    assert_eq!(main, expected);
    // A backup of the main file was taken before the first write.
    let backup = a.meta.backups["~/.ssh/config"].clone();
    assert_eq!(a.store.load(&backup).unwrap(), MAIN);
    // ssh -G ran before and after.
    let g = runs
        .borrow()
        .iter()
        .filter(|c| c.args.contains(&"-G".to_owned()))
        .count();
    assert_eq!(g, 2);
    assert!(a.last_report.contains("new-box"), "{}", a.last_report);
    assert_eq!(a.meta.hosts["new-box"].tags, ["a", "b"]);
    assert!(a.entry("new-box").is_some());
    // A second add does not add the Include again and takes no new backup.
    a.run_action(&mut h, "add-host", None, None).unwrap();
    a.on_ui(&mut h, submit(panels::EDIT, "save", &[("alias", "second")]))
        .unwrap();
    let (_, _, review, _) = text(&h);
    assert!(!review.contains("+Include"), "{review}");
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    assert!(String::from_utf8_lossy(&h.files[&managed()]).contains("Host second\n"));
    // Undo restores the managed file.
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "undo".into()))
        .unwrap();
    assert!(!String::from_utf8_lossy(&h.files[&managed()]).contains("Host second"));
}

#[test]
fn an_existing_include_pattern_is_reused_and_agents_are_found() {
    // The agents probed depend on the platform (keys::known_agents): the
    // 1Password socket on Unix, the OpenSSH agent pipe on Windows.
    let agent = if cfg!(windows) {
        "//./pipe/openssh-ssh-agent"
    } else {
        "~/.1password/agent.sock"
    };
    let (mut h, _) = setup(b"Include config.d/*\nHost a\n");
    h.grants.read.push(agent.into());
    h.file(agent, b"");
    let mut a = app();
    a.grants.read.push(agent.into());
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "add-host", None, None).unwrap();
    let field = form(&h).into_iter().find(|f| f.id == "agent").unwrap();
    let ui::FieldKind::Choice(choices) = field.kind else {
        panic!("a choice")
    };
    assert!(
        choices
            .iter()
            .any(|(v, l)| v == agent && l.ends_with("(found)")),
        "{choices:?}"
    );
    if !cfg!(windows) {
        assert!(choices.iter().any(|(_, l)| l == "Bitwarden"));
    }
    a.on_ui(
        &mut h,
        submit(
            panels::EDIT,
            "save",
            &[
                ("alias", "b"),
                ("agent", agent),
                ("identities_only", "true"),
            ],
        ),
    )
    .unwrap();
    let (_, _, review, _) = text(&h);
    assert!(!review.contains("Include"), "{review}");
    assert!(
        review.contains(&format!("+    IdentityAgent {agent}")),
        "{review}"
    );
    assert!(review.contains("+    IdentitiesOnly yes"), "{review}");
}

#[test]
fn a_file_changed_underneath_is_never_overwritten() {
    let (mut h, _) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.show_form(&mut h, Some("db"), None).unwrap();
    a.on_ui(
        &mut h,
        submit(
            panels::EDIT,
            "save",
            &[
                ("alias", "db"),
                ("hostname", "db2.example"),
                ("port", "2222"),
            ],
        ),
    )
    .unwrap();
    // Someone edits the file while the review is open.
    let edited = [MAIN, b"# added by hand\n"].concat();
    h.file("~/.ssh/config", &edited);
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    assert_eq!(h.files["~/.ssh/config"], edited, "nothing written");
    let (_, title, body, _) = text(&h);
    assert_eq!(title, "Not saved");
    assert!(body.contains("changed since it was read"));
    assert!(!h.accesses.iter().any(|(k, _)| k == "replace"));
}

#[test]
fn editing_a_hand_written_host_changes_only_its_lines() {
    let (mut h, _) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.on_ui(
        &mut h,
        UiEvent::Row(RowEvent {
            panel: panels::HOSTS.into(),
            row: "db".into(),
            action: "edit".into(),
        }),
    )
    .unwrap();
    let f = form(&h);
    let get = |id: &str| f.iter().find(|x| x.id == id).unwrap().value.clone();
    assert_eq!(get("hostname"), "db.example");
    assert_eq!(get("port"), "2222");
    a.on_ui(
        &mut h,
        submit(
            panels::EDIT,
            "save",
            &[
                ("alias", "db-main"),
                ("hostname", "db.example"),
                ("port", ""),
                ("user", "admin"),
            ],
        ),
    )
    .unwrap();
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    let out = String::from_utf8(h.files["~/.ssh/config"].clone()).unwrap();
    assert_eq!(
        out,
        "# my config\n\nHost web1 web2\n  HostName 10.0.0.1\n  User deploy\n\nHost *.internal\n  ProxyJump bastion\n\nHost db-main\n  HostName db.example\n  User admin\n"
    );
}

#[test]
fn deleting_removes_a_block_or_one_pattern() {
    let (mut h, _) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.on_ui(
        &mut h,
        UiEvent::Row(RowEvent {
            panel: panels::HOSTS.into(),
            row: "web2".into(),
            action: "delete".into(),
        }),
    )
    .unwrap();
    let (id, p) = last_prompt(&h);
    assert!(matches!(p, Prompt::Confirm(ref c) if c.destructive));
    a.on_ui(&mut h, UiEvent::Confirmed(id, true)).unwrap();
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    let out = String::from_utf8(h.files["~/.ssh/config"].clone()).unwrap();
    assert!(out.contains("Host web1\n  HostName 10.0.0.1\n"));
    // Declining a confirmation does nothing.
    a.on_ui(
        &mut h,
        UiEvent::Row(RowEvent {
            panel: panels::HOSTS.into(),
            row: "db".into(),
            action: "delete".into(),
        }),
    )
    .unwrap();
    let (id, _) = last_prompt(&h);
    a.on_ui(&mut h, UiEvent::Confirmed(id, false)).unwrap();
    assert!(a.pending.is_none());
    // Now the whole block.
    a.on_ui(
        &mut h,
        UiEvent::Row(RowEvent {
            panel: panels::HOSTS.into(),
            row: "db".into(),
            action: "delete".into(),
        }),
    )
    .unwrap();
    let (id, _) = last_prompt(&h);
    a.on_ui(&mut h, UiEvent::Confirmed(id, true)).unwrap();
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    let out = String::from_utf8(h.files["~/.ssh/config"].clone()).unwrap();
    assert_eq!(
        out,
        "# my config\n\nHost web1\n  HostName 10.0.0.1\n  User deploy\n\nHost *.internal\n  ProxyJump bastion\n\n"
    );
}

#[test]
fn invalid_input_is_refused_with_field_errors() {
    let (mut h, _) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "add-host", None, None).unwrap();
    let before = h.calls.len();
    a.on_ui(
        &mut h,
        submit(
            panels::EDIT,
            "save",
            &[
                ("alias", "-oProxyCommand=touch /tmp/x"),
                ("hostname", "a b"),
                ("port", "70000"),
                ("user", "-x"),
                ("identity", "x\nProxyCommand evil"),
                ("jump", "-oProxyCommand=x"),
                ("agent", "a\"b"),
                ("env", "mars"),
            ],
        ),
    )
    .unwrap();
    assert!(a.pending.is_none());
    let f = form(&h);
    for id in [
        "alias", "hostname", "port", "user", "identity", "jump", "agent", "env",
    ] {
        assert!(
            f.iter().find(|x| x.id == id).unwrap().error.is_some(),
            "{id} has no error"
        );
    }
    assert!(
        h.calls[before..]
            .iter()
            .all(|(n, _)| n != "ui.show-text-panel")
    );
    // An alias already defined.
    a.on_ui(&mut h, submit(panels::EDIT, "save", &[("alias", "db")]))
        .unwrap();
    assert!(
        form(&h)[0]
            .error
            .as_deref()
            .unwrap()
            .contains("already defined")
    );
}

#[test]
fn match_exec_gates_ssh_g() {
    let (mut h, runs) = setup(b"Match exec \"test -f /tmp/vpn\"\n  User v\nHost a\n");
    let mut a = app();
    a.activate(&mut h).unwrap();
    assert!(a.problems().iter().any(|p| p.contains("match exec")));
    a.run_action(&mut h, "add-host", None, None).unwrap();
    a.on_ui(&mut h, submit(panels::EDIT, "save", &[("alias", "b")]))
        .unwrap();
    a.on_ui(&mut h, UiEvent::Button(panels::DIFF.into(), "apply".into()))
        .unwrap();
    assert!(runs.borrow().is_empty(), "ssh -G was not run");
    assert!(a.last_report.contains("Match exec"));
    a.on_ui(
        &mut h,
        UiEvent::Row(RowEvent {
            panel: panels::HOSTS.into(),
            row: "a".into(),
            action: "effective".into(),
        }),
    )
    .unwrap();
    assert!(runs.borrow().is_empty());
    let (id, _) = last_prompt(&h);
    a.on_ui(&mut h, UiEvent::Confirmed(id, true)).unwrap();
    assert_eq!(runs.borrow().len(), 1);
    let (_, _, body, _) = text(&h);
    assert!(body.contains("hostname a.resolved"));
}

const CHANGED: &str = "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
The fingerprint for the ED25519 key sent by the remote host is\n\
SHA256:bgag2OkEyxQA+UH9S8SRnh0gebPn94GV0LxFxS5sJ50.\n\
Offending ED25519 key in ~/.ssh/known_hosts:2\n\
Host key for [db.example]:2222 has changed and you have requested strict checking.\n\
Host key verification failed.\n";

#[test]
fn a_changed_host_key_is_shown_and_removed_only_after_confirmation() {
    let (mut h, runs) = setup(MAIN);
    let blob = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C7okWi0dh2l9GKJl";
    h.file(
        "~/.ssh/known_hosts",
        format!("other ssh-ed25519 {blob}\n[db.example]:2222 ssh-ed25519 {blob}\n").as_bytes(),
    );
    let r = runs.clone();
    h.runner = Box::new(move |c: &Command| {
        r.borrow_mut().push(c.clone());
        if c.program == "ssh" && c.args.contains(&"BatchMode=yes".to_owned()) {
            return Ok(Output {
                code: Some(255),
                stdout: Vec::new(),
                stderr: CHANGED.as_bytes().to_vec(),
                timed_out: false,
            });
        }
        Ok(script(c))
    });
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "check", Some("db"), None).unwrap();
    let (panel, _, body, buttons) = text(&h);
    assert_eq!(panel, panels::REPORT);
    assert!(
        body.contains("SHA256:bgag2OkEyxQA+UH9S8SRnh0gebPn94GV0LxFxS5sJ50"),
        "{body}"
    );
    let recorded =
        crabitty_plugin_ssh_manager::known_hosts::parse_line(&format!("h ssh-ed25519 {blob}"))
            .unwrap()
            .fingerprint();
    assert!(
        body.contains(&format!("Fingerprint recorded at line 2: {recorded}")),
        "{body}"
    );
    assert!(body.contains("~/.ssh/known_hosts, line 2"));
    assert_eq!(buttons[0].id, "forget");
    // A notification that names only the alias.
    let (title, body, _): (String, String, ui::Urgency) = last(&h, "ui.notify");
    assert!(title.contains("db") && !title.contains("2222") && !body.contains("SHA256"));
    // The row shows the problem.
    a.show_hosts(&mut h).unwrap();
    let (_, rows, _, _) = list(&h);
    assert_eq!(
        rows.iter().find(|r| r.id == "db").unwrap().tone,
        ui::Tone::Error
    );
    // Nothing is removed without the confirmation.
    a.on_ui(
        &mut h,
        UiEvent::Button(panels::REPORT.into(), "forget".into()),
    )
    .unwrap();
    assert!(
        !runs
            .borrow()
            .iter()
            .any(|c| c.args.contains(&"-R".to_owned()))
    );
    let (id, p) = last_prompt(&h);
    let Prompt::Confirm(c) = p else { panic!() };
    assert!(c.destructive && c.detail.contains("SHA256:bgag2OkEyxQA"));
    a.on_ui(&mut h, UiEvent::Confirmed(id, true)).unwrap();
    let rm = runs
        .borrow()
        .iter()
        .find(|c| c.args.contains(&"-R".to_owned()))
        .cloned()
        .unwrap();
    assert_eq!(rm.program, "ssh-keygen");
    assert_eq!(
        rm.args,
        ["-R", "[db.example]:2222", "-f", "~/.ssh/known_hosts"]
    );
    // Never weakened: no command the plugin ran disables host-key checks.
    for c in runs.borrow().iter() {
        let joined = c.args.join(" ").to_lowercase();
        assert!(!joined.contains("stricthostkeychecking"), "{joined}");
        assert!(!joined.contains("userknownhostsfile"), "{joined}");
    }
}

#[test]
fn check_classifies_failures_and_success() {
    for (stderr, expect) in [
        (
            "ssh: Could not resolve hostname db.example: Name or service not known\n",
            "resolved",
        ),
        (
            "ssh: connect to host db.example port 2222: Connection timed out\n",
            "timed out",
        ),
        (
            "deploy@db.example: Permission denied (publickey).\n",
            "refused the login",
        ),
        (
            "No ED25519 host key is known for [db.example]:2222\nHost key verification failed.\n",
            "not known yet",
        ),
    ] {
        let (mut h, _) = setup(MAIN);
        let s = stderr.to_owned();
        h.runner = Box::new(move |c: &Command| {
            if c.args.contains(&"BatchMode=yes".to_owned()) {
                Ok(Output {
                    code: Some(255),
                    stderr: s.as_bytes().to_vec(),
                    ..Output::default()
                })
            } else {
                Ok(script(c))
            }
        });
        let mut a = app();
        a.activate(&mut h).unwrap();
        a.run_action(&mut h, "check", Some("db"), None).unwrap();
        let (_, _, body, buttons) = text(&h);
        assert!(body.contains(expect), "{body}");
        assert!(buttons.is_empty());
    }
    let (mut h, _) = setup(MAIN);
    h.runner = Box::new(|_| {
        Ok(Output {
            code: Some(0),
            ..Output::default()
        })
    });
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "check", Some("db"), None).unwrap();
    assert!(text(&h).1.contains("reachable"));
}

#[test]
fn keys_are_generated_without_ever_handling_a_passphrase() {
    let (mut h, runs) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "new-key", None, None).unwrap();
    // Asking for a passphrase without the host's dialog is refused.
    a.on_ui(
        &mut h,
        submit(
            panels::KEY,
            "generate",
            &[
                ("type", "ed25519"),
                ("name", "work"),
                ("passphrase", "true"),
            ],
        ),
    )
    .unwrap();
    let f = form(&h);
    assert!(
        f.iter()
            .find(|x| x.id == "passphrase")
            .unwrap()
            .error
            .is_some()
    );
    assert!(runs.borrow().iter().all(|c| c.program != "ssh-keygen"));
    // Without a passphrase: ssh-keygen with an absolute path (ssh-keygen
    // does not expand ~), then its fingerprint.
    a.on_ui(
        &mut h,
        submit(
            panels::KEY,
            "generate",
            &[
                ("type", "ed25519"),
                ("name", "work"),
                ("comment", "me@laptop"),
                ("passphrase", "false"),
            ],
        ),
    )
    .unwrap();
    let keygen = runs
        .borrow()
        .iter()
        .find(|c| c.program == "ssh-keygen" && c.args.contains(&"-t".to_owned()))
        .cloned()
        .unwrap();
    assert_eq!(
        keygen.args,
        [
            "-q",
            "-t",
            "ed25519",
            "-f",
            "~/.ssh/id_ed25519_work",
            "-C",
            "me@laptop",
            "-N",
            ""
        ]
    );
    let (_, _, body, _) = text(&h);
    assert!(
        body.contains("SHA256:kJZLTDgyyNT5LbQRW7DwF7kbSFWDOFbVymU1a/1A8zY"),
        "{body}"
    );
    // With the host's askpass the passphrase goes to ssh-keygen directly.
    a.askpass = AskpassSeam::Available;
    a.on_ui(
        &mut h,
        submit(
            panels::KEY,
            "generate",
            &[("type", "ed25519"), ("name", "two"), ("passphrase", "true")],
        ),
    )
    .unwrap();
    let keygen = runs
        .borrow()
        .iter()
        .rev()
        .find(|c| c.args.contains(&"-t".to_owned()))
        .cloned()
        .unwrap();
    assert!(!keygen.args.contains(&"-N".to_owned()));
    // An existing key is never overwritten.
    h.file("~/.ssh/id_ed25519_old", b"");
    h.grants.read.push("~/.ssh/id_ed25519_old".into());
    let n = runs.borrow().len();
    a.on_ui(
        &mut h,
        submit(
            panels::KEY,
            "generate",
            &[("type", "ed25519"), ("name", "old")],
        ),
    )
    .unwrap();
    assert!(
        form(&h)
            .iter()
            .any(|x| x.error.as_deref().is_some_and(|e| e.contains("exists")))
    );
    assert!(
        runs.borrow()[n..]
            .iter()
            .all(|c| !c.args.contains(&"-t".to_owned()))
    );
}

#[test]
fn agent_keys_are_listed() {
    let (mut h, _) = setup(MAIN);
    let mut a = app();
    a.activate(&mut h).unwrap();
    a.run_action(&mut h, "agent-keys", None, None).unwrap();
    let (_, title, body, _) = text(&h);
    assert_eq!(title, "Agent keys");
    assert!(body.contains("me@laptop (ED25519)"));
}

#[test]
fn a_host_without_ui_calls_degrades_without_failing() {
    let (mut h, _) = setup(MAIN);
    h.unknown = [
        "ui.show-list-panel",
        "ui.notify",
        "ui.set-status",
        "profiles.set-profiles",
        "palette.set-entries",
        "terminal.open",
        "settings.get-all",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut a = app();
    a.activate(&mut h).unwrap();
    assert!(a.messages.iter().any(|m| m.contains("profiles")));
    let e = a
        .run_action(&mut h, "connect", Some("db"), None)
        .unwrap_err();
    assert!(e.contains("unknown function"), "{e}");
    assert!(a.run_action(&mut h, "hosts", None, None).is_err());
}

#[test]
fn metadata_only_edits_for_files_the_plugin_may_not_write() {
    let g = granted();
    let mut refs: Vec<&str> = g.iter().map(String::as_str).collect();
    let write = format!("fs.write:{}", managed());
    refs[1] = &write;
    let mut h = FakeHost::new(&refs);
    h.file("~/.ssh/config", MAIN);
    let mut a = App::new(
        &refs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        MemStore::default(),
    );
    a.activate(&mut h).unwrap();
    a.show_form(&mut h, Some("db"), None).unwrap();
    assert!(
        form(&h)[0]
            .error
            .as_deref()
            .unwrap()
            .contains("may not change")
    );
    a.on_ui(
        &mut h,
        submit(
            panels::EDIT,
            "save",
            &[("alias", "db"), ("hostname", "changed"), ("group", "Data")],
        ),
    )
    .unwrap();
    assert_eq!(h.files["~/.ssh/config"], MAIN);
    assert_eq!(a.meta.hosts["db"].group, "Data");
    // The managed file's directory is missing and the Include cannot be
    // added: adding a host says so instead of writing anything.
    a.run_action(&mut h, "add-host", None, None).unwrap();
    a.on_ui(&mut h, submit(panels::EDIT, "save", &[("alias", "zz")]))
        .unwrap();
    assert!(form(&h)[0].error.as_deref().unwrap().contains("Include"));
    let _ = WitError::Gone;
}
