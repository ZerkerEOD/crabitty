//! Recording real programs into corpus cases (ADR 0118, report 18).
//!
//! `record` runs a program on the PTY bridge, with an engine on the other
//! side so that programs which query the terminal get answers, types the keys
//! of a session script, and writes everything the program printed, byte for
//! byte, as `stream.bin`, plus a `case.toml` with a checkpoint at every step
//! and the session script itself as `record.toml` (so the recording can be
//! redone).
//!
//! Privacy: recordings are committed, so the program runs with an empty
//! environment, a scratch `HOME` and working directory under the system temp
//! directory, a neutral prompt, and only the files the script creates. Before
//! anything is written, the bytes are scanned for the user name, the host
//! name and the real home directory; any hit aborts the recording.
//!
//! ```toml
//! # record.toml
//! program = "vim"
//! args = ["-u", "NONE", "-N", "notes.txt"]
//! cols = 80
//! rows = 24
//! idle_ms = 300
//! description = "..."
//! tags = ["recorded", "vim"]
//! [env]
//! PS1 = "$ "
//! [[file]]
//! path = "notes.txt"
//! text = "line one\n"
//! [[step]]
//! checkpoint = "start"      # optional: checkpoint at the current offset
//! send = "iHello\\e"        # optional: keys, escape language of vttest::unescape
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::pty::{Bridge, Pace, Program};
use crate::vttest::unescape;
use crate::{BoxError, EngineKind};
use hermitty_vt_core::Size;

/// A file created in the scratch directory before the program starts.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScratchFile {
    /// Relative path inside the scratch directory.
    pub path: String,
    /// Contents.
    pub text: String,
}

/// One step of a session.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Checkpoint name, taken after the program went quiet and before `send`.
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// Keys to type.
    #[serde(default)]
    pub send: Option<String>,
    /// Extra wait before this step, in milliseconds (for programs that redraw
    /// on a timer).
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

/// A session script (`record.toml`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    /// Program (looked up on the clean `PATH`).
    pub program: String,
    /// Arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Terminal width.
    pub cols: u16,
    /// Terminal height.
    pub rows: u16,
    /// Quiet period that ends a step, in milliseconds.
    #[serde(default = "default_idle")]
    pub idle_ms: u64,
    /// Upper bound per step, in milliseconds.
    #[serde(default = "default_step")]
    pub step_ms: u64,
    /// Case description.
    pub description: String,
    /// Case tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Extra environment (on top of the neutral base).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Files to create first.
    #[serde(default, rename = "file")]
    pub files: Vec<ScratchFile>,
    /// Steps.
    #[serde(rename = "step")]
    pub steps: Vec<Step>,
}

fn default_idle() -> u64 {
    300
}

fn default_step() -> u64 {
    5000
}

/// Loads and checks a session script.
pub fn load_session(path: &Path) -> Result<Session, BoxError> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let s: Session = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    for st in &s.steps {
        if let Some(k) = &st.send {
            unescape(k)?;
        }
    }
    for f in &s.files {
        if f.path.contains("..") || f.path.starts_with('/') {
            return Err(format!("scratch file path {:?} must be relative", f.path).into());
        }
    }
    Ok(s)
}

/// Strings that must not appear in a recording: user name, host name, home
/// directory (each only if at least 3 bytes, to avoid absurd matches).
pub fn private_markers() -> Vec<String> {
    let mut v = Vec::new();
    for var in ["USER", "LOGNAME", "HOME"] {
        if let Ok(s) = std::env::var(var) {
            v.push(s);
        }
    }
    for p in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(s) = fs::read_to_string(p) {
            v.push(s.trim().to_string());
        }
    }
    v.retain(|s| s.len() >= 3);
    v.sort();
    v.dedup();
    v
}

/// Returns each marker found in `bytes` (case-insensitive).
pub fn scan_private(bytes: &[u8], markers: &[String]) -> Vec<String> {
    let hay = String::from_utf8_lossy(bytes).to_lowercase();
    markers
        .iter()
        .filter(|m| hay.contains(&m.to_lowercase()))
        .cloned()
        .collect()
}

/// Result of a recording.
#[derive(Debug)]
pub struct Recording {
    /// Raw program output.
    pub stream: Vec<u8>,
    /// Checkpoints: name and byte offset.
    pub checkpoints: Vec<(String, usize)>,
    /// Engine that answered the program's queries.
    pub engine: String,
}

