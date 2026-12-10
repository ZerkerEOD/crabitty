//! What the tests of this crate share: a data folder written by the audit
//! log's own recorder, as a window or the daemon writes it.

#![allow(dead_code)]

use std::path::Path;

use crabitty_plugin_audit_log::chain::Signer;
use crabitty_plugin_audit_log::clock::SystemClock;
use crabitty_plugin_audit_log::folder;
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::outstore::{self, OutStore};
use crabitty_plugin_audit_log::record::{self, body2};
use crabitty_plugin_audit_log::recorder::Recorder;
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{DirStore, MemStore};
use crabitty_plugin_rpc::capture::{CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData};
use crabitty_plugin_rpc::hosts::PaneVia;

/// One command to record.
#[derive(Clone, Copy, Debug)]
pub struct Cmd<'a> {
    /// Its pane.
    pub pane: u64,
    /// Its line.
    pub line: &'a str,
    /// The host its shell reported.
    pub host: Option<&'a str>,
    /// What it printed.
    pub out: &'a [u8],
}

impl<'a> Cmd<'a> {
    /// A command without a reported host.
    pub fn new(pane: u64, line: &'a str, out: &'a [u8]) -> Self {
        Self {
            pane,
            line,
            host: None,
            out,
        }
    }
}

/// What the terminal knew of an ssh connection in `pane` of run `run`
/// (opened from the SSH Manager, command marks sent).
pub fn via(run: &str, pane: u64, alias: &str, group: Option<&str>) -> PaneVia {
    PaneVia {
        run: run.into(),
        pane,
        alias: alias.into(),
        env: None,
        target: None,
        jump: None,
        group: group.map(str::to_owned),
        marks: "injected".into(),
        source: crabitty_plugin_audit_log::describe::SSH_MANAGER.into(),
    }
}

/// Writes `commands` into the data folder `data` as an instance of run
/// `run` does (the main chain when the folder's lock is free, a chain of
/// its own beside it when its writer holds it), with the connection facts
/// `vias` of their panes.
pub fn write_log(data: &Path, run: &str, commands: &[Cmd<'_>], vias: &[PaneVia]) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    std::fs::create_dir_all(data).unwrap();
    let opened = folder::open(data, run, now).unwrap();
    let signer = Signer::from_seed(&[7; 32]);
    let cfg = LogConfig {
        version: record::V2,
        ..LogConfig::default()
    };
    let (log, recovery) = AuditLog::open_with(
        Box::new(opened.store),
        Box::new(SystemClock::default()),
        cfg,
        Some(signer.clone()),
        &opened.link,
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(MemStore::new()),
        Box::new(SystemClock::default()),
        Settings::default(),
    );
    r.set_identity(body2::Identity {
        run: run.into(),
        host_kind: "gui".into(),
        instance: opened.instance.as_str().into(),
        ..Default::default()
    });
    r.start("1.6.0", &recovery, &KeyState::Loaded(signer));
    let out_dir = data.join(outstore::folder_for(&opened.chain));
    let id = r.log.chain_id().unwrap().to_owned();
    let out = OutStore::open(
        Box::new(DirStore::new(&out_dir).unwrap()),
        Box::new(DirStore::new(out_dir.join(outstore::SPOOL)).unwrap()),
        &id,
    )
    .unwrap();
    r.attach_output(out, None, Some("test".into()));
    r.set_capture_active(true);
    if !vias.is_empty() {
        r.on_pane_via(vias);
    }
    for (i, c) in commands.iter().enumerate() {
        let capture = i as u64 + 1;
        let batch = vec![
            CaptureEvent::Begin(Box::new(CommandBegin {
                capture,
                run: run.into(),
                pane: c.pane,
                tab: 1,
                window: 1,
                cmd: capture,
                command: Some(c.line.into()),
                cwd: Some("/srv".into()),
                host: c.host.map(str::to_owned),
                started: now + capture,
                cols: 80,
                rows: 24,
                ..CommandBegin::default()
            })),
            CaptureEvent::Data(OutputData {
                capture,
                pane: c.pane,
                ms: 1,
                bytes: c.out.to_vec(),
            }),
            CaptureEvent::End(CommandEnd {
                capture,
                pane: c.pane,
                state: EndState::Finished,
                exit: Some(0),
                finished: now + capture + 1,
                total_bytes: c.out.len() as u64,
                typed_by: vec![],
            }),
        ];
        let _ = r.on_capture(&batch);
    }
    r.end("1.6.0", false).unwrap();
    drop(opened.lock);
}
