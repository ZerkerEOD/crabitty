//! Which computers a history search reads: the words, the two switches,
//! the tab's choice and the published host list.

use std::collections::{BTreeMap, BTreeSet};

use crabitty_plugin_audit_log::directory::{Directory, header_word};
use crabitty_plugin_audit_log::scope::{
    self, Choice, LocalSource, NOTE_CHOOSE, NOTE_NO_MARKED, Scope, Selector, SourceWord, Switches,
    Words, take_words,
};

/// web1, web2 marked in acme (tags web, prod), db1 in acme not marked,
/// lab1 marked in lab (env lab), b1 in beta marked.
fn dir() -> Directory {
    let mut s = format!("{} 1\n", header_word());
    for l in [
        "web1\tacme\tprod\tweb\t1\tweb1,web1.acme.example",
        "web2\tacme\tprod\tweb,prod\t1\tweb2,web2.acme.example",
        "db1\tacme\tprod\tdb\t0\tdb1,srv.acme.example",
        "lab1\tlab\tlab\t\t1\tlab1",
        "b1\tbeta\t\t\t1\tb1,srv.beta.example",
    ] {
        s.push_str(l);
        s.push('\n');
    }
    Directory::parse(s.as_bytes())
}

fn words(q: &str) -> Words {
    take_words(q.split_whitespace().map(|w| (w.to_owned(), None))).0
}

