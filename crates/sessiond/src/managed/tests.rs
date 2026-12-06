//! Managed rules (spec 12): validation whole, storage, removal, the
//! host's opt-out, missing secrets, the audit record, and the precedence
//! of the host's own entries and scalars.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use crabitty_config::model::Notify;
use crabitty_crypto::{KeyStore as _, MemoryKeyStore};
use crabitty_notify::RuleSet;

use super::*;
use crate::msg::ManagedPort as _;

struct Dir(std::path::PathBuf);

impl Dir {
    fn new() -> Self {
        let r: [u8; 8] = crabitty_crypto::random().unwrap();
        let p = std::env::temp_dir().join(format!(
            "managed-{}-{}",
            std::process::id(),
            u64::from_le_bytes(r)
        ));
        std::fs::create_dir_all(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const DOC: &str = r#"
[notify]
long_command = "42s"
log_text = true
[[notify.channel]]
name = "pager"
kind = "slack"
secret = "PAGER_TOKEN"
[[notify.channel]]
name = "chat"
kind = "slack"
secret = "CHAT_TOKEN"
[[notify.channel]]
name = "desktop"
kind = "slack"
[[notify.rule]]
name = "shared"
events = ["bell"]
channels = ["pager"]
[[notify.rule]]
name = "only-managed"
events = ["command.finished"]
channels = ["chat"]
"#;

struct Rig {
    dir: Dir,
    store: Arc<MemoryKeyStore>,
    svc: Arc<ManagedService>,
    audits: Arc<Mutex<Vec<ManagedAudit>>>,
    changes: Arc<Mutex<u32>>,
}

fn host(text: &str) -> Notify {
    crabitty_config::parse_str(text, crabitty_config::Layer::User)
        .unwrap()
        .config
        .notify
}

fn rig_with(dir: Dir, notify: Notify) -> Rig {
    let store = Arc::new(MemoryKeyStore::default());
    let audits = Arc::new(Mutex::new(Vec::new()));
    let changes = Arc::new(Mutex::new(0));
    let (a, c) = (audits.clone(), changes.clone());
    let svc = ManagedService::start(ManagedOptions {
        sessiond_dir: dir.0.join("sessiond"),
        key_store: Some(store.clone()),
        host: notify,
        host_set: BTreeSet::new(),
        on_change: Some(Arc::new(move |_: &Notify| *c.lock().unwrap() += 1)),
        audit: Some(Arc::new(move |x: &ManagedAudit| {
            a.lock().unwrap().push(x.clone())
        })),
    });
    Rig {
        dir,
        store,
        svc,
        audits,
        changes,
    }
}

fn rig() -> Rig {
    rig_with(Dir::new(), Notify::default())
}

#[test]
fn a_valid_document_is_stored_privately_and_lists_missing_secrets() {
    let r = rig();
    r.store
        .put(&crate::actor::channel_secret_service(), "CHAT_TOKEN", b"x")
        .unwrap();
    let missing = r.svc.apply(DOC).unwrap();
    assert_eq!(missing, vec!["PAGER_TOKEN".to_owned()]);
    let path = r.dir.0.join("sessiond").join(MANAGED_FILE);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DOC);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(r.svc.current().unwrap().contains_key("notify"));
    let audits = r.audits.lock().unwrap().clone();
    assert_eq!(
        audits,
        vec![ManagedAudit {
            sha256: crabitty_crypto::sha256(DOC.as_bytes()),
            removed: false
        }]
    );
    assert_eq!(*r.changes.lock().unwrap(), 1);
    // A restarted daemon reads it back.
    let again = ManagedService::start(ManagedOptions {
        sessiond_dir: r.dir.0.join("sessiond"),
        key_store: None,
        host: Notify::default(),
        host_set: BTreeSet::new(),
        on_change: None,
        audit: None,
    });
    assert_eq!(again.current(), r.svc.current());
}

#[test]
fn an_invalid_document_is_refused_whole_and_the_old_one_stays() {
    let r = rig();
    r.svc.apply(DOC).unwrap();
    for bad in [
        // An invalid rule among valid ones.
        "[notify]\n[[notify.rule]]\nname = \"ok\"\nevents = [\"bell\"]\n[[notify.rule]]\nname = \"bad\"\nevents = 7\n",
        // The host's own switch.
        "[notify]\naccept_managed = false\n",
        // Anything outside [notify]'s managed keys.
        "[sessiond]\nhost_label = \"x\"\n",
        "[notify]\nunknown_key = 1\n",
        // A secret value where a name belongs.
        "[notify]\n[[notify.channel]]\nname = \"c\"\nkind = \"slack\"\nsecret = \"https://hooks.example/T0/B0/xyz\"\n",
        "not toml [",
    ] {
        let e = r.svc.apply(bad).expect_err(bad);
        assert!(!e.is_empty(), "{bad}");
    }
    assert_eq!(
        std::fs::read_to_string(r.dir.0.join("sessiond").join(MANAGED_FILE)).unwrap(),
        DOC
    );
    assert_eq!(r.audits.lock().unwrap().len(), 1, "refusals change nothing");
    let huge = format!("[notify]\nlog_text = true\n#{}\n", "x".repeat(MAX_DOC));
    assert!(r.svc.apply(&huge).is_err());
}

#[test]
fn an_empty_document_removes_the_rules() {
    let r = rig();
    r.svc.apply(DOC).unwrap();
    assert_eq!(r.svc.apply("").unwrap(), Vec::<String>::new());
    assert!(!r.dir.0.join("sessiond").join(MANAGED_FILE).exists());
    assert!(r.svc.current().is_none());
    let a = r.audits.lock().unwrap().clone();
    assert!(a[1].removed);
    // Removing twice is fine.
    r.svc.apply("  \n").unwrap();
}

#[test]
fn a_host_that_refuses_managed_rules_refuses_every_document_but_removal() {
    let r = rig_with(Dir::new(), host("[notify]\naccept_managed = false\n"));
    let e = r.svc.apply(DOC).unwrap_err();
    assert!(e[0].message.contains("accept_managed"), "{e:?}");
    assert!(r.svc.current().is_none());
    r.svc.apply("").unwrap();
    // A document stored before the host turned it off applies nothing.
    let r = rig();
    r.svc.apply(DOC).unwrap();
    r.svc
        .set_host(&host("[notify]\naccept_managed = false\n"), BTreeSet::new());
    assert_eq!(
        r.svc.effective(),
        host("[notify]\naccept_managed = false\n")
    );
}

#[test]
fn host_entries_win_by_name_and_managed_ones_follow() {
    let h = host(
        "[notify]\nlong_command = \"5s\"\n[[notify.channel]]\nname = \"pager\"\nkind = \"test\"\n[[notify.rule]]\nname = \"shared\"\nevents = [\"silence\"]\nchannels = [\"pager\"]\n",
    );
    let r = rig_with(Dir::new(), h.clone());
    r.svc.apply(DOC).unwrap();
    // The host sets long_command; log_text is left to the document.
    let set: BTreeSet<String> = ["notify.long_command".to_owned()].into();
    r.svc.set_host(&h, set);
    let eff = r.svc.effective();
    let names = |t: &crabitty_config::model::RawTables| -> Vec<String> {
        t.entries()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&eff.rule), ["shared", "only-managed"]);
    assert_eq!(
        eff.rule.entries()[0]["events"].as_array().unwrap()[0].as_str(),
        Some("silence")
    );
    // The host's `pager` wins; a managed `desktop` never replaces the
    // built-in one.
    assert_eq!(names(&eff.channel), ["pager", "chat"]);
    assert_eq!(eff.channel.entries()[0]["kind"].as_str(), Some("test"));
    assert_eq!(eff.long_command, h.long_command, "the host's scalar wins");
    assert!(eff.log_text, "a scalar the host left unset is filled");
    // The merged set loads with nothing rejected.
    let (rs, _) = RuleSet::load(&eff.rules_table());
    assert_eq!(rs.rejected(), 0);
    // Without the host's explicit setting, the document's value applies.
    r.svc.set_host(&h, BTreeSet::new());
    assert_eq!(
        r.svc.effective().long_command,
        crabitty_config::units::Duration::from_secs(42)
    );
}

/// A managed `push` channel never replaces the built-in one, as with
/// `desktop` and `log`; a document that still declares an `email` channel
/// is accepted (that channel is left out with a sentence), not refused
/// whole. If `push` were not built in here, the managed `push` would show
/// in the merged channels; if the email channel refused the document,
/// `apply` would fail.
#[test]
fn managed_push_is_shadowed_and_an_email_channel_is_not_a_refusal() {
    let doc = "[notify]\n[[notify.channel]]\nname = \"push\"\nkind = \"slack\"\n\
               [[notify.channel]]\nname = \"mail\"\nkind = \"email\"\n\
               [[notify.rule]]\nname = \"r\"\nevents = [\"bell\"]\nchannels = [\"push\", \"mail\"]\n";
    let r = rig();
    r.svc
        .apply(doc)
        .expect("an email channel does not refuse the document");
    let eff = r.svc.effective();
    let names: Vec<&str> = eff
        .channel
        .entries()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["mail"]);
    let (rs, d) = RuleSet::load(&eff.rules_table());
    assert_eq!(rs.rejected(), 0);
    assert!(rs.channel("push").unwrap().builtin);
    assert!(rs.is_removed_email("mail"));
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].message, crabitty_notify::REMOVED_EMAIL);
}

