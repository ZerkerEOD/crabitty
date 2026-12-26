//! Bodies of the cargo-fuzz targets (remote-sessions spec 23.4: every
//! parser of untrusted bytes), shared with the stable replay test
//! `tests/fuzz_replay.rs`. Each checks the parser's promises, not only
//! that it does not panic.

use crate::runs_schema::RunsRequest;
use crate::schema::{Entry, MAX_MESSAGE};
use crate::transcript::{Format, Lines, MAX_TEXT, Parsed, Ring};

fn transcript(format: Format, data: &[u8]) {
    // The bytes arrive in two appends split at a point the input chooses.
    let split = data
        .first()
        .map_or(0, |b| usize::from(*b) % (data.len() + 1));
    let mut lines = Lines::default();
    let mut ring = Ring::default();
    for part in [&data[..split], &data[split..]] {
        for line in lines.push(part) {
            let (p, meta) = format.parse(&line);
            if let Parsed::Entries(es) = &p {
                for e in es {
                    assert!(e.text.len() <= MAX_TEXT);
                    assert!(!e.text.chars().any(crate::sanitize::is_hidden));
                    assert!(e.tool.as_ref().is_none_or(|t| t.len() <= 64));
                }
            }
            if let Some(id) = &meta.session_id {
                assert!(crate::sanitize::valid_session_id(id));
            }
            if let Some(c) = &meta.cwd {
                assert!(crate::sanitize::valid_agent_path(c));
            }
            ring.take(p);
        }
    }
    // Whatever was kept goes over the channel within the cap per entry.
    for e in ring.since(0) {
        let mut e: Entry = e.clone();
        e.text = crate::sanitize::text(&e.text, crate::service::SEND_TEXT);
        assert!(serde_json::to_vec(&e).unwrap().len() < MAX_MESSAGE);
    }
}

/// `claude_transcript`: Claude Code session-file lines.
pub fn claude_transcript(data: &[u8]) {
    transcript(Format::Claude, data);
}

/// `codex_rollout`: Codex rollout lines.
pub fn codex_rollout(data: &[u8]) {
    transcript(Format::Codex, data);
}

/// `copilot_head`: the head of a Copilot CLI session file.
pub fn copilot_head(data: &[u8]) {
    let Some(m) = crate::copilot::read_head(data) else {
        return;
    };
    assert!(
        m.session_id
            .as_deref()
            .is_none_or(crate::sanitize::valid_session_id)
    );
    assert!(
        m.cwd
            .as_deref()
            .is_none_or(crate::sanitize::valid_agent_path)
    );
    assert!(m.time_ms.is_none_or(|t| t <= crate::time::MAX_MS));
}

/// `antigravity_map`: Antigravity's map of folders to conversations.
pub fn antigravity_map(data: &[u8]) {
    for (folder, id) in crate::antigravity::read_map(data).unwrap_or_default() {
        assert!(crate::sanitize::valid_agent_path(&folder));
        let argv = crate::cmdline::resume_argv(crate::schema::Agent::Antigravity, &id)
            .expect("an id that is kept can be resumed");
        assert!(!argv[2].starts_with('-'));
    }
}

/// `run_record`: the lines of the kept record of runs.
pub fn run_record(data: &[u8]) {
    let mut runs = std::collections::BTreeMap::new();
    for line in data.split(|b| *b == b'\n') {
        crate::runs::fold_line(&mut runs, line, 202_701);
    }
    for (id, r) in &runs {
        assert_eq!(id, &r.id);
        assert!(crate::sanitize::valid_session_id(id) && id.len() <= 64);
        assert!(crate::cmdline::valid_program(&r.agent));
        assert!(crate::sanitize::valid_agent_path(&r.cwd));
        assert!(r.sessions.len() <= crate::runs::MAX_SESSION_IDS);
        assert!(r.started_ms <= crate::time::MAX_MS);
        assert!(r.ended_ms.is_none_or(|e| e >= r.started_ms));
        assert_eq!(r.open(), r.ended_ms.is_none());
    }
}

/// `hook_json`: hook payloads (Claude Code on standard input, Codex as an
/// argument, read as a typed command line too), messages from clients of
/// both channels, and the settings files the
/// hook installation edits. The first byte selects which.
pub fn hook_json(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    match sel % 5 {
        0 => {
            if let Ok(e) = crate::hook::parse_claude(rest) {
                assert!(crate::sanitize::valid_session_id(&e.session_id));
                assert!(
                    e.transcript_path
                        .as_deref()
                        .is_none_or(crate::sanitize::valid_agent_path)
                );
                assert!(e.input_summary.as_ref().is_none_or(|s| s.len() <= 512));
            }
        }
        1 => {
            let arg = String::from_utf8_lossy(rest).into_owned();
            if let Some(p) = crate::cmdline::program_of(&arg) {
                assert!(crate::cmdline::valid_program(p));
            }
            if let Ok(e) = crate::hook::parse_codex(&["codex".into(), arg], b"") {
                assert!(crate::sanitize::valid_session_id(&e.session_id));
            }
        }
        2 => {
            if let Some(m) = crate::schema::ClientMsg::decode(rest) {
                // What decodes encodes again to the same message.
                assert_eq!(crate::schema::ClientMsg::decode(&m.encode()), Some(m));
            }
            if let Some(m) = RunsRequest::decode(rest) {
                assert_eq!(RunsRequest::decode(&m.encode()), Some(m.clone()));
                if let RunsRequest::Runs { under: Some(u), .. } = &m
                    && let Some(c) = crate::runs::components(u)
                {
                    assert!(crate::runs::is_under(u, &c), "a folder is under itself");
                }
            }
        }
        3 => {
            let p = crate::install::plan_claude(
                Some(rest),
                "/usr/bin/launcher",
                "io.example.agents",
                120,
                rest.len() % 2 == 0,
            );
            if let Some(new) = p.new {
                // An edited file is valid JSON and still an object.
                assert!(matches!(
                    crate::json::parse(&new),
                    Ok(crate::json::J::Obj(_))
                ));
            }
        }
        _ => {
            let p = crate::install::plan_codex(
                Some(rest),
                "/usr/bin/launcher",
                "io.example.agents",
                rest.len() % 2 == 0,
            );
            if let Some(new) = p.new {
                let text = String::from_utf8(new).expect("UTF-8");
                assert!(toml::from_str::<toml::Table>(&text).is_ok());
            }
        }
    }
}
