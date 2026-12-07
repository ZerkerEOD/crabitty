//! The help texts of the helper program: one screen for the program, one
//! for each command. Built from the tables in the module above, so that
//! the help lists what the program takes and nothing else.

use std::fmt::Write as _;
use std::path::PathBuf;

use super::{AuditAction, COMMANDS, PLUGIN_COMMANDS, me, shown};

/// The program's help: a line per command with what it is for, and one
/// example under it.
pub fn top_help() -> String {
    let me = me();
    let bin = crabitty_brand::BINARY_NAME;
    let mut s = format!(
        "{me}: the helper commands of {}.\n\nusage: {me} COMMAND [ARGS...]\n\ncommands:\n",
        crabitty_brand::PRODUCT_NAME
    );
    for c in COMMANDS {
        let _ = writeln!(s, "  {:<10} {}", c.word, c.what);
        let _ = writeln!(s, "  {:<10}   {me} {}", "", c.example);
    }
    let _ = write!(
        s,
        "\nEach command has its own help: {me} COMMAND --help.\n\
         {me} --version prints the version.\n\
         Sessions, the daemon and new windows are driven with {bin}: see {bin} --help.\n"
    );
    s
}

/// The help of `plugin`: every command a person uses, with what it does.
pub fn plugin_help() -> String {
    let me = me();
    let mut s = format!(
        "usage: {me} plugin COMMAND [ARGS...]\n\n\
         Installs, updates and manages plugins. The same commands are reached as\n\
         {} +plugin COMMAND.\n\ncommands:\n",
        crabitty_brand::BINARY_NAME
    );
    for (usage, what) in PLUGIN_COMMANDS {
        let _ = writeln!(s, "  {usage:<28} {what}");
    }
    let _ = write!(
        s,
        "\nexamples:\n  {me} plugin list\n  {me} plugin install ./my-plugin.{}\n",
        crabitty_brand::PLUGIN_PACKAGE_EXTENSION
    );
    s
}

/// The help of one plugin command (`plugin COMMAND --help`): its usage and
/// what it does, as a sentence.
pub fn plugin_command_help(usage: &str, what: &str) -> String {
    let mut chars = what.chars();
    let sentence = match chars.next() {
        Some(c) => format!("{}{}.", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    };
    format!("usage: {} plugin {usage}\n\n{sentence}\n", me())
}

/// The usage line of one audit command.
pub fn audit_usage(action: AuditAction) -> String {
    let me = me();
    match action {
        AuditAction::Verify => format!(
            "usage: {me} audit verify [FOLDER...] [--pubkey HEX | --pubkey-file FILE] \
             [--anchor SEQ:HASH] [--require-signed]"
        ),
        AuditAction::ScanRecordings => {
            format!("usage: {me} audit scan-recordings [FOLDER|FILE...] [--pattern REGEX]...")
        }
    }
}

/// The help of `audit`, with the default folders when they are known.
pub fn audit_help(folders: Option<&[PathBuf]>) -> String {
    let me = me();
    let verify = audit_usage(AuditAction::Verify);
    let scan = audit_usage(AuditAction::ScanRecordings);
    let scan = scan.trim_start_matches("usage: ");
    let mut s = format!(
        "{verify}\n       {scan}\n\n\
         Checks the audit log offline, without a window or the daemon. Without a folder,\n\
         both of the audit log's data folders are read (one that does not exist yet is left out):\n"
    );
    match folders {
        Some([window, daemon]) => {
            let _ = writeln!(
                s,
                "  {}\n      what your windows recorded",
                shown(&window.display().to_string())
            );
            let _ = writeln!(
                s,
                "  {}\n      what the daemon recorded",
                shown(&daemon.display().to_string())
            );
        }
        _ => s.push_str("  (not known here: there is no home folder, so name a folder)\n"),
    }
    let _ = write!(
        s,
        "\ncommands:\n\
         \x20 verify            check that each chain of the log is whole, and its signatures\n\
         \x20 scan-recordings   look in recordings for text a redaction rule matches that is not hidden\n\
         \noptions of verify (the first three with one folder or export file only):\n\
         \x20 --pubkey HEX         every signed record must carry this public key\n\
         \x20 --pubkey-file FILE   the same, with the key read from a file\n\
         \x20 --anchor SEQ:HASH    a checkpoint you noted outside the log, which it must still hold\n\
         \x20 --require-signed     an unsigned checkpoint counts as a break\n\
         \noptions of scan-recordings:\n\
         \x20 --pattern REGEX      look for this pattern too; give it once for each pattern\n\
         \nexit status: 0 when nothing is found, 1 when something is (a break, or text that is\n\
         not hidden), 2 on a usage or read error.\n\
         \nexamples:\n\
         \x20 {me} audit verify\n\
         \x20 {me} audit scan-recordings --pattern 'hunter[0-9]+'\n"
    );
    s
}

/// The usage line of `theme import`, `{me}` standing for the program.
pub const THEME_USAGE: &str = "usage: {me} theme import FILE [--name NAME] [--force]";

/// The help of `theme`.
pub fn theme_help() -> String {
    let me = me();
    let usage = THEME_USAGE.replace("{me}", me);
    format!(
        "{usage}\n\n\
         Turns a colour scheme of another terminal into a theme file in the themes folder\n\
         beside your settings, then prints each file written and what could not be carried\n\
         over. It reads iTerm2, base16 and base24, Windows Terminal, kitty, Alacritty and\n\
         Ghostty files. A theme that already has the name is replaced only with --force.\n\
         The same command is reached as {} +import-theme FILE.\n\
         \noptions:\n\
         \x20 --name NAME   the theme's name: lower-case words of letters and digits joined by -\n\
         \x20 --force       replace a theme that already has the name\n\
         \nexample:\n\
         \x20 {me} theme import Dracula.itermcolors --name dracula\n",
        crabitty_brand::BINARY_NAME
    )
}

/// The help of `terminfo`.
pub fn terminfo_help() -> String {
    let me = me();
    format!(
        "usage: {me} terminfo\n\n\
         Prints the terminal description ({term}) that tells programs what this terminal\n\
         can do. Programs on another computer need it there; install it with:\n\
         \x20 {me} terminfo | ssh HOST -- tic -x -\n\
         The same command is reached as {bin} +terminfo.\n",
        term = crabitty_brand::TERM_NAME,
        bin = crabitty_brand::BINARY_NAME
    )
}

/// The usage line of `config reference`, `{me}` standing for the program.
pub const CONFIG_USAGE: &str = "usage: {me} config reference [--system linux|macos|windows]";

/// The help of `config`.
pub fn config_help() -> String {
    let me = me();
    let usage = CONFIG_USAGE.replace("{me}", me);
    format!(
        "{usage}\n\n\
         Prints the reference config file: every setting written out as a comment beside its\n\
         default value, under the [section] it belongs to, with a line on what it does, then\n\
         every default key binding of a system and the actions that have no key. Without\n\
         --system it is this system's. Your own config file holds the same lines: {product}\n\
         adds the ones it lacks, as comments, when it opens the file for you or saves a\n\
         setting into it, and never changes a line of yours.\n\
         \noptions:\n\
         \x20 --system NAME   linux, macos or windows\n\
         \nexample:\n\
         \x20 {me} config reference --system macos\n",
        product = crabitty_brand::PRODUCT_NAME
    )
}
