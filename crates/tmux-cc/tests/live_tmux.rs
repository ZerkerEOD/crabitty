//! A live check against a real tmux, run only when `tmux -V` reports 3.2
//! or later (docs/specs/remote-sessions.md 23.5 item 7). tmux is not
//! installed on the development machine or the CI host today, so this
//! skips with a message there. The server runs on a private socket in a
//! temporary directory with no configuration file, and is killed at the
//! end; nothing touches the user's tmux.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hermitty_tmux_cc::{Commands, ControlParser, Notification, ServerModel, TmuxVersion};

fn tmux_version() -> Option<TmuxVersion> {
    let out = Command::new("tmux").arg("-V").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    // `tmux 3.4`
    TmuxVersion::parse(s.trim().strip_prefix("tmux ")?)
}

type Until<'a> = &'a dyn Fn(&[Notification]) -> bool;

/// Feeds tmux's output to the parser and model until `until` holds (or 10 s).
fn pump_until(
    rx: &mpsc::Receiver<Vec<u8>>,
    p: &mut ControlParser,
    m: &mut ServerModel,
    seen: &mut Vec<Notification>,
    until: Until<'_>,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(b) = rx.recv_timeout(Duration::from_millis(100)) {
            for n in p.feed(&b).expect("tmux output parses") {
                m.apply(&n);
                seen.push(n);
            }
        }
        if until(seen) {
            return true;
        }
    }
    false
}

/// As `hermitty_sessiond::testing::skip` (this crate is below the daemon):
/// a `skipping:` line, and `<test>\t<why>` in the skip log the gate lists
/// (`<ENV_PREFIX>_TEST_SKIP_LOG`, `scripts/phase5/gate-skips.sh`).
fn skip(test: &str, why: &str) {
    eprintln!("skipping: {test}: {why}");
    let var = format!("{}_TEST_SKIP_LOG", hermitty_brand::ENV_PREFIX);
    if let Some(p) = std::env::var_os(var) {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = writeln!(f, "{test}\t{}", why.replace(['\n', '\t'], " "));
        }
    }
}

#[test]
fn live_control_mode_round_trip() {
    let Some(v) = tmux_version().filter(|v| v.supported()) else {
        skip(
            "live_tmux::live_control_mode_round_trip",
            "no tmux 3.2 or later on PATH (live control-mode test)",
        );
        return;
    };
    let dir = std::env::temp_dir().join(format!("tmux-cc-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("sock");
    let mut child = Command::new("tmux")
        .arg("-S")
        .arg(&sock)
        .args([
            "-f",
            "/dev/null",
            "-C",
            "new-session",
            "-x",
            "80",
            "-y",
            "24",
        ])
        .env("TMUX_TMPDIR", &dir)
        .env_remove("TMUX")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tmux");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut p = ControlParser::new();
    let mut m = ServerModel::new();
    let mut seen = Vec::new();
    // The startup reply and the session.
    assert!(pump_until(&rx, &mut p, &mut m, &mut seen, &|s| s
        .iter()
        .any(|n| matches!(n, Notification::SessionChanged { .. }))));
    let c = Commands::new(Some(v));
    let q = c.query_version();
    p.expect(q.expect).unwrap();
    stdin.write_all(q.line.as_bytes()).unwrap();
    assert!(pump_until(&rx, &mut p, &mut m, &mut seen, &|s| {
        s.iter().any(
        |n| matches!(n, Notification::Reply { lines, .. } if lines.len() == 1 && TmuxVersion::parse(&String::from_utf8_lossy(&lines[0])) == Some(v))
    )
    }));
    let session = m.attached_id().unwrap();
    let lw = c.list_windows(session);
    p.expect(lw.expect).unwrap();
    stdin.write_all(lw.line.as_bytes()).unwrap();
    // Find the pane and split it.
    assert!(pump_until(&rx, &mut p, &mut m, &mut seen, &|s| s
        .iter()
        .filter(|n| matches!(n, Notification::Reply { .. }))
        .count()
        >= 3));
    let window_lines = seen
        .iter()
        .rev()
        .find_map(|n| match n {
            Notification::Reply { lines, .. } => Some(lines.clone()),
            _ => None,
        })
        .unwrap();
    m.load_windows(session, &window_lines).unwrap();
    let w = m.windows()[0].id;
    let pane = m.panes_of(w)[0].id;
    let split = c.split_window(pane, true);
    p.expect(split.expect).unwrap();
    stdin.write_all(split.line.as_bytes()).unwrap();
    assert!(pump_until(&rx, &mut p, &mut m, &mut seen, &|s| s
        .iter()
        .any(|n| matches!(n, Notification::LayoutChange { .. }))));
    assert_eq!(m.panes_of(w).len(), 2, "the split shows in the model");
    assert!(m.window(w).unwrap().tree.is_some(), "the layout converts");

    let _ = stdin.write_all(b"kill-server\n");
    drop(stdin);
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
