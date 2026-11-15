//! vttest replay (ADR 0118, report 18): drive the pinned, unmodified vttest
//! through the PTY bridge with scripted keystrokes, snapshot the engine at
//! every pause, and compare the snapshots with golden files.
//!
//! The navigation script (`vttest/script.toml`) is our own data: which keys
//! to type at which menu prompt. Pauses that are not menu prompts ("Push
//! <RETURN>") are answered with a carriage return automatically. Nothing from
//! vttest's source is used; only its menus, prompts and command line (`vttest
//! 24x80.132`, man page `vttest.1`).
//!
//! Goldens live in `vttest/goldens/menu-NN/pause-NNN.txt`. They start as
//! candidates generated from the oracle and are marked UNREVIEWED in
//! `vttest/goldens/manifest.toml` until a human checks each screen against
//! vttest's on-screen instructions (spec section 13, item 2).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::externals::{self, Located};
use crate::pty::{Bridge, Pace, Program, Wait};
use crate::snapshot::Snapshot;
use crate::{BoxError, Engine, EngineKind};
use hermitty_vt_core::{CellState, CellWidth, Color, Screen, Size};

/// The committed vttest directory (`script.toml`, `goldens/`).
pub fn default_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("vttest")
}

/// One scripted top-level menu.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MenuScript {
    /// Main-menu item number.
    pub id: u8,
    /// vttest's title for the item (informational).
    pub title: String,
    /// Keys typed at successive menu prompts, starting at the main menu.
    /// Escapes: `\r`, `\n`, `\e`, `\t`, `\\`, `\xNN`. The menu run ends at the
    /// first menu prompt after the keys are used up.
    pub keys: Vec<String>,
    /// Upper bound on pauses (guards against loops).
    #[serde(default = "default_max_pauses")]
    pub max_pauses: usize,
    /// Why the menu is scripted the way it is (skipped items and so on).
    #[serde(default)]
    pub notes: String,
    /// Quiet period for this menu, overriding the script default (menus that
    /// read terminal reports need longer: vttest collects a reply until its
    /// input goes quiet, and an early RETURN would be read as part of it).
    #[serde(default)]
    pub idle_ms: Option<u64>,
}

/// Upper bound for one menu run, so a broken engine cannot stall a job.
const MENU_DEADLINE: Duration = Duration::from_secs(600);

fn default_max_pauses() -> usize {
    80
}

/// `vttest/script.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// Geometry argument for vttest, e.g. `24x80.132`.
    pub geometry: String,
    /// Text that identifies a menu prompt on screen.
    pub menu_prompt: String,
    /// Quiet period that counts as a pause, in milliseconds.
    pub idle_ms: u64,
    /// Upper bound for one pause, in milliseconds.
    pub step_ms: u64,
    /// Menus, in run order.
    #[serde(rename = "menu")]
    pub menus: Vec<MenuScript>,
}

/// Loads the script from `dir/script.toml`.
pub fn load_script(dir: &Path) -> Result<Script, BoxError> {
    let p = dir.join("script.toml");
    let text = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let s: Script = toml::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
    for m in &s.menus {
        if m.id == 5 {
            return Err("menu 5 (keyboard) is excluded by ADR 0118".into());
        }
        if m.keys.is_empty() {
            return Err(format!("menu {} has no keys", m.id).into());
        }
        for k in &m.keys {
            unescape(split_expect(k).1)?;
        }
    }
    Ok(s)
}

/// Splits an optional `[text]` prefix off a script key: the menu on screen
/// must contain `text` when the key is typed, so a script that falls out of
/// step stops instead of typing into the wrong menu.
pub fn split_expect(k: &str) -> (Option<&str>, &str) {
    if let Some(rest) = k.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return (Some(&rest[..end]), &rest[end + 1..]);
    }
    (None, k)
}

/// Decodes the small escape language used in scripts and recordings.
pub fn unescape(s: &str) -> Result<Vec<u8>, BoxError> {
    let mut out = Vec::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            let mut b = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            continue;
        }
        match it.next() {
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('t') => out.push(b'\t'),
            Some('e') => out.push(0x1b),
            Some('\\') => out.push(b'\\'),
            Some('x') => {
                let h: String = it.by_ref().take(2).collect();
                out.push(
                    u8::from_str_radix(&h, 16).map_err(|_| format!("bad \\x escape in {s:?}"))?,
                );
            }
            other => return Err(format!("bad escape \\{other:?} in {s:?}").into()),
        }
    }
    Ok(out)
}