#[test]
fn managed_entries_stop_at_the_rule_sets_caps() {
    let mut host_text = String::from("[notify]\n");
    for i in 0..63 {
        host_text.push_str(&format!(
            "[[notify.channel]]\nname = \"h{i}\"\nkind = \"test\"\n"
        ));
    }
    let h = host(&host_text);
    let eff = effective_notify(
        &h,
        &BTreeSet::new(),
        Some(&crabitty_config::placement::parse_managed(DOC).unwrap()),
    );
    assert_eq!(eff.channel.entries().len(), 64);
    let (rs, _) = RuleSet::load(&eff.rules_table());
    assert_eq!(rs.rejected(), 0);
}

#[test]
fn the_hosts_explicit_scalars_are_found_in_every_layer() {
    let d = Dir::new();
    let user = d.0.join("config.toml");
    std::fs::write(&user, "[notify]\nlog_text = false\n").unwrap();
    std::fs::write(d.0.join("local.toml"), "notify.default_rules = true\n").unwrap();
    let sources = crabitty_config::Sources {
        system: None,
        user: Some(user),
        overrides: vec!["notify.long_command=\"3s\"".into(), "font.size=12".into()],
        prefers_dark: None,
    };
    let set = host_set_scalars(&sources);
    assert_eq!(
        set,
        [
            "notify.default_rules".to_owned(),
            "notify.log_text".to_owned(),
            "notify.long_command".to_owned()
        ]
        .into()
    );
    assert!(host_set_scalars(&crabitty_config::Sources::default()).is_empty());
}

