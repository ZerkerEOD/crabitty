//! Profile resolution (daily-driver spec sections 8.1, 8.3, 8.4 and 6.4):
//! user profiles, detected profiles, hiding, the reserved prefix, the default
//! profile and the palette's `new_tab:<id>` entries.

use hermitty_config::model::Profile;
use hermitty_config::profile::UnknownProfile;
use hermitty_config::{Config, Layer};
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
fn hiding_and_turning_detection_off() {
    let mut c = config();
    let d = detected();
    c.profile_detection.hidden = vec!["auto:cmd".into()];
    let ids: Vec<&str> = offered(&c, &d).iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["auto:shell:/usr/bin/zsh", "auto:shell:/usr/bin/fish"]);
    assert!(
        resolve(&c, "auto:cmd", &d).is_err(),
        "hidden detected ids are gone"
    );

    c.profile_detection.enabled = false;
    assert!(offered(&c, &d).is_empty());
    assert!(resolve(&c, "auto:shell:/usr/bin/fish", &d).is_err());
}

/// The `auto:` prefix belongs to detection (spec 8.2, 8.3): the validator
/// refuses such a user profile name, and a `Config` built in code with one
/// still resolves the detected profile; the user table is never listed.
#[test]
fn a_user_profile_never_replaces_a_detected_id() {
    let text = "[profile.\"auto:shell:/usr/bin/zsh\"]\nprogram = \"/usr/bin/zsh\"\n";
    let messages: Vec<String> = match hermitty_config::parse_str(text, Layer::User) {
        Ok(l) => {
            assert!(
                !l.config.profile.contains_key("auto:shell:/usr/bin/zsh"),
                "the validator drops it"
            );
            l.warnings.into_iter().map(|d| d.message).collect()
        }
        Err(r) => r.diagnostics.into_iter().map(|d| d.message).collect(),
    };
    assert!(
        messages
            .iter()
            .any(|m| m.contains("must not start with `auto:`")),
        "{messages:?}"
    );

    let mut c = config();
    let d = detected();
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
    assert_eq!(
        ids,
        [
            "auto:shell:/usr/bin/zsh",
            "auto:shell:/usr/bin/fish",
            "auto:cmd"
        ]
    );
    let r = resolve(&c, "auto:shell:/usr/bin/zsh", &d).unwrap();
    assert!(
        r.shell.args.is_empty(),
        "the detected profile, not the table"
    );
    assert_eq!(
        entries(&c, &d)
            .iter()
            .filter(|e| e.id == "auto:shell:/usr/bin/zsh")
            .count(),
        1
    );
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
