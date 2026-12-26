//! What only a Mac can show of the screen: the folder it is opened at,
//! said as the system says it while the location is written another way;
//! editors and `gh` from Homebrew, which a window opened from the Finder
//! does not have in its `PATH`; and the product's programs found from both
//! places an application bundle can keep a plugin's program in.
#![cfg(target_os = "macos")]

mod screen_support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crabitty_plugin_repositories::PLUGIN_ID;
use crabitty_plugin_repositories::product::{Product, find_gh};
use crabitty_plugin_repositories::screen::open::Vars;
use screen_support::Scratch;
use screen_support::program::{Private, Program};

/// Two repositories in a group of the folder `code`.
fn filled(name: &str) -> Private {
    let p = Private::new(name);
    for r in ["alpha", "beta"] {
        let at = p.root.join("code").join("group").join(r);
        p.repository(&at, &format!("on-{r}"));
    }
    p
}

/// Opens the screen at `at` and waits until the cursor is on `beta`.
fn opens_on_beta(p: &Private, at: &Path) {
    println!("OBSERVED: opened at {at:?}");
    let program = Program::start(p, &["--at", &at.to_string_lossy()], 100, 30);
    program.shows("NAME");
    program.selected("beta");
    program.typed("q");
    assert_eq!(program.restored(), 0);
}

/// Broken, a press on the branch in the tab bar would open the screen on
/// the wrong row with "in no location": the terminal says the real path of
/// the repository, and the location is written through a link (`/var`,
/// `/tmp`, or one of the person's own).
#[test]
fn it_opens_on_the_repository_when_the_location_is_a_link() {
    let p = filled("maclink");
    let real = p.root.join("code");
    let short = real
        .to_str()
        .and_then(|r| r.strip_prefix("/private"))
        .map(PathBuf::from)
        .filter(|s| s.is_dir());
    let Some(short) = short else {
        println!("SKIPPED: {} is not behind a link", real.display());
        return;
    };
    p.config(&[&short], "", false);
    opens_on_beta(&p, &real.join("group").join("beta"));
}

/// Broken, the same for a location typed in other letter case than the
/// folder has on the disk.
#[test]
fn it_opens_on_the_repository_in_other_letter_case() {
    let p = filled("maccase");
    let typed = p.root.join("CODE");
    if !typed.is_dir() {
        println!("SKIPPED: this file system tells letter case apart");
        return;
    }
    p.config(&[&typed], "", false);
    opens_on_beta(&p, &p.root.join("code").join("group").join("beta"));
}

fn runs(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Broken, an editor installed with Homebrew would "not be found" in a
/// window opened from the Finder.
#[test]
fn programs_of_homebrew_are_found_without_a_path() {
    let vars = Vars {
        path: Some("/usr/bin:/bin".into()),
        ..Vars::default()
    };
    let mut tried = 0;
    for folder in ["/opt/homebrew/bin", "/usr/local/bin"].map(Path::new) {
        let names: Vec<OsString> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        println!("OBSERVED: {} holds {} names", folder.display(), names.len());
        // One that no folder before this one has.
        let only_here = names.into_iter().find(|n| {
            runs(&folder.join(n))
                && ["/usr/bin", "/bin", "/opt/homebrew/bin"]
                    .iter()
                    .all(|f| Path::new(f) == folder || !Path::new(f).join(n).exists())
        });
        let Some(name) = only_here else {
            println!("SKIPPED: no program of its own in {}", folder.display());
            continue;
        };
        println!("OBSERVED: looking for {name:?}");
        assert_eq!(vars.find(&name), Some(folder.join(&name)));
        tried += 1;
    }
    println!("OBSERVED: {tried} folders of Homebrew were tried");
    // What `PATH` has comes first, and a name nobody has is not found.
    assert_eq!(vars.find("sh".as_ref()), Some("/bin/sh".into()));
    assert_eq!(vars.find("no-such-program-here".as_ref()), None);
}

/// Broken, pull requests would never be shown in a window opened from the
/// Finder.
#[test]
fn gh_of_homebrew_is_found() {
    let there = ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"]
        .iter()
        .any(|p| runs(Path::new(p)));
    let found = find_gh();
    println!("OBSERVED: gh in Homebrew's folders: {there}; found: {found:?}");
    if there {
        assert!(found.is_some_and(|p| runs(&p)));
    } else {
        println!("SKIPPED: this Mac has no gh from Homebrew");
    }
}

/// Broken, the screen would open no tab and show no agents in the
/// installed application: it would not find the programs beside it in
/// `Contents/MacOS`, or would take those of another build from `PATH`.
#[test]
fn the_products_programs_are_found_from_a_bundle() {
    let t = Scratch::new("bundle");
    let program = |rel: &str| {
        use std::os::unix::fs::PermissionsExt as _;
        let p = t.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let (s, l) = (
        crabitty_brand::SESSION_BINARY_NAME,
        crabitty_brand::BINARY_NAME,
    );
    let session = program(&format!("X.app/Contents/MacOS/{s}"));
    let launcher = program(&format!("X.app/Contents/MacOS/{l}"));
    let other = program(&format!("other/{s}"));
    program(&format!("other/{l}"));
    let path = std::env::join_paths([other.parent().unwrap()]).unwrap();
    for place in ["Resources", "MacOS"] {
        let own = program(&format!(
            "X.app/Contents/{place}/plugins/{PLUGIN_ID}/bin/repositories"
        ));
        let found = Product::find_from(&[&own], Some(&path), std::env::consts::OS);
        assert_eq!(
            (found.session.as_ref(), found.launcher.as_ref()),
            (Some(&session), Some(&launcher)),
            "from Contents/{place}"
        );
    }
}