// --- golden snapshot format --------------------------------------------------

fn attr_digit(c: &CellState) -> char {
    let a = &c.style.attributes;
    let mut v = 0u8;
    if a.bold {
        v |= 1;
    }
    if c.style.underline != hermitty_vt_core::Underline::None {
        v |= 2;
    }
    if a.blink {
        v |= 4;
    }
    if a.inverse {
        v |= 8;
    }
    if v == 0 {
        '.'
    } else {
        char::from_digit(u32::from(v), 16).unwrap_or('?')
    }
}

fn colour_char(c: Color) -> char {
    match c {
        Color::Default => '.',
        Color::Palette(n) if n < 16 => char::from_digit(u32::from(n), 16).unwrap_or('?'),
        _ => '*',
    }
}

/// Renders a snapshot as a reviewable golden: geometry, cursor, screen, the
/// text, and (only for rows that have any) rendition and colour layers.
///
/// Rendition digit: hex of bold=1, underline=2, blink=4, inverse=8; `.` none.
/// Colour layers: palette 0–15 as a hex digit, `.` default, `*` other.
pub fn render_golden(snap: &Snapshot) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "size {}x{}", snap.size.cols, snap.size.rows);
    let _ = writeln!(
        s,
        "cursor row {} col {}{}{}",
        snap.cursor.row,
        snap.cursor.col,
        if snap.cursor.visible { "" } else { " hidden" },
        if snap.cursor.pending_wrap {
            " pending-wrap"
        } else {
            ""
        }
    );
    let _ = writeln!(
        s,
        "screen {}",
        match snap.screen {
            Screen::Primary => "primary",
            Screen::Alternate => "alternate",
        }
    );
    s.push_str("text\n");
    for (r, row) in snap.rows.iter().enumerate() {
        let mut line = String::new();
        for cell in row.cells.iter().flatten() {
            if cell.width == CellWidth::Continuation {
                continue;
            }
            if cell.text.is_empty() {
                line.push(' ');
            } else {
                line.push_str(&cell.text);
            }
        }
        let _ = writeln!(
            s,
            "{r:02}{}|{}",
            if row.wrapped == Some(true) { "+" } else { " " },
            line.trim_end()
        );
    }
    type Layer = fn(&CellState) -> char;
    let layers: [(&str, Layer); 3] = [
        ("rendition", attr_digit),
        ("fg", |c| colour_char(c.style.fg)),
        ("bg", |c| colour_char(c.style.bg)),
    ];
    for (name, f) in layers {
        let mut rows = Vec::new();
        for (r, row) in snap.rows.iter().enumerate() {
            let line: String = row
                .cells
                .iter()
                .map(|c| c.as_ref().map_or('.', f))
                .collect();
            if line.chars().any(|ch| ch != '.') {
                rows.push(format!("{r:02} |{}", line.trim_end_matches('.')));
            }
        }
        if !rows.is_empty() {
            let _ = writeln!(s, "{name}");
            for l in rows {
                let _ = writeln!(s, "{l}");
            }
        }
    }
    s
}

// --- the driver --------------------------------------------------------------

/// Screens captured for one menu.
#[derive(Clone, Debug)]
pub struct MenuRun {
    /// Main-menu item.
    pub id: u8,
    /// One rendered golden per pause, in order.
    pub pauses: Vec<String>,
    /// Problems seen (deadline at a pause, program exit, pause cap).
    pub notes: Vec<String>,
}

/// Result of a replay.
#[derive(Clone, Debug)]
pub struct Replay {
    /// Engine name.
    pub engine: String,
    /// Per-menu captures.
    pub menus: Vec<MenuRun>,
}

fn is_menu(text: &str, prompt: &str) -> bool {
    text.contains(prompt)
}

