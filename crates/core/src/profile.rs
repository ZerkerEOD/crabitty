//! Detected shells offered as profiles (`docs/specs/daily-driver.md`
//! section 8.3).
//!
//! Detection never runs before the first frame. It runs on a background
//! thread after the first frame, and its result is cached (next to the
//! startup cache) so menus are complete at once on the next start. The
//! default profile needs no detection: it is `[shell]`, or a user profile,
//! or a detected id resolved from the cache, falling back to `[shell]`.
//!
//! Detected profiles become [`Profile`](hermitty_config::model::Profile)s
//! with stable ids (`auto:...`), so they resolve exactly like user
//! profiles; a user profile whose table name equals a detected id replaces
//! it.
//!
//! **Skeleton status.** Types fixed; [`detect`] returns an empty list until
//! work package WP-P.

use hermitty_config::model::Profile;

/// What kind of shell a profile runs (also picks the integration script).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShellKind {
    /// bash (Linux, Git Bash on Windows).
    Bash,
    /// zsh.
    Zsh,
    /// fish.
    Fish,
    /// PowerShell 7 (`pwsh`).
    Pwsh,
    /// Windows PowerShell 5.1 (`powershell.exe`).
    WindowsPowerShell,
    /// nushell.
    Nu,
    /// cmd.exe.
    Cmd,
    /// A WSL distribution (`wsl.exe -d NAME`); the shell inside is unknown.
    Wsl,
    /// Anything else (`/bin/sh`, dash, ksh, tcsh, xonsh, ...).
    Other,
}

impl ShellKind {
    /// Classifies a program by its file name (without directories or
    /// `.exe`, case-insensitive on Windows).
    pub fn from_program(program: &str) -> Self {
        let base = program
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(program)
            .trim_start_matches('-');
        let lower = base.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        match stem {
            "bash" => Self::Bash,
            "zsh" => Self::Zsh,
            "fish" => Self::Fish,
            "pwsh" | "pwsh-preview" => Self::Pwsh,
            "powershell" => Self::WindowsPowerShell,
            "nu" => Self::Nu,
            "cmd" => Self::Cmd,
            "wsl" => Self::Wsl,
            _ => Self::Other,
        }
    }
}

/// One detected shell.
#[derive(Clone, Debug, PartialEq)]
pub struct Detected {
    /// Stable id: `auto:<kind>` or `auto:<kind>:<detail>`, for example
    /// `auto:pwsh`, `auto:wsl:Ubuntu-24.04`, `auto:shell:/usr/bin/zsh`.
    pub id: String,
    /// Kind.
    pub kind: ShellKind,
    /// The profile it stands for (title, program, args).
    pub profile: Profile,
}

/// Finds the shells installed for this user (spec section 8.3: Linux
/// `/etc/shells` and the login shell; Windows PowerShell 7, Windows
/// PowerShell, cmd, Git Bash and every WSL distribution). Blocking; call
/// it on a background thread.
///
/// Skeleton: empty.
pub fn detect() -> Vec<Detected> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_from_programs() {
        assert_eq!(ShellKind::from_program("/usr/bin/zsh"), ShellKind::Zsh);
        assert_eq!(ShellKind::from_program("-bash"), ShellKind::Bash);
        assert_eq!(
            ShellKind::from_program(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            ShellKind::Pwsh
        );
        assert_eq!(
            ShellKind::from_program("POWERSHELL.EXE"),
            ShellKind::WindowsPowerShell
        );
        assert_eq!(ShellKind::from_program("/bin/dash"), ShellKind::Other);
    }
}