/// Runs a session against `kind` and returns the recording.
pub fn record(session: &Session, kind: EngineKind) -> Result<Recording, BoxError> {
    if !crate::pty::SUPPORTED {
        return Err("the PTY bridge is not available on this platform".into());
    }
    let size = Size::new(session.cols, session.rows);
    let mut engine = kind
        .build(size)?
        .ok_or("engine unavailable (fetch the oracle first)")?;
    // A fixed, neutral scratch path, so recordings do not carry a random or
    // personal path.
    let scratch = std::env::temp_dir().join("vt-rec");
    if scratch.exists() {
        fs::remove_dir_all(&scratch)?;
    }
    let home = scratch.join("home");
    let work = scratch.join("work");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&work)?;
    for f in &session.files {
        let p = work.join(&f.path);
        if let Some(d) = p.parent() {
            fs::create_dir_all(d)?;
        }
        fs::write(p, &f.text)?;
    }
    let program = crate::externals::which(&session.program)
        .filter(|p| p.starts_with("/usr/bin") || p.starts_with("/bin"))
        .or_else(|| {
            ["/usr/bin", "/bin"]
                .iter()
                .map(|d| PathBuf::from(d).join(&session.program))
                .find(|p| p.is_file())
        })
        .ok_or_else(|| format!("{} is not installed in /usr/bin or /bin", session.program))?;
    let mut prog = Program::new(program);
    prog.args = session.args.iter().map(Into::into).collect();
    prog.env_clear = true;
    let base = [
        ("PATH", "/usr/bin:/bin".to_string()),
        ("HOME", home.display().to_string()),
        ("TERM", "xterm-256color".to_string()),
        ("LANG", "C.UTF-8".to_string()),
        ("USER", "user".to_string()),
        ("LOGNAME", "user".to_string()),
        ("SHELL", "/bin/sh".to_string()),
        ("PS1", "$ ".to_string()),
        ("TZ", "UTC".to_string()),
    ];
    for (k, v) in base {
        prog = prog.env(k, v);
    }
    for (k, v) in &session.env {
        prog = prog.env(k, v);
    }
    prog.cwd = Some(work.clone());
    let pace = Pace::new(
        Duration::from_millis(session.idle_ms),
        Duration::from_millis(session.step_ms),
    );
    let mut bridge = Bridge::spawn(&prog, size)?;
    let mut checkpoints = Vec::new();
    for st in &session.steps {
        if let Some(ms) = st.wait_ms {
            bridge.run_until_idle(
                engine.as_mut(),
                Pace::new(Duration::from_millis(ms), Duration::from_millis(ms)),
            )?;
        }
        bridge.run_until_idle(engine.as_mut(), pace)?;
        if let Some(name) = &st.checkpoint {
            checkpoints.push((name.clone(), bridge.transcript().len()));
        }
        if let Some(k) = &st.send {
            bridge.send(&unescape(k)?);
        }
    }
    bridge.run_until_exit(engine.as_mut(), Duration::from_millis(session.step_ms))?;
    let stream = bridge.transcript().to_vec();
    bridge.kill();
    fs::remove_dir_all(&scratch).ok();
    Ok(Recording {
        stream,
        checkpoints,
        engine: engine.name().to_string(),
    })
}

fn q(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04X}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Writes the recording as corpus case `id` in `dir` (refuses if any private
/// marker is found), copying the session script next to it.
pub fn write_case(
    dir: &Path,
    id: &str,
    session_path: &Path,
    session: &Session,
    rec: &Recording,
    tool_versions: &str,
) -> Result<(), BoxError> {
    let hits = scan_private(&rec.stream, &private_markers());
    if !hits.is_empty() {
        return Err(format!(
            "recording contains private data ({}: {:?}); nothing written",
            hits.len(),
            hits
        )
        .into());
    }
    if rec.stream.len() > crate::corpus::MAX_STREAM {
        return Err(format!("recording is {} bytes; limit 1 MiB", rec.stream.len()).into());
    }
    fs::create_dir_all(dir)?;
    fs::write(dir.join("stream.bin"), &rec.stream)?;
    fs::copy(session_path, dir.join("record.toml"))?;
    let mut s = String::new();
    let _ = writeln!(s, "schema = 1");
    let _ = writeln!(s, "id = {}", q(id));
    let _ = writeln!(s, "description = {}", q(&session.description));
    let _ = writeln!(s, "cols = {}", session.cols);
    let _ = writeln!(s, "rows = {}", session.rows);
    let _ = writeln!(
        s,
        "provenance = {}",
        q(&format!(
            "recorded with `vt-conformance record` from {} {}, scratch HOME and neutral environment, \
             queries answered by {}; session script in record.toml; scanned for user, host and home \
             names before commit",
            session.program, tool_versions, rec.engine
        ))
    );
    let _ = writeln!(
        s,
        "licence = {}",
        q("Apache-2.0 (session script); program output recorded for testing")
    );
    let tags: Vec<String> = session.tags.iter().map(|t| q(t)).collect();
    let _ = writeln!(s, "tags = [{}]", tags.join(", "));
    let _ = writeln!(s, "oracle = true");
    let mut last = 0;
    for (name, at) in &rec.checkpoints {
        if *at < last || *at == rec.stream.len() && name == "end" {
            continue;
        }
        last = *at;
        let _ = write!(
            s,
            "\n[[event]]\nat = {at}\nkind = \"checkpoint\"\nname = {}\n",
            q(name)
        );
    }
    fs::write(dir.join("case.toml"), s)?;
    // Re-load to prove the case is valid.
    crate::corpus::Case::load(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_finds_markers_case_insensitively() {
        let m = vec!["Alice".to_string(), "box01".to_string()];
        assert_eq!(
            scan_private(b"hello ALICE@x", &m),
            vec!["Alice".to_string()]
        );
        assert!(scan_private(b"nothing here", &m).is_empty());
    }

    #[test]
    fn committed_sessions_parse() {
        let root = crate::corpus::default_corpus_dir().join("recorded");
        let Ok(rd) = fs::read_dir(&root) else { return };
        for e in rd.flatten() {
            let p = e.path().join("record.toml");
            if p.is_file() {
                load_session(&p).unwrap();
            }
        }
    }
}