/// Runs vttest against `kind` and captures every pause of the selected
/// menus (`only`: all scripted menus if empty). `Ok(Err(msg))` means vttest,
/// the engine or a PTY is not available here.
pub fn replay(
    kind: EngineKind,
    dir: &Path,
    only: &[u8],
    verbose: bool,
) -> Result<Result<Replay, String>, BoxError> {
    if !crate::pty::SUPPORTED {
        return Ok(Err(
            "the PTY bridge is not available on this platform".into()
        ));
    }
    let bin = match externals::vttest()? {
        Located::Ready(p) => p,
        Located::Absent(msg) => return Ok(Err(msg)),
    };
    let script = load_script(dir)?;
    let size = Size::new(80, 24);
    let mut menus = Vec::new();
    let mut engine_name = String::new();
    for m in script
        .menus
        .iter()
        .filter(|m| only.is_empty() || only.contains(&m.id))
    {
        // A fresh vttest and engine per menu, so one menu's failure cannot
        // shift every later golden.
        let Some(mut engine) = kind.build(size)? else {
            return Ok(Err("engine unavailable (fetch the oracle first)".into()));
        };
        engine_name = engine.name().to_string();
        let run = run_menu(&bin, &script, m, engine.as_mut(), verbose)?;
        menus.push(run);
    }
    Ok(Ok(Replay {
        engine: engine_name,
        menus,
    }))
}

fn run_menu(
    bin: &Path,
    script: &Script,
    m: &MenuScript,
    engine: &mut dyn Engine,
    verbose: bool,
) -> Result<MenuRun, BoxError> {
    let work = crate::esctest::scratch_dir("vttest")?;
    let mut prog = Program::new(bin).arg(&script.geometry);
    prog.env_clear = true;
    prog = prog
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "vt100")
        .env("LC_ALL", "C")
        .env("HOME", &work);
    prog.cwd = Some(work.clone());
    let pace = Pace::new(
        Duration::from_millis(m.idle_ms.unwrap_or(script.idle_ms)),
        Duration::from_millis(script.step_ms),
    );
    let mut bridge = Bridge::spawn(&prog, engine.size())?;
    let mut run = MenuRun {
        id: m.id,
        pauses: Vec::new(),
        notes: Vec::new(),
    };
    let mut keys = m.keys.iter();
    let mut started = false;
    let mut unstarted = 0;
    let t0 = Instant::now();
    loop {
        let mut w = bridge.run_until_idle(engine, pace)?;
        let mut snap = Snapshot::capture(engine);
        let mut text = snap.text();
        // A blank screen is vttest sleeping (after RIS or DECTST, a real
        // terminal needs time to reset), not a prompt. Wait for output, up
        // to `step_ms`, before answering, so the pause count does not depend
        // on timing.
        let blank_since = Instant::now();
        while w == Wait::Idle
            && text.trim().is_empty()
            && blank_since.elapsed() < Duration::from_millis(script.step_ms)
        {
            w = bridge.run_until_idle(engine, pace)?;
            snap = Snapshot::capture(engine);
            text = snap.text();
        }
        if w == Wait::Exited {
            run.notes.push("vttest exited".into());
            break;
        }
        if w == Wait::Deadline {
            run.notes.push(format!(
                "no pause within {} ms after pause {}",
                script.step_ms,
                run.pauses.len()
            ));
        }
        let menu = is_menu(&text, &script.menu_prompt);
        if started {
            run.pauses.push(render_golden(&snap));
            if verbose {
                eprintln!(
                    "--- menu {} pause {} ({:?}){}\n{text}",
                    m.id,
                    run.pauses.len(),
                    w,
                    if menu { " [menu prompt]" } else { "" }
                );
            }
        }
        if run.pauses.len() >= m.max_pauses {
            run.notes
                .push(format!("stopped at the pause cap {}", m.max_pauses));
            break;
        }
        if menu {
            match keys.next() {
                Some(k) => {
                    let (want, k) = split_expect(k);
                    if let Some(want) = want
                        && !text.contains(want)
                    {
                        run.notes.push(format!(
                            "script out of step at pause {}: expected a menu showing {want:?}",
                            run.pauses.len()
                        ));
                        break;
                    }
                    started = true;
                    bridge.send(&unescape(k)?);
                }
                None => break,
            }
        } else if started {
            bridge.send(b"\r");
        } else {
            // No main menu yet. An engine that cannot draw it (a stub) would
            // otherwise keep this loop going forever.
            unstarted += 1;
            if unstarted > 3 {
                run.notes
                    .push("the main menu never appeared on the engine's screen".into());
                break;
            }
            bridge.send(b"\r");
        }
        if t0.elapsed() > MENU_DEADLINE {
            run.notes.push(format!(
                "menu deadline of {} s reached",
                MENU_DEADLINE.as_secs()
            ));
            break;
        }
    }
    bridge.kill();
    fs::remove_dir_all(&work).ok();
    if verbose {
        eprintln!(
            "menu {}: {} pauses in {:.1} s; notes: {:?}",
            m.id,
            run.pauses.len(),
            t0.elapsed().as_secs_f64(),
            run.notes
        );
    }
    Ok(run)
}

