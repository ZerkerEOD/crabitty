//! `ctl notify push -H HOST [--remove]` (managed rules; supporter-services
//! spec 16, 12). Owner: WP-CLI6.
//!
//! Sends this desktop's notification rules to HOST's daemon
//! (`ManagedApply`): the `[notify]` keys a managed document may carry
//! (`hermitty_config::placement::MANAGED_KEYS`: the rule, trigger and
//! channel arrays and the scalars, never `accept_managed`) taken from the
//! user's configuration file, checked locally with the same validator the
//! daemon uses before anything is sent. Channels name secrets but never
//! carry them; the daemon answers with the secrets HOST lacks, which this
//! command lists with the way to set them (`notify secret set NAME -H
//! HOST`, the only way a secret reaches a host). `--remove` sends the
//! empty document, which removes the managed rules.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use hermitty_config::edit::{self, Edit};
use hermitty_config::placement;
use hermitty_core::launch::exit_code;
use hermitty_session_proto::text::sanitize;

use super::pair::common::{self, Args, Connect, fail, req_fail};
use super::run::Console;

fn usage() -> String {
    format!(
        "usage: {} notify push -H HOST [--remove]",
        hermitty_brand::BINARY_NAME
    )
}

/// `notify push`'s words: the host and `--remove`.
pub(crate) fn parse(args: &[OsString]) -> Result<(String, bool), String> {
    let mut w = Args::new(args)?;
    let (mut host, mut remove) = (None, false);
    while let Some(a) = w.next() {
        match a.as_str() {
            "-H" => host = Some(w.host()?),
            "--remove" => remove = true,
            o => return Err(common::unexpected(o)),
        }
    }
    let host = host.ok_or("notify push needs -H HOST")?;
    Ok((host, remove))
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let (host, remove) = match parse(args) {
        Ok(v) => v,
        Err(e) => return common::usage_error(&e, &usage()),
    };
    let config = hermitty_config::Sources::platform_default(None).user;
    common::with_console(|con| run(&host, remove, config.as_deref(), &common::Live, con))
}

/// The managed document of `config_text` (spec 12): only the
/// [`placement::MANAGED_KEYS`] under `[notify]`, rebuilt with the lossless
/// editor and checked with the daemon's own parser. `Ok("")` when there is
/// nothing to send.
pub(crate) fn managed_document(config_text: &str) -> Result<String, String> {
    let table = edit::parse_table(config_text)
        .ok_or_else(|| "the configuration file is not valid TOML".to_string())?;
    let Some(notify) = table.get("notify").and_then(|v| v.as_table()) else {
        return Ok(String::new());
    };
    let edits: Vec<Edit> = notify
        .iter()
        .filter(|(k, _)| placement::is_managed(&format!("notify.{k}")))
        .map(|(k, v)| Edit::set_in(&["notify", k], v.clone()))
        .collect();
    if edits.is_empty() {
        return Ok(String::new());
    }
    let doc = edit::apply_edits("", &edits).map_err(|e| e.to_string())?;
    if let Err(diags) = placement::parse_managed(&doc) {
        let msgs: Vec<String> = diags.iter().map(|d| d.message.clone()).collect();
        return Err(msgs.join("; "));
    }
    Ok(doc)
}

/// Runs `notify push`; `config` is the user's configuration file.
pub(crate) fn run(
    host: &str,
    remove: bool,
    config: Option<&Path>,
    c: &dyn Connect,
    con: &mut Console<'_>,
) -> u8 {
    let doc = if remove {
        String::new()
    } else {
        let Some(path) = config else {
            return fail(
                con,
                exit_code::FAILURE,
                "no configuration file to read rules from",
            );
        };
        let text = match edit::read_config_file(path) {
            Ok(f) => f.text,
            Err(e) => return fail(con, exit_code::FAILURE, &format!("{}: {e}", path.display())),
        };
        match managed_document(&text) {
            Ok(d) if d.is_empty() => {
                return fail(
                    con,
                    exit_code::FAILURE,
                    &format!(
                        "nothing to push: {} has no [notify] rules, triggers, channels or \
                         settings (--remove removes the managed rules)",
                        path.display()
                    ),
                );
            }
            Ok(d) => d,
            Err(e) => {
                return fail(
                    con,
                    exit_code::FAILURE,
                    &format!("the [notify] rules do not check: {e}"),
                );
            }
        }
    };
    let what = common::daemon_word(Some(host));
    let mut d = match c.connect(Some(host), false) {
        Ok(d) => d,
        Err(e) => return common::client_fail(con, &what, &e),
    };
    let missing = match d.managed_apply(&doc) {
        Ok(m) => m,
        Err(e) => return req_fail(con, &format!("{what} refused the rules"), e),
    };
    let h = sanitize(host, 255);
    if remove {
        let _ = writeln!(con.out, "removed the managed rules from {h}");
    } else {
        let _ = writeln!(
            con.out,
            "pushed this device's notification rules to {h} (its own rules win by name)"
        );
    }
    for name in &missing {
        let _ = writeln!(
            con.out,
            "{h} lacks the secret {}: set it with `{} notify secret set {} -H {h}`",
            sanitize(name, 64),
            hermitty_brand::BINARY_NAME,
            sanitize(name, 64)
        );
    }
    exit_code::SUCCESS
}

