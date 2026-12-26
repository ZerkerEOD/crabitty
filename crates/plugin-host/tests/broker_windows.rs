//! The broker's programs on Windows: a real one with its input, output and
//! exit code, and a timeout that ends what the program started as well.
//! The Unix tests (`service_broker.rs`) use shell scripts as programs; here
//! a copy of `cmd.exe` stands in the place of `ssh.exe`, and what it is to
//! do comes on its standard input, since the broker's rules for arguments
//! let no command through.

#![cfg(windows)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_plugin_api::{Capability, TrustLevel};
use crabitty_plugin_host::service_broker::{Broker, BrokerConfig, MemoryAudit};
use crabitty_plugin_rpc::api::{Command, Output, WitError};

struct Fx(PathBuf);

impl Fx {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("brokerwin-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home", "bin"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let cmd = PathBuf::from(system).join("System32").join("cmd.exe");
        std::fs::copy(cmd, root.join("bin").join("ssh.exe")).unwrap();
        Self(root)
    }

    fn broker(&self) -> Broker {
        let layout = crabitty_plugin_package::store::Layout {
            data: self.0.join("app/data"),
            state: self.0.join("app/state"),
            cache: self.0.join("app/cache"),
            config: self.0.join("app/config"),
            bundled: None,
        };
        let mut cfg = BrokerConfig::new(
            "dev.example.b",
            TrustLevel::Bundled,
            vec![Capability::parse("process.spawn:ssh").unwrap()],
            &layout,
            Arc::new(MemoryAudit::default()),
        );
        cfg.home = self.0.join("home");
        cfg.program_dirs = vec![self.0.join("bin")];
        cfg.runtime_dir = None;
        Broker::new(cfg)
    }

    /// A script that starts `ping`, and writes the file `marker` when the
    /// ping has ended by itself (after about `seconds`).
    fn script(&self, marker: &str, seconds: u32) -> String {
        let path = self.0.join(format!("{marker}.bat"));
        std::fs::write(
            &path,
            format!(
                "@ping -n {} 127.0.0.1 >nul\r\n@echo ran>\"{}\"\r\n",
                seconds + 1,
                self.0.join(marker).display()
            ),
        )
        .unwrap();
        path.display().to_string()
    }

    fn run(&self, lines: &str, timeout_ms: u32) -> Result<Output, WitError> {
        self.broker().process_run(Command {
            program: "ssh".into(),
            args: vec!["-V".into()],
            stdin: lines.as_bytes().to_vec(),
            timeout_ms,
            ..Command::default()
        })
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Broken, a plugin on Windows would get no output, no exit code, or a
/// program that never starts (it is created suspended and must be let run).
#[test]
fn a_program_runs_to_its_end() {
    let f = Fx::new("end");
    let out = f
        .run("@echo off\r\necho said-%HOME%\r\nexit 3\r\n", 60_000)
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    println!("OBSERVED: exit {:?}, output {text:?}", out.code);
    assert_eq!((out.code, out.timed_out), (Some(3), false));
    let home = f.0.join("home").display().to_string();
    assert!(text.contains(&format!("said-{home}")), "{text}");
}

/// Broken, a plugin's call that ran out of time would leave the program's
/// own children running: the script would write its file afterwards.
#[test]
fn a_timeout_ends_the_grandchild_too() {
    let f = Fx::new("tree");
    // The same script when nobody ends it: the file does come.
    let left = f.script("left", 1);
    f.run(&format!("cmd /D /C \"{left}\"\r\nexit\r\n"), 60_000)
        .unwrap();
    assert!(f.0.join("left").exists(), "the script never worked");

    let ended = f.script("ended", 6);
    let start = Instant::now();
    let out = f
        .run(
            &format!("echo early\r\ncmd /D /C \"{ended}\"\r\nexit\r\n"),
            2_000,
        )
        .unwrap();
    let took = start.elapsed();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    println!("OBSERVED: ended after {took:?}, output {text:?}");
    assert!(out.timed_out && out.code.is_none(), "{out:?}");
    assert!(text.contains("early"), "what was written is kept: {text}");
    // The pipes end with the last process that holds them, so a grandchild
    // left behind costs the whole grace as well.
    assert!(took < Duration::from_secs(6), "{took:?}");
    std::thread::sleep(Duration::from_secs(9).saturating_sub(start.elapsed()));
    assert!(
        !f.0.join("ended").exists(),
        "the program's child outlived it"
    );
}
