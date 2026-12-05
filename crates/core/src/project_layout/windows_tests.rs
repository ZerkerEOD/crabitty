//! Tests of the look for a project's layout file on Windows: real folders
//! and real reparse points. Every file is in a folder of its own under the
//! system's temporary folder, which plays the home folder: nothing here
//! reads the account's folders. A test that needs a link the system does
//! not let this account make prints `SKIPPED:` and checks the rest.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

/// A pretend home folder with a state folder beside it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "project-layout-win-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let state = root.join("state");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        Self { root, home, state }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let d = self.home.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file(&self, project: &Path) -> PathBuf {
        let folder = project.join(dot_folder());
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(FILE_NAME);
        std::fs::write(&path, "version = 1\n").unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A junction at `link` that leads to the folder `target` (`mklink /J`
/// needs no privilege). `false` when the system refused.
fn junction(link: &Path, target: &Path) -> bool {
    Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap()
}

// Broken: a file not found from a folder below it, a home folder whose
// name differs only in case taken as another folder, or the home folder
// itself searched, would fail.
#[test]
fn the_nearest_file_is_found_with_windows_rules_for_paths() {
    let s = Scratch::new("nearest");
    let project = s.dir("src\\app");
    let deep = s.dir("src\\app\\cmd\\server");
    let file = s.file(&project);
    assert_eq!(find(&deep, &s.home), Some(canonical(&file)));
    // The home folder named in another case is the same folder.
    let upper = PathBuf::from(s.home.to_string_lossy().to_uppercase());
    assert_eq!(find(&deep, &upper), Some(canonical(&file)));
    // A file in the home folder itself is never offered.
    let at_home = s.file(&s.home);
    assert!(at_home.exists());
    assert_eq!(find(&s.home, &s.home), None);
    let lone = s.dir("lone");
    assert_eq!(find(&lone, &s.home), None);
    // A folder outside the home folder is not searched.
    let outside = s.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    s.file(&outside);
    assert_eq!(find(&outside, &s.home), None);
}

// Broken: a `.<DIR_NAME>` folder that is a junction, or a file that is a
// symbolic link, being offered would fail.
#[test]
fn a_reparse_point_as_the_folder_or_as_the_file_is_never_offered() {
    let s = Scratch::new("links");
    let real = s.root.join("elsewhere");
    std::fs::create_dir_all(&real).unwrap();
    let real_file = s.file(&real);
    let a = s.dir("a");
    if junction(&a.join(dot_folder()), &real.join(dot_folder())) {
        assert!(a.join(dot_folder()).join(FILE_NAME).exists());
        assert_eq!(find(&a, &s.home), None);
        println!("OBSERVED: a junction as the folder is not offered");
    } else {
        println!("SKIPPED: this account cannot make a junction");
    }
    let b = s.dir("b");
    std::fs::create_dir_all(b.join(dot_folder())).unwrap();
    match std::os::windows::fs::symlink_file(&real_file, b.join(dot_folder()).join(FILE_NAME)) {
        Ok(()) => {
            assert_eq!(find(&b, &s.home), None);
            println!("OBSERVED: a symbolic link as the file is not offered");
        }
        Err(e) => println!("SKIPPED: no symbolic link can be made here: {e}"),
    }
}

// Broken: a declined file offered again, the list not kept, the bar
// showing the long-form prefix, or a list behind a link being read,
// would fail.
#[test]
fn a_declined_file_is_not_offered_and_the_bar_shows_a_plain_path() {
    let s = Scratch::new("declined");
    let project = s.dir("work");
    s.file(&project);
    let found = look(&project, &s.home, &s.state).unwrap();
    assert!(found.shown.starts_with("~\\"), "{}", found.shown);
    assert!(!found.shown.contains("\\\\?\\"), "{}", found.shown);
    assert!(
        found
            .shown
            .ends_with(&format!("{}\\{FILE_NAME}", dot_folder()))
    );
    let list = Declined::new(&s.state);
    list.remember(&found.path).unwrap();
    assert!(list.contains(&found.path));
    assert_eq!(look(&project, &s.home, &s.state), None);
    // Nothing but the list is left behind by its write.
    assert_eq!(std::fs::read_dir(&s.state).unwrap().count(), 1);
    // A list that is a link reads as empty.
    let other = Scratch::new("declined-link");
    let target = other.root.join("list");
    std::fs::copy(list.path(), &target).unwrap();
    let linked = Declined::new(&other.state);
    match std::os::windows::fs::symlink_file(&target, linked.path()) {
        Ok(()) => {
            assert!(!linked.contains(&found.path));
            println!("OBSERVED: a list behind a symbolic link reads as empty");
        }
        Err(e) => println!("SKIPPED: no symbolic link can be made here: {e}"),
    }
}

// Broken: a sentence that names the file with the long-form prefix, or
// with its backslashes doubled (a run showed the path escaped as a Rust
// string), would fail.
#[test]
fn a_sentence_names_the_file_without_the_long_form_prefix() {
    let text = fault_text(Path::new(r"\\?\C:\Users\Dana\work\.x\layout.toml"));
    assert!(
        text.contains(r"C:\Users\Dana\work\.x\layout.toml"),
        "{text}"
    );
    assert!(!text.contains(r"\\?\"), "{text}");
    let late = late_text(Path::new(r"\\?\C:\w\layout.toml"));
    assert!(!late.contains(r"\\?\"), "{late}");
}