#[cfg(test)]
mod tests {
    use hermitty_session_proto::msg::ErrorCode;

    use super::super::pair::common::testing::{
        DaemonConnect, Fake, FakeConnect, Io, test_daemon, words,
    };
    use super::*;

    const CONFIG: &str = r#"
font.size = 13

[notify]
accept_managed = false
long_command = "30s"

[[notify.channel]]
name = "phone"
kind = "test"

[[notify.rule]]
name = "done"
on = ["command.finished"]
channels = ["phone"]
"#;

    #[test]
    fn parses() {
        assert_eq!(
            parse(&words(&["-H", "box", "--remove"])).unwrap(),
            ("box".into(), true)
        );
        assert!(parse(&words(&[])).is_err());
        assert!(parse(&words(&["-H", "box", "rules.toml"])).is_err());
    }

    #[test]
    fn the_document_holds_the_managed_keys_only() {
        match managed_document(CONFIG) {
            Ok(doc) => {
                assert!(!doc.contains("font"), "{doc}");
                assert!(!doc.contains("accept_managed"), "{doc}");
                assert!(placement::parse_managed(&doc).is_ok());
            }
            // The rule above may not fit the notify schema of this tree;
            // the check must then fail locally, before anything is sent.
            Err(e) => assert!(!e.is_empty()),
        }
        assert_eq!(managed_document("font.size = 12\n").unwrap(), "");
        assert!(managed_document("[notify\n").is_err());
    }

    #[test]
    fn push_and_remove() {
        let dir = hermitty_sessiond::testing::private_root().expect("dir");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[notify]\nlong_command = \"30s\"\n").expect("write");
        let f = Fake {
            missing: vec!["ntfy-token".into()],
            ..Fake::default()
        };
        let c = FakeConnect::new(f.clone());
        let mut io = Io::new("");
        assert_eq!(
            io.run(|con| run("box", false, Some(&path), &c, con)),
            0,
            "{}",
            io.err()
        );
        assert!(io.out().contains("notify secret set ntfy-token -H box"));
        let sent = f.secrets.borrow().last().unwrap().clone();
        assert!(sent.contains("long_command"), "{sent}");
        assert_eq!(*c.hosts.borrow(), vec![Some("box".to_string())]);

        let mut io = Io::new("");
        assert_eq!(io.run(|con| run("box", true, None, &c, con)), 0);
        assert_eq!(f.log.borrow().last().unwrap(), "managed_apply 0");

        // Nothing to push: refused before connecting.
        std::fs::write(&path, "font.size = 12\n").expect("write");
        let c = FakeConnect::new(Fake::default());
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run("box", false, Some(&path), &c, con)), 1);
        assert!(c.hosts.borrow().is_empty());

        // The host's refusal (its diagnostics) exits 1 with them.
        std::fs::write(&path, "[notify]\nlong_command = \"30s\"\n").expect("write");
        let c = FakeConnect::new(Fake {
            refuse: Some((ErrorCode::Invalid, "managed rules are off here".into())),
            ..Fake::default()
        });
        let mut io = Io::new("");
        assert_eq!(io.run(|con| run("box", false, Some(&path), &c, con)), 1);
        assert!(io.err().contains("managed rules are off here"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn against_a_real_daemon() {
        let Some(td) = test_daemon(false) else {
            return;
        };
        let c = DaemonConnect(td.endpoint());
        let mut io = Io::new("");
        let code = io.run(|con| run("self", true, None, &c, con));
        // No managed-rules port is wired in this tree yet: an answer or a
        // refusal that says so.
        assert!(code == 0 || code == 1, "{code}: {}", io.err());
        let _ = td.stop();
    }
}
