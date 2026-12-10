//! Shared helpers of the audit-log tests: logs written by the real writer
//! into memory, and ways to take them apart.
#![allow(dead_code)]

use crabitty_plugin_audit_log::chain::Signer;
use crabitty_plugin_audit_log::clock::{DAY_MS, ManualClock};
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig, segments};
use crabitty_plugin_audit_log::record::{self, Body, body, body2};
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

/// Both format versions, for tests that run on each.
pub const VERSIONS: [u64; 2] = [record::V1, record::V2];

/// The default writer settings for a chain of version `v`.
pub fn cfg_v(v: u64) -> LogConfig {
    LogConfig {
        version: v,
        ..LogConfig::default()
    }
}

/// [`small`] for a chain of version `v`.
pub fn small_v(v: u64) -> LogConfig {
    LogConfig {
        version: v,
        ..small()
    }
}

/// A command record of version `v`.
pub fn cmd_body(i: u64, v: u64) -> Body {
    let c = command(i);
    if v == record::V1 {
        return body::command(&c);
    }
    let begin = body2::Begin {
        run: "00000000000000aa".into(),
        pane: c.pane,
        tab: c.tab,
        window: c.window,
        cmd: i + 1,
        command: c.command.clone(),
        cwd: c.cwd.clone(),
        started: c.started.unwrap_or(0),
        ..Default::default()
    };
    let end = body2::End {
        state: "finished".into(),
        exit: c.exit,
        finished: c.finished,
        duration_ms: c.duration_ms,
        ..Default::default()
    };
    body2::command(&begin, &end, &body2::OutRef::off())
}

/// The index of a named field of a parsed record.
pub fn field(r: &record::Record, name: &str) -> usize {
    r.fields
        .iter()
        .position(|(n, _)| n == name)
        .expect("a field of the kind")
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
    let mut log = open(&store, &clock, cfg.clone(), Some(signer()));
    for i in 0..n {
        clock.advance(7);
        log.append(&cmd_body(i, cfg.version)).unwrap();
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

/// A host for the service in-process: a keyring that can be down, the
/// default settings, and every call remembered.
#[derive(Default)]
pub struct FakeHost {
    pub secrets: std::collections::BTreeMap<String, String>,
    pub keyring_down: bool,
    pub calls: Vec<(String, Vec<u8>)>,
}

impl FakeHost {
    /// Whether a call to `name` had `needle` in its arguments.
    pub fn called_with(&self, name: &str, needle: &str) -> bool {
        self.calls
            .iter()
            .any(|(n, a)| n == name && a.windows(needle.len()).any(|w| w == needle.as_bytes()))
    }
}

impl crabitty_plugin_audit_log::service::Host for FakeHost {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        use crabitty_plugin_rpc::api::WitError;
        use crabitty_plugin_rpc::value::Value;
        self.calls.push((name.to_owned(), args.to_vec()));
        let down = || Err::<(), WitError>(WitError::Unsupported("no keyring".into())).to_bytes();
        Ok(match name {
            "secrets.get" | "secrets.set" if self.keyring_down => down(),
            "secrets.get" => {
                let n = String::from_bytes(args).map_err(|e| e.to_string())?;
                Ok::<Option<String>, WitError>(self.secrets.get(&n).cloned()).to_bytes()
            }
            "secrets.set" => {
                let (n, v) = <(String, String)>::from_bytes(args).map_err(|e| e.to_string())?;
                self.secrets.insert(n, v);
                Ok::<(), WitError>(()).to_bytes()
            }
            "settings.get-all" => {
                let mut w = vec![0u8];
                crabitty_plugin_audit_log::wit::encode_key_values(&[], &mut w);
                w
            }
            "timers.start" => Ok::<u64, WitError>(3).to_bytes(),
            // A host contacted quietly: a channel that never answers.
            "channels4.open-host-quiet" => {
                Ok::<u64, WitError>(900 + self.calls.len() as u64).to_bytes()
            }
            "log.write" => Vec::new(),
            _ => Ok::<(), WitError>(()).to_bytes(),
        })
    }
}

/// A fresh folder under the system's temporary folder for one test.
pub fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "audit-{tag}-{}-{}",
        std::process::id(),
        crabitty_plugin_audit_log::runinfo::random_id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// The activation call's arguments.
pub fn activation() -> Vec<u8> {
    use crabitty_plugin_rpc::value::Value;
    (crabitty_plugin_rpc::api::Activation::default(),).to_bytes()
}

/// Every record of a chain folder, in file order.
pub fn chain_records(dir: &std::path::Path) -> Vec<record::Record> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        for l in std::fs::read(f).unwrap().split(|&b| b == b'\n') {
            if let Ok(r) = record::parse_line(l) {
                out.push(r);
            }
        }
    }
    out
}