fn resolve(q: &str, sw: Switches, choice: &Choice) -> Scope {
    scope::resolve(
        &words(q),
        sw,
        choice,
        &dir(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    )
}

const LOCAL_ONLY: Switches = Switches {
    local: true,
    remote: false,
};
const BOTH: Switches = Switches {
    local: true,
    remote: true,
};
const NEITHER: Switches = Switches {
    local: false,
    remote: false,
};
const REMOTE_ONLY: Switches = Switches {
    local: false,
    remote: true,
};

#[test]
fn the_switches_decide_without_a_source_word() {
    // Broken, a search without words reads remote computers by default,
    // or the switches do not turn the parts on and off.
    let s = resolve("", Switches::default(), &Choice::Nothing);
    assert_eq!(s.local, vec![LocalSource::Here, LocalSource::Service]);
    assert!(s.remote.is_empty() && s.notes.is_empty() && s.hosts_filter.is_empty());
    let s = resolve("", NEITHER, &Choice::Nothing);
    assert!(s.local.is_empty() && s.remote.is_empty());
    let s = resolve("", REMOTE_ONLY, &Choice::Group("acme".into()));
    assert!(s.local.is_empty());
    assert_eq!(s.remote, vec!["web1", "web2"]);
}

#[test]
fn nothing_chosen_yet_reads_no_remote_computer_and_asks() {
    // Broken, the remote switch alone reads every marked computer (the
    // words of one client's search reach another client's machines).
    let s = resolve("", BOTH, &Choice::Nothing);
    assert!(s.remote.is_empty());
    assert_eq!(s.notes, vec![NOTE_CHOOSE.to_owned()]);
    assert_eq!(s.local.len(), 2);
}

#[test]
fn the_tabs_choice_gives_the_marked_computers_of_one_group_tag_or_ticks() {
    // Broken, an unmarked host is contacted, case matters, or a choice
    // names hosts outside it.
    let s = resolve("", BOTH, &Choice::Group("ACME".into()));
    assert_eq!(s.remote, vec!["web1", "web2"], "db1 is not marked");
    let s = resolve("", BOTH, &Choice::Tag("prod".into()));
    assert_eq!(s.remote, vec!["web2"]);
    let ticks: BTreeSet<String> = ["lab1".into(), "db1".into(), "nothere".into()].into();
    let s = resolve("", BOTH, &Choice::Hosts(ticks));
    assert_eq!(s.remote, vec!["lab1"]);
    let s = resolve("", BOTH, &Choice::Group("nope".into()));
    assert!(s.remote.is_empty());
    assert_eq!(s.notes, vec![scope::note_no_group("nope")]);
}

#[test]
fn a_source_word_overrides_the_switches() {
    // Broken, `on:here` still reads the daemon or remote computers when
    // the switches say so, or `on:remote` reads nothing.
    let s = resolve("on:here", BOTH, &Choice::Group("acme".into()));
    assert_eq!(s.local, vec![LocalSource::Here]);
    assert!(s.remote.is_empty());
    let s = resolve("ON:SERVICE", NEITHER, &Choice::Nothing);
    assert_eq!(s.local, vec![LocalSource::Service]);
    // The command's and the agent tools' word for the same log: never a
    // computer called "sessions".
    let s = resolve("on:sessions", BOTH, &Choice::Group("acme".into()));
    assert_eq!(s.local, vec![LocalSource::Service]);
    assert!(s.remote.is_empty());
    let s = resolve("on:local", NEITHER, &Choice::Nothing);
    assert_eq!(s.local.len(), 2);
    let s = resolve("on:remote", NEITHER, &Choice::Nothing);
    assert!(s.local.is_empty());
    assert_eq!(s.remote, vec!["web1", "web2", "lab1", "b1"]);
    // A host by alias, marked or not, for this search.
    let s = resolve("on:other9 on:here", NEITHER, &Choice::Nothing);
    assert_eq!(s.remote, vec!["other9"]);
    let s = resolve("on:a;b", NEITHER, &Choice::Nothing);
    assert!(s.remote.is_empty());
    assert_eq!(s.notes, vec![scope::note_not_alias("a;b")]);
}

#[test]
fn a_selector_narrows_this_computer_by_names_and_waits_for_the_switch() {
    // Broken, the local logs are not narrowed (or only to marked hosts),
    // or remote computers are contacted while the switch is off.
    let s = resolve("on:group:acme", LOCAL_ONLY, &Choice::Nothing);
    assert_eq!(s.local.len(), 2);
    assert!(s.remote.is_empty());
    for n in [
        "web1",
        "web1.acme.example",
        "web2",
        "db1",
        "srv.acme.example",
    ] {
        assert!(s.hosts_filter.iter().any(|x| x == n), "{n}: {s:?}");
    }
    // `srv` is shared with b1: only full names.
    assert!(!s.hosts_filter.iter().any(|x| x == "srv"));
    assert!(s.notes.contains(&scope::note_short("srv")));
    // The unique short names are in.
    assert!(s.hosts_filter.iter().any(|x| x == "web1"));
    assert!(
        s.notes
            .contains(&scope::note_turn_on(2, &Selector::Group("acme".into())))
    );
    // With the switch on, the marked ones are read too.
    let s = resolve("on:group:acme", BOTH, &Choice::Nothing);
    assert_eq!(s.remote, vec!["web1", "web2"]);
    // And `on:remote` reads them whatever the switches say.
    let s = resolve("on:group:acme on:remote", NEITHER, &Choice::Nothing);
    assert_eq!(s.remote, vec!["web1", "web2"]);
    assert!(s.local.is_empty());
    // Tags and envs; kinds narrow each other, one kind adds up.
    let s = resolve("on:tag:web on:env:prod", BOTH, &Choice::Nothing);
    assert_eq!(s.remote, vec!["web1", "web2"]);
    let s = resolve("on:group:acme on:group:lab", BOTH, &Choice::Nothing);
    assert_eq!(s.remote, vec!["web1", "web2", "lab1"]);
    let s = resolve("on:group:acme on:env:lab", BOTH, &Choice::Nothing);
    assert!(s.remote.is_empty() && s.local.is_empty());
}

#[test]
fn a_selector_that_names_nothing_never_means_every_host() {
    // Broken, an unknown group leaves the local search unfiltered (every
    // host) or reads every marked computer.
    for (q, note) in [
        ("on:group:nope", scope::note_no_group("nope")),
        ("on:tag:nope", scope::note_no_tag("nope")),
        ("on:env:nope", scope::note_no_env("nope")),
    ] {
        let s = resolve(q, BOTH, &Choice::Group("acme".into()));
        assert!(s.local.is_empty(), "{q}: {s:?}");
        assert!(s.remote.is_empty(), "{q}: {s:?}");
        assert!(s.hosts_filter.is_empty());
        assert!(s.notes.contains(&note), "{q}: {s:?}");
    }
    // A value over 64 bytes names nothing, even when its first 64 do.
    let long = format!("on:group:acme{}", "x".repeat(70));
    let s = resolve(&long, BOTH, &Choice::Nothing);
    assert!(s.remote.is_empty() && s.local.is_empty());
    // Values are text, not patterns.
    let s = resolve("on:group:ac.*", BOTH, &Choice::Nothing);
    assert!(s.remote.is_empty() && s.local.is_empty());
}

#[test]
fn skip_and_the_tabs_left_out_hosts_are_removed() {
    // Broken, a skipped host is still contacted or still narrows the
    // local search.
    let s = resolve("on:group:acme skip:WEB1", BOTH, &Choice::Nothing);
    assert_eq!(s.remote, vec!["web2"]);
    assert_eq!(s.left_out, vec!["web1"]);
    assert!(!s.hosts_filter.iter().any(|x| x == "web1"));
    let left: BTreeSet<String> = ["web2".into()].into();
    let s = scope::resolve(
        &words(""),
        BOTH,
        &Choice::Group("acme".into()),
        &dir(),
        &BTreeMap::new(),
        &left,
    );
    assert_eq!(s.remote, vec!["web1"]);
    assert_eq!(s.left_out, vec!["web2"]);
}

#[test]
fn a_learned_machine_name_narrows_this_computers_logs() {
    // Broken, a command recorded under the name the host gave is not
    // found by its group.
    let learned: BTreeMap<String, String> = [("lab1".into(), "labbox.internal".into())].into();
    let s = scope::resolve(
        &words("on:group:lab"),
        LOCAL_ONLY,
        &Choice::Nothing,
        &dir(),
        &learned,
        &BTreeSet::new(),
    );
    assert!(s.hosts_filter.iter().any(|x| x == "labbox.internal"));
    assert!(s.hosts_filter.iter().any(|x| x == "labbox"));
}

#[test]
fn no_marked_computer_and_an_unreadable_list_are_said() {
    // Broken, an empty list or the SSH Manager switched off searches
    // silently.
    let empty = Directory::parse(format!("{} 1\nx\t\t\t\t0\tx\n", header_word()).as_bytes());
    let s = scope::resolve(
        &words(""),
        BOTH,
        &Choice::Group("g".into()),
        &empty,
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(s.notes.contains(&NOTE_NO_MARKED.to_owned()), "{s:?}");
    let off = Directory::with_note(crabitty_plugin_audit_log::directory::NOTE_MANAGER_OFF);
    let s = scope::resolve(
        &words("on:remote"),
        NEITHER,
        &Choice::Nothing,
        &off,
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(
        s.notes,
        vec![crabitty_plugin_audit_log::directory::NOTE_MANAGER_OFF.to_owned()]
    );
}

#[test]
fn the_words_come_out_of_a_query_and_the_rest_stays() {
    // Broken, a quoted group name is lost, a quoted `on:` is taken as a
    // word, or other words are eaten.
    let (w, rest) = take_words(vec![
        ("on:group:Client A".to_owned(), Some(9)),
        ("\"on:here\"".to_owned(), Some(0)),
        ("ON:Tag:Web".to_owned(), None),
        ("on:".to_owned(), None),
        ("skip:db1".to_owned(), None),
        ("make".to_owned(), None),
        ("on:prox1".to_owned(), None),
    ]);
    assert_eq!(
        w.selectors,
        vec![
            Selector::Group("Client A".into()),
            Selector::Tag("Web".into())
        ]
    );
    assert_eq!(w.sources, vec![SourceWord::Host("prox1".into())]);
    assert_eq!(w.skip, vec!["db1".to_owned()]);
    let rest: Vec<String> = rest.into_iter().map(|(p, _)| p).collect();
    assert_eq!(rest, vec!["\"on:here\"", "on:", "make"]);
}

#[test]
fn the_settings_give_the_switches() {
    // Broken, the defaults are not "this computer on, remote off", or a
    // setting is not read.
    assert_eq!(Switches::default(), LOCAL_ONLY);
    let s = Switches::from_pairs(&[
        ("history_search_remote".into(), "true".into()),
        ("history_search_local".into(), "false".into()),
        ("other".into(), "true".into()),
    ]);
    assert_eq!(s, REMOTE_ONLY);
    let s = Switches::from_pairs(&[("history_search_remote".into(), "\"yes\"".into())]);
    assert_eq!(s, LOCAL_ONLY);
}