// --- goldens -----------------------------------------------------------------

fn menu_dir(dir: &Path, id: u8) -> PathBuf {
    dir.join("goldens").join(format!("menu-{id:02}"))
}

/// Writes the goldens for every menu in `replay` (replacing the menu's
/// directory) and updates the manifest with `reviewed = false`.
pub fn bless(dir: &Path, replay: &Replay) -> Result<Vec<String>, BoxError> {
    let mut log = Vec::new();
    for m in &replay.menus {
        let md = menu_dir(dir, m.id);
        if md.exists() {
            fs::remove_dir_all(&md)?;
        }
        fs::create_dir_all(&md)?;
        for (i, p) in m.pauses.iter().enumerate() {
            fs::write(md.join(format!("pause-{:03}.txt", i + 1)), p)?;
        }
        log.push(format!(
            "menu {}: wrote {} goldens{}",
            m.id,
            m.pauses.len(),
            if m.notes.is_empty() {
                String::new()
            } else {
                format!(" (notes: {})", m.notes.join("; "))
            }
        ));
    }
    write_manifest(dir, replay)?;
    Ok(log)
}

/// `goldens/manifest.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// One entry per blessed menu.
    #[serde(default, rename = "menu")]
    pub menus: Vec<ManifestEntry>,
}

/// One menu's golden set.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestEntry {
    /// Main-menu item.
    pub id: u8,
    /// Number of pause files.
    pub pauses: usize,
    /// Engine that produced the goldens.
    pub source: String,
    /// `REVIEWED` when every pause is in `reviewed`, else `UNREVIEWED`.
    pub status: String,
    /// Reviewer and date of the latest review.
    #[serde(default)]
    pub reviewed_by: String,
    /// Notes from the capture run and the review.
    #[serde(default)]
    pub notes: String,
    /// Pauses (1-based, ascending) a person compared with vttest's on-screen
    /// description and the DEC documents. Every other pause is unreviewed.
    #[serde(default)]
    pub reviewed: Vec<usize>,
    /// Pauses whose golden was replaced by another engine's screen because
    /// the `source` engine's screen is wrong, each with the reason.
    #[serde(default, rename = "rebless")]
    pub reblessed: Vec<Rebless>,
}

/// One golden screen taken from another engine than the menu's `source`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rebless {
    /// Pause number (1-based).
    pub pause: usize,
    /// Engine whose screen the golden now holds.
    pub source: String,
    /// Why the original golden was wrong, with the specification reference.
    pub reason: String,
}

impl ManifestEntry {
    /// Status implied by `reviewed`.
    fn derived_status(&self) -> &'static str {
        if self.pauses > 0 && (1..=self.pauses).all(|p| self.reviewed.contains(&p)) {
            "REVIEWED"
        } else {
            "UNREVIEWED"
        }
    }

    /// One-line summary for `check`.
    pub fn review_summary(&self) -> String {
        format!(
            "{}, {}/{} reviewed, {} re-blessed",
            self.status,
            self.reviewed.len(),
            self.pauses,
            self.reblessed.len()
        )
    }
}

/// Loads the manifest (empty if absent).
pub fn load_manifest(dir: &Path) -> Result<Manifest, BoxError> {
    let p = dir.join("goldens").join("manifest.toml");
    if !p.is_file() {
        return Ok(Manifest::default());
    }
    Ok(toml::from_str(&fs::read_to_string(&p)?).map_err(|e| format!("{}: {e}", p.display()))?)
}