/// [`FakeHost`] as a host of plugin API 1.3 that says it is run `run`.
pub struct Writer13 {
    pub inner: FakeHost,
    pub run: String,
}

impl crabitty_plugin_audit_log::service::Host for Writer13 {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        use crabitty_plugin_rpc::api::WitError;
        use crabitty_plugin_rpc::capture::{HostKind, RunDetails, names};
        use crabitty_plugin_rpc::value::Value;
        if name == names::RUN_INFO {
            return Ok(Ok::<RunDetails, WitError>(RunDetails {
                run: self.run.clone(),
                host: HostKind::Daemon,
                machine: "box2".into(),
                user: "me".into(),
                uid: Some(1000),
                pid: 9,
                exe: "/usr/bin/term".into(),
                dev_build: false,
            })
            .to_bytes());
        }
        self.inner.call(name, args)
    }
}

/// Commands with output written into the data folder `data` by a second
/// instance of the plugin running as `run` (another instance holds the
/// folder, so this one writes its own chain and output folder), from
/// capture events as the host sends them: `(pane, command line, output)`.
/// Its keyring holds `output_key` (the value the keyring keeps), else it is
/// down and output is stored unencrypted.
pub fn second_writer(
    data: &std::path::Path,
    run: &str,
    output_key: Option<&str>,
    commands: &[(u64, &str, &[u8])],
) {
    use crabitty_plugin_rpc::capture::{
        CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData, names,
    };
    use crabitty_plugin_rpc::value::Value;
    let mut h = Writer13 {
        inner: FakeHost::default(),
        run: run.to_owned(),
    };
    match output_key {
        Some(k) => {
            h.inner
                .secrets
                .insert(crabitty_plugin_audit_log::okey::KEY_NAME.into(), k.into());
        }
        None => h.inner.keyring_down = true,
    }
    let mut svc = crabitty_plugin_audit_log::service::Service::new(data);
    let _ = svc.handle(&mut h, "guest.activate", &activation());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    for (i, (pane, line, out)) in commands.iter().enumerate() {
        let capture = i as u64 + 1;
        let mut batch = vec![CaptureEvent::Begin(Box::new(CommandBegin {
            capture,
            run: run.into(),
            pane: *pane,
            tab: 1,
            window: 1,
            cmd: capture,
            command: Some((*line).into()),
            cwd: Some("/srv".into()),
            started: now + capture,
            cols: 80,
            rows: 24,
            ..CommandBegin::default()
        }))];
        for c in out.chunks(32 << 10) {
            batch.push(CaptureEvent::Data(OutputData {
                capture,
                pane: *pane,
                ms: 1,
                bytes: c.to_vec(),
            }));
        }
        batch.push(CaptureEvent::End(CommandEnd {
            capture,
            pane: *pane,
            state: EndState::Finished,
            exit: Some(0),
            finished: now + capture + 1,
            total_bytes: out.len() as u64,
            typed_by: vec![],
        }));
        let _ = svc.handle(&mut h, names::ON_CAPTURE_EVENTS, &(batch,).to_bytes());
    }
    svc.quit(&mut h);
}