#[test]
fn a_damaged_stored_document_is_refused_at_start() {
    let d = Dir::new();
    let dir = d.0.join("sessiond");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(MANAGED_FILE);
    std::fs::write(&path, "[notify]\naccept_managed = true\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let r = rig_with(d, Notify::default());
    assert!(r.svc.refused().is_some());
    assert!(r.svc.current().is_none());
    assert_eq!(r.svc.effective(), Notify::default());
    // Not repaired.
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[notify]\naccept_managed = true\n"
    );
    // A new document replaces it.
    r.svc.apply(DOC).unwrap();
    assert!(r.svc.refused().is_none());
}

#[test]
fn hostile_documents_never_panic() {
    let r = rig();
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let pieces = [
        "[notify]\n",
        "[[notify.rule]]\n",
        "[[notify.channel]]\n",
        "[[notify.trigger]]\n",
        "name = \"a\"\n",
        "events = [\"*\"]\n",
        "channels = [\"a\"]\n",
        "kind = \"test\"\n",
        "regex = \"(a+)+$\"\n",
        "secret = \"S\"\n",
        "long_command = \"9h\"\n",
        "x = {",
        "\u{0}",
        "when.any = [{ session_focused = false }]\n",
        "[notify.rule]\n",
    ];
    for _ in 0..300 {
        let mut doc = String::new();
        for _ in 0..(x % 12) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            doc.push_str(pieces[(x % pieces.len() as u64) as usize]);
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let _ = r.svc.apply(&doc);
        let _ = r.svc.effective();
    }
}
