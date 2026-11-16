//! Profile resolution (daily-driver spec sections 8.1, 8.3, 8.4 and 6.4):
//! user profiles, detected profiles, hiding, replacing, the default
//! profile and the palette's `new_tab:<id>` entries.

use hermitty_config::Config;
use hermitty_config::model::Profile;
use hermitty_config::profile::UnknownProfile;
use hermitty_core::profile::{
    Detected, ShellKind, entries, offered, palette_entries, resolve, resolve_default,
};

fn detected() -> Vec<Detected> {
    let d = |id: &str, kind, title: &str, program: &str| Detected {
        id: id.into(),
        kind,
        profile: Profile {
            title: Some(title.into()),
            program: Some(program.into()),
            ..Profile::default()
        },
    };
    vec![
        d(
            "auto:shell:/usr/bin/zsh",
            ShellKind::Zsh,
            "zsh",
            "/usr/bin/zsh",
        ),
        d(
            "auto:shell:/usr/bin/fish",
            ShellKind::Fish,
            "fish",
            "/usr/bin/fish",
        ),
        d(
            "auto:cmd",
            ShellKind::Cmd,
            "Command Prompt",
            r"C:\Windows\system32\cmd.exe",
        ),
    ]
}

fn config() -> Config {
    let mut c = Config::default();
    c.font.size = 11.0;
    c.profile.insert(
        "work".into(),
        Profile {
            title: Some("Work".into()),
            program: Some("/usr/bin/bash".into()),
            font_size: Some(14.0),
            shell_integration: Some(false),
            ..Profile::default()
        },
    );
    c.profile.insert(
        "secret".into(),
        Profile {
            hidden: true,
            program: Some("/usr/bin/zsh".into()),
            ..Profile::default()
        },
    );
    c
}

#[test]
fn user_and_detected_profiles_resolve() {
    let c = config();
    let d = detected();
    let r = resolve(&c, "work", &d).unwrap();
    assert_eq!(r.shell.program.as_deref(), Some("/usr/bin/bash"));
    assert_eq!(r.font.size, 14.0);
    assert!(!r.shell_integration.enabled);
    let r = resolve(&c, "auto:shell:/usr/bin/fish", &d).unwrap();
    assert_eq!(r.shell.program.as_deref(), Some("/usr/bin/fish"));
    assert_eq!(
        r.font.size, 11.0,
        "a detected profile changes only its keys"
    );
    // Hidden user profiles still resolve by name.
    assert!(resolve(&c, "secret", &d).is_ok());
    assert_eq!(
        resolve(&c, "nope", &d).unwrap_err(),
        UnknownProfile("nope".into())
    );
}

#[test]
fn hiding_replacing_and_turning_detection_off() {
    let mut c = config();
    let d = detected();
    c.profile_detection.hidden = vec!["auto:cmd".into()];
    c.profile.insert(
        "auto:shell:/usr/bin/zsh".into(),
        Profile {
            title: Some("My zsh".into()),
            program: Some("/usr/bin/zsh".into()),
            args: Some(vec!["-l".into()]),
            ..Profile::default()
        },
    );
    let ids: Vec<&str> = offered(&c, &d).iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["auto:shell:/usr/bin/fish"]);
    assert!(
        resolve(&c, "auto:cmd", &d).is_err(),
        "hidden detected ids are gone"
    );
    let r = resolve(&c, "auto:shell:/usr/bin/zsh", &d).unwrap();
    assert_eq!(
        r.shell.args,
        ["-l"],
        "the user profile replaces the detected one"
    );

    c.profile_detection.enabled = false;
    assert!(offered(&c, &d).is_empty());
    assert!(resolve(&c, "auto:shell:/usr/bin/fish", &d).is_err());
}

#[test]
fn default_profile() {
    let mut c = config();
    let d = detected();
    assert_eq!(resolve_default(&c, &d), c, "unset: [shell]");
    c.default_profile = Some("work".into());
    assert_eq!(resolve_default(&c, &d).font.size, 14.0);
    c.default_profile = Some("auto:shell:/usr/bin/fish".into());
    assert_eq!(
        resolve_default(&c, &d).shell.program.as_deref(),
        Some("/usr/bin/fish")
    );
    // Not detected yet (empty cache): falls back to [shell].
    assert_eq!(resolve_default(&c, &[]).shell.program, None);
    c.default_profile = Some("typo".into());
    assert_eq!(resolve_default(&c, &d).shell.program, None);
}

#[test]
fn menu_entries_and_palette() {
    let c = config();
    let d = detected();
    let e = entries(&c, &d);
    let ids: Vec<&str> = e.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "secret",
            "work",
            "auto:shell:/usr/bin/zsh",
            "auto:shell:/usr/bin/fish",
            "auto:cmd"
        ]
    );
    assert!(e[0].hidden && !e[0].detected);
    assert_eq!(e[0].title, "secret", "no title: the name");
    assert_eq!(e[1].title, "Work");
    assert_eq!(e[1].kind, ShellKind::Bash);
    assert!(e[2].detected);

    let p = palette_entries(&e);
    let actions: Vec<&str> = p.iter().map(|x| x.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "new_tab:work",
            "new_tab:auto:shell:/usr/bin/zsh",
            "new_tab:auto:shell:/usr/bin/fish",
            "new_tab:auto:cmd"
        ],
        "hidden profiles are left out"
    );
    assert_eq!(p[0].title, "New tab: Work");
    assert_eq!(p[0].keywords, "/usr/bin/bash");
    assert_eq!(p[0].category, hermitty_core::action::Category::Tab);
    for x in &p {
        assert_eq!(x.action.id(), "new_tab");
    }
}
