//! Shared helpers of the audit-log tests: logs written by the real writer
//! into memory, and ways to take them apart.
#![allow(dead_code)]

use crabitty_plugin_audit_log::chain::Signer;
use crabitty_plugin_audit_log::clock::{DAY_MS, ManualClock};
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig, segments};
use crabitty_plugin_audit_log::record::body;
use crabitty_plugin_audit_log::store::{MemStore, Store};
use crabitty_plugin_audit_log::verify::{self, Mode, Options, Report};

/// 2026-11-16 00:00 UTC.
pub const T0: u64 = 20_773 * DAY_MS;

/// xorshift64*: deterministic, no dependency.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

pub fn signer() -> Signer {
    Signer::from_seed(&[7; 32])
}

pub fn other_signer() -> Signer {
    Signer::from_seed(&[9; 32])
}

pub fn small() -> LogConfig {
    LogConfig {
        segment_max: 4096,
        checkpoint_records: 16,
        ..LogConfig::default()
    }
}

pub fn open(store: &MemStore, clock: &ManualClock, cfg: LogConfig, s: Option<Signer>) -> AuditLog {
    AuditLog::open(Box::new(store.clone()), Box::new(clock.clone()), cfg, s)
        .expect("open")
        .0
}

pub fn command(i: u64) -> body::Command {
    body::Command {
        pane: i % 5,
        tab: 1,
        window: 1,
        command: Some(format!("make test-{i} && echo \"done {i}\"")),
        cwd: Some("/home/u/src".into()),
        exit: Some((i % 3) as i64),
        started: Some(T0 + i),
        finished: T0 + i + 10,
        duration_ms: Some(10),
        ..Default::default()
    }
}

/// A closed (sealed) log of `n` command records in `cfg`'s segments.
pub fn build(n: u64, cfg: LogConfig) -> (MemStore, ManualClock) {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 1000);
    let mut log = open(&store, &clock, cfg, Some(signer()));
    for i in 0..n {
        clock.advance(7);
        log.append(&body::command(&command(i))).unwrap();
        if i % 9 == 0 {
            log.end_batch().unwrap();
        }
    }
    log.close().unwrap();
    (store, clock)
}

/// Segments as (name, bytes).
pub fn segs(store: &MemStore) -> Vec<(String, Vec<u8>)> {
    segments(store)
        .unwrap()
        .iter()
        .map(|s| (s.file(), store.read(&s.file()).unwrap()))
        .collect()
}

pub fn check(segs: &[(String, Vec<u8>)], opts: &Options) -> Report {
    verify::verify_segments(segs, Mode::Directory, opts)
}

pub fn lines(data: &[u8]) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = data.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
    if data.ends_with(b"\n") {
        v.pop();
    }
    v
}

pub fn join(lines: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for l in lines {
        out.extend_from_slice(l);
        out.push(b'\n');
    }
    out
}