fn q(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', " ")
    )
}

fn write_manifest(dir: &Path, replay: &Replay) -> Result<(), BoxError> {
    let mut old = load_manifest(dir)?;
    for m in &replay.menus {
        old.menus.retain(|e| e.id != m.id);
        old.menus.push(ManifestEntry {
            id: m.id,
            pauses: m.pauses.len(),
            source: replay.engine.clone(),
            status: "UNREVIEWED".into(),
            reviewed_by: String::new(),
            notes: m.notes.join("; "),
            reviewed: Vec::new(),
            reblessed: Vec::new(),
        });
    }
    save_manifest(dir, &mut old)
}

/// Writes `manifest.toml`: menus sorted, review lists normalised, each
/// status derived from its review list.
fn save_manifest(dir: &Path, manifest: &mut Manifest) -> Result<(), BoxError> {
    manifest.menus.sort_by_key(|e| e.id);
    let mut s = String::from(concat!(
        "# vttest golden snapshots (ADR 0118; spec docs/specs/vt-core.md section 13 item 2).\n\
         #\n\
         # Each menu directory holds one file per pause, captured by\n\
         #   cargo run -p ",
        env!("CARGO_PKG_NAME"),
        " -- vttest bless --engine oracle\n\
         # Goldens generated from an engine are CANDIDATES. `reviewed` lists the pauses a\n\
         # person compared with vttest's on-screen description (`vttest review`); a menu is\n\
         # `REVIEWED` only when every pause is listed. A `[[menu.rebless]]` entry records a\n\
         # screen replaced from another engine (`vttest bless --pause`) and why the\n\
         # original was wrong, with the specification reference.\n\
         #\n\
         # The screens contain text that vttest prints (vttest is MIT-X11 licensed,\n\
         # Copyright 1996-2025 Thomas E. Dickey; Copyright 1983-1985 Per Lindberg).\n\
         # vttest itself is never copied here; it is fetched and built by fetch-externals.\n",
    ));
    for e in &mut manifest.menus {
        e.reviewed.sort_unstable();
        e.reviewed.dedup();
        let pauses = e.pauses;
        e.reviewed.retain(|p| (1..=pauses).contains(p));
        e.reblessed.sort_by_key(|r| r.pause);
        e.status = e.derived_status().into();
        let _ = write!(
            s,
            "\n[[menu]]\nid = {}\npauses = {}\nsource = {}\nstatus = {}\nreviewed_by = {}\nnotes = {}\n",
            e.id,
            e.pauses,
            q(&e.source),
            q(&e.status),
            q(&e.reviewed_by),
            q(&e.notes)
        );
        let list: Vec<String> = e.reviewed.iter().map(ToString::to_string).collect();
        let _ = writeln!(s, "reviewed = [{}]", list.join(", "));
        for r in &e.reblessed {
            let _ = write!(
                s,
                "\n[[menu.rebless]]\npause = {}\nsource = {}\nreason = {}\n",
                r.pause,
                q(&r.source),
                q(&r.reason)
            );
        }
    }
    fs::create_dir_all(dir.join("goldens"))?;
    fs::write(dir.join("goldens").join("manifest.toml"), s)?;
    Ok(())
}

