//! Tests of the look for a project's layout file, the list of files not to
//! offer and what "Open" reads. Every file is in a folder of its own under
//! the system's temporary folder, which plays the home folder: nothing
//! here reads the user's folders.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use super::*;

/// A pretend home folder with a state and a config folder beside it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    folders: Folders,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("project-layout-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let home = root.join("home");
        let folders = Folders {
            config: root.join("config"),
            state: root.join("state"),
            home: home.clone(),
        };
        for d in [&home, &folders.config, &folders.state] {
            std::fs::create_dir_all(d).unwrap();
        }
        Self {
            root,
            home,
            folders,
        }
    }

    /// Makes `rel` below the home folder and returns it.
    fn dir(&self, rel: &str) -> PathBuf {
        let d = self.home.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Writes a layout file into the project folder `project` and returns
    /// its path.
    fn file(&self, project: &Path, text: &str) -> PathBuf {
        let folder = project.join(dot_folder());
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(FILE_NAME);
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const SIMPLE: &str = "version = 1\n\n[[window]]\n\n  [[window.tab]]\n\n    [[window.tab.pane]]\n    \
                      run = [\"just\", \"watch\"]\n";

#[test]
fn the_nearest_file_wins() {
    let s = Scratch::new("nearest");
    let outer = s.dir("src");
    let inner = s.dir("src/api/cmd/server");
    let outer_file = s.file(&outer, SIMPLE);
    assert_eq!(find(&inner, &s.home), Some(outer_file.clone()));
    let api = s.home.join("src/api");
    let api_file = s.file(&api, SIMPLE);
    assert_eq!(find(&inner, &s.home), Some(api_file.clone()));
    // The start folder itself is searched.
    assert_eq!(find(&api, &s.home), Some(api_file));
    assert_eq!(find(&outer, &s.home), Some(outer_file));
}

#[test]
fn a_folder_without_the_file_is_passed_by() {
    let s = Scratch::new("passed");
    let outer = s.dir("src");
    let inner = s.dir("src/api");
    let outer_file = s.file(&outer, SIMPLE);
    // A `.<DIR_NAME>` folder without a layout file in it.
    std::fs::create_dir_all(inner.join(dot_folder())).unwrap();
    assert_eq!(find(&inner, &s.home), Some(outer_file));
}

#[test]
fn the_home_folder_and_what_is_above_it_are_not_searched() {
    let s = Scratch::new("home");
    // A file in the home folder itself.
    s.file(&s.home, SIMPLE);
    let work = s.dir("work");
    assert_eq!(find(&work, &s.home), None);
    assert_eq!(find(&s.home, &s.home), None);
    // Above the home folder.
    let s = Scratch::new("above");
    s.file(&s.root, SIMPLE);
    let work = s.dir("work");
    assert_eq!(find(&work, &s.home), None);
}

#[test]
fn a_folder_outside_the_home_folder_is_not_searched() {
    let s = Scratch::new("outside");
    let elsewhere = s.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    s.file(&elsewhere, SIMPLE);
    assert_eq!(find(&elsewhere, &s.home), None);
    // A home folder that is the root would make everything a project.
    assert_eq!(find(&elsewhere, Path::new("/")), None);
    // A start that does not exist.
    assert_eq!(find(&s.home.join("gone"), &s.home), None);
}

#[test]
fn a_link_into_a_project_is_followed_to_where_it_leads() {
    // The start folder is made canonical first: a window in a link to a
    // project outside the home folder is outside it.
    let s = Scratch::new("startlink");
    let elsewhere = s.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    s.file(&elsewhere, SIMPLE);
    let link = s.home.join("linked");
    symlink(&elsewhere, &link).unwrap();
    assert_eq!(find(&link, &s.home), None);
}

#[test]
fn at_most_thirty_two_folders_are_searched() {
    let s = Scratch::new("levels");
    let top = s.dir("p");
    s.file(&top, SIMPLE);
    // `p` and 31 folders below it: 32 folders from the deepest to `p`.
    let mut deep = top.clone();
    for n in 0..(MAX_LEVELS - 1) {
        deep = deep.join(format!("{n}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    assert!(find(&deep, &s.home).is_some());
    let deeper = deep.join("one-more");
    std::fs::create_dir_all(&deeper).unwrap();
    assert_eq!(find(&deeper, &s.home), None);
}

#[test]
fn a_link_as_the_file_or_as_the_folder_is_never_offered() {
    let s = Scratch::new("links");
    let real = s.dir("real");
    let real_file = s.file(&real, SIMPLE);

    // The file is a link.
    let a = s.dir("a");
    std::fs::create_dir_all(a.join(dot_folder())).unwrap();
    symlink(&real_file, a.join(dot_folder()).join(FILE_NAME)).unwrap();
    assert_eq!(find(&a, &s.home), None);
    // A nearer link also ends the look: the file further up is not
    // offered either.
    let below = s.dir("real/below-a");
    std::fs::create_dir_all(below.join(dot_folder())).unwrap();
    symlink(&real_file, below.join(dot_folder()).join(FILE_NAME)).unwrap();
    assert_eq!(find(&below, &s.home), None);

    // The folder is a link.
    let b = s.dir("b");
    symlink(real.join(dot_folder()), b.join(dot_folder())).unwrap();
    assert_eq!(find(&b, &s.home), None);

    // Something else under the names.
    let c = s.dir("c");
    std::fs::write(c.join(dot_folder()), "not a folder").unwrap();
    assert_eq!(find(&c, &s.home), None);
    let d = s.dir("d");
    std::fs::create_dir_all(d.join(dot_folder()).join(FILE_NAME)).unwrap();
    assert_eq!(find(&d, &s.home), None);
}

#[test]
fn another_accounts_file_is_never_offered() {
    // A file of another owner needs root to make; the check is the same
    // comparison with an account the files do not belong to.
    let s = Scratch::new("owner");
    let p = s.dir("p");
    s.file(&p, SIMPLE);
    assert!(find_as(&p, &s.home, own_uid()).is_some());
    assert_eq!(find_as(&p, &s.home, own_uid().wrapping_add(1)), None);
}

#[test]
fn looking_reads_no_file_and_makes_nothing() {
    let s = Scratch::new("noeffect");
    let p = s.dir("p");
    let file = s.file(&p, SIMPLE);
    // A file nobody may read is still found: the look only asks about
    // the names.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let before: Vec<_> = walk(&s.root);
    let found = look(&p, &s.home, &s.folders.state).expect("found");
    assert_eq!(found.path, file);
    assert_eq!(found.shown, format!("~/p/{}/{FILE_NAME}", dot_folder()));
    assert_eq!(walk(&s.root), before, "the look changed a folder");
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        out.push(d.clone());
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                    stack.push(p);
                } else {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

#[test]
fn the_bar_shows_a_clean_short_path() {
    let home = Path::new("/home/u");
    assert_eq!(
        shown(Path::new("/home/u/src/api/.x/layout.toml"), home),
        "~/src/api/.x/layout.toml"
    );
    // Controls and direction marks go.
    assert_eq!(
        shown(Path::new("/home/u/a\u{1b}[31m\u{202e}b/l.toml"), home),
        "~/a[31mb/l.toml"
    );
    let long = format!("/home/u/{}/layout.toml", "d".repeat(200));
    let s = shown(Path::new(&long), home);
    assert_eq!(s.chars().count(), MAX_SHOWN_CHARS);
    assert!(s.starts_with('…') && s.ends_with("/layout.toml"), "{s}");
    assert_eq!(shown(Path::new("/srv/x"), home), "/srv/x");
}

// ------------------------------------------------------- the declined list

#[test]
fn a_declined_file_is_not_offered_and_the_list_is_private() {
    let s = Scratch::new("declined");
    let p = s.dir("p");
    let file = s.file(&p, SIMPLE);
    let state = s.root.join("fresh-state");
    let list = Declined::new(&state);
    assert!(!list.contains(&file));
    list.remember(&file).unwrap();
    assert!(list.contains(&file));
    assert_eq!(look(&p, &s.home, &state), None);
    let meta = std::fs::symlink_metadata(list.path()).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let folder = std::fs::symlink_metadata(&state).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);
    // The path is not stored in clear.
    let text = std::fs::read_to_string(list.path()).unwrap();
    assert!(!text.contains("home"), "{text}");
    // No temporary file is left.
    let left: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
}

#[test]
fn the_list_keeps_the_newest_entries() {
    let s = Scratch::new("bound");
    let list = Declined::new(&s.folders.state);
    let path = |n: usize| PathBuf::from(format!("/home/u/p{n}/.x/layout.toml"));
    for n in 0..(MAX_DECLINED + 10) {
        list.remember(&path(n)).unwrap();
    }
    assert_eq!(list.read().len(), MAX_DECLINED);
    for n in 0..10 {
        assert!(!list.contains(&path(n)), "{n} was kept");
    }
    for n in 10..(MAX_DECLINED + 10) {
        assert!(list.contains(&path(n)), "{n} was dropped");
    }
    // Declining again makes the entry the newest; nothing is doubled.
    list.remember(&path(10)).unwrap();
    list.remember(&path(MAX_DECLINED + 10)).unwrap();
    assert!(list.contains(&path(10)) && list.contains(&path(MAX_DECLINED + 10)));
    assert!(!list.contains(&path(11)));
    assert_eq!(list.read().len(), MAX_DECLINED);
}

#[test]
fn a_damaged_list_reads_as_empty() {
    let s = Scratch::new("damaged");
    let list = Declined::new(&s.folders.state);
    let file = PathBuf::from("/home/u/p/.x/layout.toml");
    list.remember(&file).unwrap();
    let good = std::fs::read(list.path()).unwrap();
    let write = |bytes: &[u8], mode: u32| {
        let _ = std::fs::remove_file(list.path());
        std::fs::write(list.path(), bytes).unwrap();
        std::fs::set_permissions(list.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    write(&good, 0o600);
    assert!(list.contains(&file));
    // A line that is not 64 hexadecimal digits.
    let mut bad = good.clone();
    bad.extend_from_slice(b"zz\n");
    write(&bad, 0o600);
    assert!(!list.contains(&file));
    // Upper case, a missing digit, bytes that are not text.
    write(&good.to_ascii_uppercase(), 0o600);
    assert!(!list.contains(&file));
    write(&good[1..], 0o600);
    assert!(!list.contains(&file));
    write(&[0xff, 0xfe, b'\n'], 0o600);
    assert!(!list.contains(&file));
    // Open to other users.
    write(&good, 0o644);
    assert!(!list.contains(&file));
    // Too large.
    let mut huge = good.clone();
    while huge.len() as u64 <= MAX_DECLINED_BYTES {
        huge.extend_from_slice(&good);
    }
    write(&huge, 0o600);
    assert!(!list.contains(&file));
    // Too many lines within the size.
    let many = good.repeat(MAX_DECLINED + 1);
    write(&many, 0o600);
    assert!(!list.contains(&file));
    // A link to a good list.
    let elsewhere = s.root.join("good-list");
    std::fs::write(&elsewhere, &good).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _ = std::fs::remove_file(list.path());
    symlink(&elsewhere, list.path()).unwrap();
    assert!(!list.contains(&file));
    // A write replaces the link, never what it points at.
    list.remember(&file).unwrap();
    assert!(list.contains(&file));
    assert!(
        !std::fs::symlink_metadata(list.path())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&elsewhere).unwrap(), good);
    // An empty list is a list.
    write(b"", 0o600);
    assert!(list.read().is_empty());
}

// ------------------------------------------------------------- "Open"

#[test]
fn open_reads_the_file_and_asks_until_it_is_trusted() {
    let s = Scratch::new("prepare");
    let p = s.dir("src/api");
    let file = s.file(&p, SIMPLE);
    let none = |_: &str| None;
    let Prepared::Ask { path, key, summary } = prepare(&file, &s.folders, &none) else {
        panic!("an untrusted file is asked about");
    };
    assert_eq!(path, file);
    assert_eq!(key, TrustKey::new(&file, SIMPLE.as_bytes()));
    assert!(summary.contains("\"just\" \"watch\""), "{summary}");
    assert!(summary.contains("not found on PATH"), "{summary}");
    trust(&s.folders.state, &key).unwrap();
    assert_eq!(
        prepare(&file, &s.folders, &none),
        Prepared::Trusted {
            path: file.clone(),
            hash: layout_trust::sha256(SIMPLE.as_bytes()),
        }
    );
    // An edited file asks again.
    let edited = format!("{SIMPLE}# one more line\n");
    std::fs::write(&file, &edited).unwrap();
    match prepare(&file, &s.folders, &none) {
        Prepared::Ask { key, .. } => {
            assert_eq!(key.file_hash, layout_trust::sha256(edited.as_bytes()))
        }
        other => panic!("an edited file is asked about again: {other:?}"),
    }
}

#[test]
fn a_file_with_a_fault_is_not_asked_about() {
    let s = Scratch::new("fault");
    let p = s.dir("p");
    let file = s.file(&p, "version = 1\n[[window]]\nunknown = 3\n");
    let none = |_: &str| None;
    assert_eq!(
        prepare(&file, &s.folders, &none),
        Prepared::Fault { path: file.clone() }
    );
    let gone = p.join("gone.toml");
    assert_eq!(
        prepare(&gone, &s.folders, &none),
        Prepared::Fault { path: gone.clone() }
    );
    let text = fault_text(&file);
    assert!(text.contains(" layout apply --check "), "{text}");
    assert!(text.contains(crabitty_brand::BINARY_NAME), "{text}");
}

#[test]
fn the_summary_holds_no_control_character_but_line_breaks() {
    let s = Scratch::new("hostile");
    let p = s.dir("p");
    let text = "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n\
                run = [\"sh\", \"-c\", \"echo \\u001b]52;c;eA==\\u0007 \\u202e \\u2028 ok\"]\n";
    let file = s.file(&p, text);
    let none = |_: &str| None;
    let Prepared::Ask { summary, .. } = prepare(&file, &s.folders, &none) else {
        panic!("asked about");
    };
    assert!(
        summary.chars().all(|c| c == '\n' || !c.is_control()),
        "{summary:?}"
    );
    assert!(
        !summary
            .chars()
            .any(|c| layout::is_never_raw(c) && c != '\n'),
        "{summary:?}"
    );
    assert!(summary.contains("\\u{1b}"), "{summary}");
}

#[test]
fn a_trust_list_that_cannot_be_used_says_so() {
    let s = Scratch::new("trustlist");
    let p = s.dir("p");
    let file = s.file(&p, SIMPLE);
    let store = s.folders.state.join(layout_trust::STORE_FILE);
    std::fs::write(&store, b"junk").unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644)).unwrap();
    let none = |_: &str| None;
    assert!(matches!(
        prepare(&file, &s.folders, &none),
        Prepared::TrustList { .. }
    ));
}

#[test]
fn the_offer_names_the_file_and_the_buttons() {
    assert_eq!(
        offer_title("~/src/api/.x/layout.toml"),
        "Open the layout file ~/src/api/.x/layout.toml?"
    );
    assert_eq!(
        [OFFER_OPEN, OFFER_LATER, OFFER_NEVER],
        ["Open", "Not Now", "Don't Offer Here"]
    );
    assert_eq!([TRUST_CANCEL, TRUST_OPEN], ["Cancel", "Trust and Open"]);
}
