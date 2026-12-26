//! What each capability means to the user (spec 7.1 risk classes; the
//! sentences are ours). Scopes come from the manifest and are shown
//! sanitised and cut.

use crabitty_core::plugin_ui::sanitize_line;
use crabitty_plugin_api::{Capability, Risk};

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
            format!(
                "Open new terminals running: {}. They run as you, outside the plugin's sandbox",
                scope(executables)
            )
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
        Capability::WindowsRead => {
            "See your windows (their names, size, tabs, monitor and workspace) and the names of \
             your saved layouts"
                .into()
        }
        Capability::WindowsManage => {
            "Open windows and move them between monitors and workspaces, bring back the windows \
             from last time, open your saved layouts, and save the open windows as a layout (this \
             can replace one of yours)"
                .into()
        }
        Capability::SessionsCreate => {
            "Start sessions that run in the background without a window, with the program of one \
             of your profiles"
                .into()
        }
        Capability::UiView => "Show a view in a tab of the terminal window".into(),
        Capability::TerminalCapture => "Read the output of every command in every pane".into(),
        Capability::ProcessesList { names } => format!(
            "See which of these programs are running, in which folders: {}",
            scope(names)
        ),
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
        Capability::ScrollbackRead | Capability::TerminalRecord | Capability::TerminalCapture => {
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
        Capability::ProcessesList { .. } => {
            "Only programs with these names, and never what they were started with.".to_owned()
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
        // Broken, a person would allow programs in a pane believing them
        // to be held by the plugin's sandbox.
        let open = Capability::parse("pane.open:ssh,mosh").unwrap();
        assert_eq!(
            describe(&open),
            "Open new terminals running: ssh, mosh. They run as you, outside the plugin's sandbox"
        );
        let profiles = Capability::parse("pane.open").unwrap();
        assert_eq!(describe(&profiles), "Open new terminals with its profiles");
    }

    /// Every high-risk permission has a phrase for the indicator ("Audit
    /// Log is reading commands"), kept in the core where the indicator is
    /// drawn. The match lists every capability, so a new one does not
    /// compile until it is added to the list below.
    #[test]
    fn every_high_risk_permission_has_an_indicator_phrase() {
        use crabitty_core::plugin_ui::activity_phrase;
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
            "profiles",
            "secrets",
            "net:https://api.example.com/*",
            "fs.read:~/.ssh/config",
            "fs.write:~/.ssh/config.d/x.conf",
            "process.spawn:ssh",
            "agent.sock",
            "events.read:command.*",
            "events.emit",
            "terminal.processes",
            "net.connect:example.com:22",
            "plugins.capability-log",
            "windows.read",
            "windows.manage",
            "sessions.create",
            "ui.view",
            "terminal.capture",
            "processes.list:claude,codex",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for s in all {
            let c = Capability::parse(s).unwrap();
            seen.insert(listed(&c));
            if c.risk() == Risk::High {
                let phrase = activity_phrase(c.name());
                assert!(phrase.is_some(), "{s} has no indicator phrase");
                assert!(!phrase.unwrap().contains('.'), "{s}");
            }
        }
        assert_eq!(seen.len(), 31, "every capability kind is in the list");
        for s in [
            "windows.read",
            "windows.manage",
            "sessions.create",
            "ui.view",
        ] {
            let c = Capability::parse(s).unwrap();
            assert!(!describe(&c).is_empty(), "{s}");
            assert!(warning(&c).is_none(), "{s}");
        }
        let capture = Capability::parse("terminal.capture").unwrap();
        assert_eq!(
            describe(&capture),
            "Read the output of every command in every pane"
        );
        assert!(warning(&capture).is_some());
    }

    /// One number per capability kind; exhaustive on purpose.
    fn listed(c: &Capability) -> u8 {
        match c {
            Capability::UiNotify => 0,
            Capability::UiStatus => 1,
            Capability::UiPrompt => 2,
            Capability::UiPanel => 3,
            Capability::UiFileDialog => 4,
            Capability::ClipboardWrite => 5,
            Capability::ClipboardRead => 6,
            Capability::TerminalInfo => 7,
            Capability::TerminalCommands => 8,
            Capability::ScrollbackRead => 9,
            Capability::TerminalRecord => 10,
            Capability::PtyWrite { .. } => 11,
            Capability::PaneOpen { .. } => 12,
            Capability::Profiles => 13,
            Capability::Secrets => 14,
            Capability::Net { .. } => 15,
            Capability::FsRead { .. } => 16,
            Capability::FsWrite { .. } => 17,
            Capability::ProcessSpawn { .. } => 18,
            Capability::AgentSock => 19,
            Capability::EventsRead { .. } => 20,
            Capability::EventsEmit => 21,
            Capability::TerminalProcesses => 22,
            Capability::NetConnect { .. } => 23,
            Capability::PluginsCapabilityLog => 24,
            Capability::WindowsRead => 25,
            Capability::WindowsManage => 26,
            Capability::SessionsCreate => 27,
            Capability::UiView => 28,
            Capability::TerminalCapture => 29,
            Capability::ProcessesList { .. } => 30,
        }
    }
}