/// Replaces the goldens of the given pauses with the screens from `replay`
/// (which must hold exactly that menu, with the goldens' pause count) and
/// records each reason in the manifest. A replaced pause leaves the
/// reviewed list until it is reviewed again.
pub fn rebless_pauses(
    dir: &Path,
    replay: &Replay,
    pauses: &[(usize, String)],
) -> Result<Vec<String>, BoxError> {
    let [m] = replay.menus.as_slice() else {
        return Err("bless --pause needs exactly one --menu".into());
    };
    let mut manifest = load_manifest(dir)?;
    let entry = manifest
        .menus
        .iter_mut()
        .find(|e| e.id == m.id)
        .ok_or("the menu has no goldens yet; bless the whole menu first")?;
    if m.pauses.len() != entry.pauses {
        return Err(format!(
            "the run has {} pauses, the goldens {}; re-bless the whole menu",
            m.pauses.len(),
            entry.pauses
        )
        .into());
    }
    let mut screens = Vec::new();
    for (pause, reason) in pauses {
        if reason.trim().is_empty() {
            return Err(format!(
                "pause {pause} needs a --reason (why the golden was wrong, with a spec)"
            )
            .into());
        }
        let screen = pause
            .checked_sub(1)
            .and_then(|i| m.pauses.get(i))
            .ok_or_else(|| format!("menu {} has no pause {pause}", m.id))?;
        screens.push((*pause, screen, reason));
    }
    let mut log = Vec::new();
    for (pause, screen, reason) in screens {
        fs::write(
            menu_dir(dir, m.id).join(format!("pause-{pause:03}.txt")),
            screen,
        )?;
        entry.reblessed.retain(|r| r.pause != pause);
        entry.reblessed.push(Rebless {
            pause,
            source: replay.engine.clone(),
            reason: reason.clone(),
        });
        entry.reviewed.retain(|&p| p != pause);
        log.push(format!(
            "menu {} pause {pause}: golden replaced from {}",
            m.id, replay.engine
        ));
    }
    save_manifest(dir, &mut manifest)?;
    Ok(log)
}

/// Records that a person reviewed `pauses` of `menu` against vttest's
/// on-screen description; `note` is appended to the menu's notes.
pub fn mark_reviewed(
    dir: &Path,
    menu: u8,
    pauses: &[usize],
    by: &str,
    note: Option<&str>,
) -> Result<String, BoxError> {
    if by.trim().is_empty() {
        return Err("review needs --by (reviewer and date)".into());
    }
    let mut manifest = load_manifest(dir)?;
    let entry = manifest
        .menus
        .iter_mut()
        .find(|e| e.id == menu)
        .ok_or_else(|| format!("menu {menu} has no goldens"))?;
    for &p in pauses {
        if !(1..=entry.pauses).contains(&p) {
            return Err(format!("menu {menu} has no pause {p}").into());
        }
        entry.reviewed.push(p);
    }
    entry.reviewed_by = by.to_string();
    if let Some(n) = note.filter(|n| !n.trim().is_empty()) {
        if entry.notes.is_empty() {
            entry.notes = n.to_string();
        } else {
            entry.notes = format!("{}; {n}", entry.notes);
        }
    }
    save_manifest(dir, &mut manifest)?;
    let summary = manifest
        .menus
        .iter()
        .find(|e| e.id == menu)
        .map_or_else(String::new, ManifestEntry::review_summary);
    Ok(format!("menu {menu}: {summary}"))
}

/// One mismatch between a replay and the goldens.
#[derive(Clone, Debug)]
pub struct Mismatch {
    /// Menu.
    pub menu: u8,
    /// Pause number (1-based); 0 for a pause-count difference.
    pub pause: usize,
    /// Human-readable detail (first differing lines).
    pub detail: String,
}

/// Compares a replay with the committed goldens.
pub fn check(dir: &Path, replay: &Replay) -> Result<Vec<Mismatch>, BoxError> {
    let mut out = Vec::new();
    for m in &replay.menus {
        let md = menu_dir(dir, m.id);
        if !md.is_dir() {
            out.push(Mismatch {
                menu: m.id,
                pause: 0,
                detail: "no goldens for this menu (run vttest bless)".into(),
            });
            continue;
        }
        let mut golden_count = 0;
        while md
            .join(format!("pause-{:03}.txt", golden_count + 1))
            .is_file()
        {
            golden_count += 1;
        }
        if golden_count != m.pauses.len() {
            out.push(Mismatch {
                menu: m.id,
                pause: 0,
                detail: format!("{} pauses, goldens have {golden_count}", m.pauses.len()),
            });
        }
        for (i, got) in m.pauses.iter().enumerate().take(golden_count) {
            let want = fs::read_to_string(md.join(format!("pause-{:03}.txt", i + 1)))?;
            if &want != got {
                out.push(Mismatch {
                    menu: m.id,
                    pause: i + 1,
                    detail: first_diff(&want, got),
                });
            }
        }
    }
    Ok(out)
}

