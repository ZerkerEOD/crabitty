//! What each capability means to the user (spec 7.1 risk classes; the
//! sentences are ours). Scopes come from the manifest and are shown
//! sanitised and cut.

use hermitty_core::plugin_ui::sanitize_line;
use hermitty_plugin_api::{Capability, Risk};

/// Longest scope list shown in one line, characters.
const SCOPE: usize = 160;

fn scope(items: &[String]) -> String {
    sanitize_line(&items.join(", "), SCOPE)
}

/// One sentence: what the plugin may do with `cap`.
pub fn describe(cap: &Capability) -> String {
    match cap {
        Capability::UiNotify => "Show desktop notifications".into(),
        Capability::UiStatus => "Show its items in the tab bar".into(),
        Capability::UiPrompt => "Ask you questions in the command palette and in dialogs".into(),
        Capability::UiPanel => "Open its own windows".into(),
        Capability::UiFileDialog => {
            "Ask you to choose a file, then read or write only the file you choose".into()
        }
        Capability::ClipboardWrite => "Put text on the clipboard".into(),
        Capability::ClipboardRead => "Read the clipboard".into(),
        Capability::TerminalInfo => {
            "See your terminals: titles, folders and the names of running programs".into()
        }
        Capability::TerminalCommands => {
            "See every command you run, with its folder and exit status".into()
        }
        Capability::ScrollbackRead => {
            "Read everything shown in your terminals, including their history".into()
        }
        Capability::TerminalRecord => {
            "Record the output of terminals you switch recording on for".into()
        }
        Capability::PtyWrite { any: false } => "Type into the terminals it opened".into(),
        Capability::PtyWrite { any: true } => {
            "Type into any of your terminals, which can run any command as you".into()
        }
        Capability::PaneOpen { executables } if executables.is_empty() => {
            "Open new terminals with its profiles".into()
        }
        Capability::PaneOpen { executables } => {
            format!("Open new terminals running: {}", scope(executables))
        }
        Capability::Profiles => "Add entries to the new-tab menu".into(),
        Capability::Secrets => "Keep its own passwords and tokens in the system keychain".into(),
        Capability::Net { patterns } => format!("Connect to: {}", scope(patterns)),
        Capability::FsRead { globs } => format!("Read these files: {}", scope(globs)),
        Capability::FsWrite { globs } => format!("Change these files: {}", scope(globs)),
        Capability::ProcessSpawn { programs } => {
            format!("Run these programs: {}", scope(programs))
        }
        Capability::AgentSock => "Let the programs it runs use your SSH agent".into(),
        Capability::EventsRead { patterns } => {
            format!("See these events: {}", scope(patterns))
        }
        Capability::EventsEmit => "Raise events of its own that rules can notify you about".into(),
        Capability::TerminalProcesses => {
            "See the process ids of the programs running in your terminals".into()
        }
        Capability::NetConnect { targets } => {
            format!("Open network connections to: {}", scope(targets))
        }
        Capability::PluginsCapabilityLog => {
            "See which plugins used risky permissions, and when".into()
        }
    }
}

/// The risk as a word for badges.
pub fn risk_label(risk: Risk) -> &'static str {
    match risk {
        Risk::Low => "low risk",
        Risk::Medium => "medium risk",
        Risk::High => "high risk",
    }
}

/// A second sentence for high-risk capabilities: what could go wrong and
/// what the user will see.
pub fn warning(cap: &Capability) -> Option<String> {
    if cap.risk() != Risk::High {
        return None;
    }
    let mut s = match cap {
        Capability::ScrollbackRead | Capability::TerminalRecord => {
            "Passwords or tokens shown in a terminal could be read.".to_owned()
        }
        Capability::TerminalCommands => "Secrets typed on a command line could be read.".to_owned(),
        Capability::PtyWrite { .. } => "Typed text runs as if you typed it.".to_owned(),
        Capability::ClipboardRead => {
            "The clipboard often holds passwords; you are asked each session.".to_owned()
        }
        Capability::FsRead { .. } | Capability::FsWrite { .. } => {
            "Only the files listed; never the application's own folders.".to_owned()
        }
        Capability::ProcessSpawn { .. } | Capability::AgentSock => {
            "Programs run with your rights.".to_owned()
        }
        Capability::EventsRead { .. } => {
            "Events can carry command lines and output you saw.".to_owned()
        }
        Capability::NetConnect { .. } => {
            "It can send anything it can read to these servers.".to_owned()
        }
        _ => String::new(),
    };
    if cap.has_indicator() {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str("A red indicator shows in the tab bar while it is used.");
    }
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_capability_has_words_and_high_ones_warn() {
        let all = [
            "ui.notify",
            "ui.status",
            "ui.prompt",
            "ui.panel",
            "ui.file-dialog",
            "clipboard.write",
            "clipboard.read",
            "terminal.info",
            "terminal.commands",
            "scrollback.read",
            "terminal.record",
            "pty.write",
            "pty.write:any",
            "pane.open",
            "pane.open:ssh",
            "profiles",
            "secrets",
            "net:https://api.example.com/*",
            "fs.read:~/.ssh/config",
            "fs.write:~/.ssh/config.d/x.conf",
            "process.spawn:ssh,ssh-keygen",
            "agent.sock",
        ];
        for s in all {
            let c = Capability::parse(s).unwrap();
            assert!(!describe(&c).is_empty(), "{s}");
            assert_eq!(warning(&c).is_some(), c.risk() == Risk::High, "{s}");
            if c.has_indicator() {
                assert!(warning(&c).unwrap().contains("indicator"), "{s}");
            }
        }
        let net = Capability::parse("net:https://a.example/*,https://b.example/*").unwrap();
        assert_eq!(
            describe(&net),
            "Connect to: https://a.example/*, https://b.example/*"
        );
    }
}
