//! A group, tag or environment given to the history search means what
//! the History tab's `on:group:` means: this computer's logs keep only the
//! commands that ran on that group's hosts (by the alias the terminal
//! connected to, or by the host name a shell reported that the SSH
//! Manager knows for the host), and the group's marked computers are the
//! ones contacted; without contact, nobody is. A group that names nothing
//! reads nothing. Nothing is contacted here: the scope is checked, and
//! only this computer's log (from its folder) is searched.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Cmd, via, write_log};
use crabitty_history::offline::Instance;
use crabitty_history::sources::{Choose, Reading, ReadingOptions, Selector};
use crabitty_plugin_audit_log::directory;
use crabitty_plugin_audit_log::query::Filter;
use crabitty_plugin_audit_log::scope::{self, LocalSource};

const RUN: &str = "00000000000000ee";

fn root() -> PathBuf {
    std::env::temp_dir().join(format!(
        "history-selectors-{}-{}",
        std::process::id(),
        crabitty_plugin_audit_log::runinfo::random_id()
    ))
}

/// Two groups: acme (web1, web2 marked; web3 not) and other (db9 marked).
fn publish(data_root: &Path) {
    let p = directory::path(data_root);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let text = format!(
        "{} 1\n\
         web1\tacme\t\t\t1\tweb1,web1.acme.lan\t\n\
         web2\tacme\t\t\t1\tweb2,web2.acme.lan\t\n\
         web3\tacme\t\t\t0\tweb3,web3.acme.lan\t\n\
         db9\tother\t\t\t1\tdb9,db9.other.lan\t\n",
        directory::header_word()
    );
    std::fs::write(&p, text).unwrap();
}

fn reading(data_root: &Path) -> Reading {
    Reading::open(ReadingOptions {
        data_root: Some(data_root.to_path_buf()),
        window_log: true,
        ..ReadingOptions::default()
    })
    .unwrap()
}

fn acme(contact: bool) -> Choose {
    Choose {
        sessions: false,
        selectors: vec![Selector::Group("acme".into())],
        contact,
        ..Choose::default()
    }
}

#[test]
fn a_group_keeps_this_computers_commands_of_its_hosts_and_contacts_only_them() {
    // Broken, a group would show every command of this computer, miss the
    // command run over the connection to web1 or the one whose shell
    // reported web1's host name, show the other group's host, or contact
    // hosts outside the group (or any host when asked not to).
    let data_root = root();
    publish(&data_root);
    write_log(
        &Instance::Window.folder(&data_root),
        RUN,
        &[
            Cmd::new(1, "deploy-over-ssh", b"a\r\n"),
            Cmd {
                host: Some("web1.acme.lan"),
                ..Cmd::new(2, "deploy-claimed", b"b\r\n")
            },
            Cmd {
                host: Some("db9.other.lan"),
                ..Cmd::new(3, "deploy-other", b"c\r\n")
            },
        ],
        &[via(RUN, 1, "web1", Some("acme"))],
    );

    let mut r = reading(&data_root);
    assert!(r.has_window_log());
    let local_only = r.scope(&acme(false));
    assert_eq!(local_only.local, vec![LocalSource::Here]);
    assert!(local_only.remote.is_empty(), "nobody is contacted");
    assert!(!local_only.hosts_filter.is_empty());
    let found = r.search(
        &local_only,
        &Filter::text("deploy"),
        50,
        Instant::now() + Duration::from_secs(60),
    );
    let mut lines: Vec<&str> = found
        .rows
        .iter()
        .filter_map(|(_, row)| row.command.as_deref())
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, ["deploy-claimed", "deploy-over-ssh"], "{found:?}");
    assert!(r.host().dialled().is_empty(), "nothing was dialled");

    let contact = r.scope(&acme(true));
    assert_eq!(contact.remote, vec!["web1".to_owned(), "web2".to_owned()]);
    assert_eq!(contact.local, vec![LocalSource::Here]);

    // Every log of this computer without a selector: all three.
    let all = r.scope(&Choose {
        sessions: false,
        ..Choose::default()
    });
    let found = r.search(
        &all,
        &Filter::text("deploy"),
        50,
        Instant::now() + Duration::from_secs(60),
    );
    assert_eq!(found.rows.len(), 3, "{found:?}");
    let _ = r.finish();
    let _ = std::fs::remove_dir_all(&data_root);
}

#[test]
fn a_group_that_names_nothing_reads_nothing() {
    // Broken, an unknown group would read every host of this computer, or
    // say so in a sentence of its own.
    let data_root = root();
    publish(&data_root);
    let mut r = reading(&data_root);
    let s = r.scope(&Choose {
        selectors: vec![Selector::Group("nope".into())],
        ..Choose::default()
    });
    assert!(s.local.is_empty(), "{s:?}");
    assert!(s.remote.is_empty(), "{s:?}");
    assert!(s.notes.contains(&scope::note_no_group("nope")), "{s:?}");
    let _ = r.finish();
    let _ = std::fs::remove_dir_all(&data_root);
}