fn first_diff(want: &str, got: &str) -> String {
    let (w, g): (Vec<&str>, Vec<&str>) = (want.lines().collect(), got.lines().collect());
    let mut s = String::new();
    let mut shown = 0;
    for i in 0..w.len().max(g.len()) {
        let (a, b) = (w.get(i).copied(), g.get(i).copied());
        if a != b {
            let _ = writeln!(
                s,
                "    line {}:\n      golden: {}\n      actual: {}",
                i + 1,
                a.unwrap_or("<none>"),
                b.unwrap_or("<none>")
            );
            shown += 1;
            if shown == 4 {
                s.push_str("    ...\n");
                break;
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape_works() {
        assert_eq!(unescape("1\\r").unwrap(), b"1\r");
        assert_eq!(unescape("\\e[A\\x00\\\\").unwrap(), b"\x1b[A\x00\\");
        assert!(unescape("\\q").is_err());
        assert!(unescape("\\xZZ").is_err());
    }

    #[test]
    fn committed_script_is_valid() {
        let s = load_script(&default_dir()).unwrap();
        let ids: Vec<u8> = s.menus.iter().map(|m| m.id).collect();
        assert!(!ids.contains(&5), "menu 5 is excluded");
        assert!(ids.contains(&1) && ids.contains(&2) && ids.contains(&3));
    }

    #[test]
    fn manifest_parses_and_counts_match_files() {
        let dir = default_dir();
        let m = load_manifest(&dir).unwrap();
        for e in &m.menus {
            assert_eq!(e.status, e.derived_status(), "menu {} status", e.id);
            let md = menu_dir(&dir, e.id);
            let files = fs::read_dir(&md).unwrap().count();
            assert_eq!(files, e.pauses, "menu {} file count", e.id);
            assert!(
                e.reviewed.windows(2).all(|w| w[0] < w[1]),
                "menu {} reviewed list sorted and unique",
                e.id
            );
            for &p in &e.reviewed {
                assert!((1..=e.pauses).contains(&p), "menu {} pause {p}", e.id);
            }
            for r in &e.reblessed {
                assert!((1..=e.pauses).contains(&r.pause), "menu {}", e.id);
                assert!(
                    !r.reason.trim().is_empty(),
                    "menu {} pause {}",
                    e.id,
                    r.pause
                );
            }
        }
    }

    #[test]
    fn review_and_rebless_round_trip_through_the_manifest() {
        let dir = std::env::temp_dir().join(format!("vttest-manifest-{}", std::process::id()));
        let md = menu_dir(&dir, 1);
        fs::create_dir_all(&md).unwrap();
        for p in 1..=2 {
            fs::write(md.join(format!("pause-{p:03}.txt")), "old").unwrap();
        }
        let run = |engine: &str, second: &str| Replay {
            engine: engine.into(),
            menus: vec![MenuRun {
                id: 1,
                pauses: vec!["old".into(), second.into()],
                notes: vec![],
            }],
        };
        write_manifest(&dir, &run("a", "old")).unwrap();
        mark_reviewed(&dir, 1, &[2, 1], "me 2026-11-15", Some("checked")).unwrap();
        let e = load_manifest(&dir).unwrap().menus.remove(0);
        assert_eq!(e.status, "REVIEWED");
        assert_eq!(e.reviewed, [1, 2]);
        rebless_pauses(&dir, &run("b", "new"), &[(2, "spec X".into())]).unwrap();
        let e = load_manifest(&dir).unwrap().menus.remove(0);
        assert_eq!(e.status, "UNREVIEWED");
        assert_eq!(e.reviewed, [1]);
        assert_eq!(
            e.reblessed,
            [Rebless {
                pause: 2,
                source: "b".into(),
                reason: "spec X".into()
            }]
        );
        assert_eq!(fs::read_to_string(md.join("pause-002.txt")).unwrap(), "new");
        assert!(rebless_pauses(&dir, &run("b", "new"), &[(3, "x".into())]).is_err());
        assert!(rebless_pauses(&dir, &run("b", "new"), &[(2, " ".into())]).is_err());
        assert!(mark_reviewed(&dir, 1, &[9], "me", None).is_err());
        fs::remove_dir_all(&dir).ok();
    }
}
