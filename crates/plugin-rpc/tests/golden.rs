//! Golden byte fixtures of the wire (`WIRE.md`): every control message,
//! frames, call envelopes and the payloads of the Phase 4 service calls.
//! Another implementation (the Go SDK) checks its encoder and decoder
//! against the same files.
//!
//! Fixture format (`tests/fixtures/*.hex`): `#` starts a comment to the
//! end of the line; the rest is pairs of hexadecimal digits, whitespace
//! anywhere between pairs. Regenerate after a deliberate wire change with
//! `BLESS=1 cargo test` on this test (the plugin-rpc crate, `--test golden`) and review the
//! diff; a wire change also bumps `PROTOCOL_VERSION`.

use std::path::PathBuf;

use hermitty_plugin_rpc::api::{
    ActionContext, Activation, Command, KeyValue, OpenMode, Output, WitError,
};
use hermitty_plugin_rpc::call::{Response, request_payload};
use hermitty_plugin_rpc::value::{Bytes, Value};
use hermitty_plugin_rpc::{Control, Frame, flags};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Parses the fixture format.
pub fn parse_hex(text: &str) -> Vec<u8> {
    let mut digits = String::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        digits.extend(line.chars().filter(|c| !c.is_whitespace()));
    }
    assert!(digits.len().is_multiple_of(2), "odd number of hex digits");
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn to_hex(title: &str, bytes: &[u8]) -> String {
    let mut s = format!("# {title}\n# {} bytes\n", bytes.len());
    for chunk in bytes.chunks(16) {
        let line: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        s.push_str(&line.join(" "));
        s.push('\n');
    }
    s
}

fn frame(channel: u32, fl: u8, payload: Vec<u8>) -> Vec<u8> {
    let mut v = Vec::new();
    Frame {
        channel,
        flags: fl,
        payload,
    }
    .encode_into(&mut v)
    .unwrap();
    v
}

fn hello() -> Control {
    Control::Hello {
        protocol: 1,
        api: "1.0.0-draft.1".into(),
        granted: vec!["fs.read:~/.ssh/config".into(), "process.spawn:ssh".into()],
        nonce: 0x0123_4567_89ab_cdef,
    }
}

fn ready() -> Control {
    Control::Ready {
        protocol: 1,
        api: "1.0.0-draft.1".into(),
        sdk: "go/0.1.0".into(),
        nonce: 0x0123_4567_89ab_cdef,
    }
}

fn command() -> Command {
    Command {
        program: "ssh".into(),
        args: vec!["-G".into(), "--".into(), "web1".into()],
        env: vec![KeyValue {
            key: "LANG".into(),
            value: "C".into(),
        }],
        stdin: vec![],
        timeout_ms: 5000,
    }
}

/// Every fixture: name, description, bytes.
fn fixtures() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let open_args = ("~/.ssh/config".to_owned(), OpenMode::Read).to_bytes();
    vec![
        ("control-hello", "Control::Hello (tag 1)", hello().encode()),
        ("control-ready", "Control::Ready (tag 2)", ready().encode()),
        (
            "control-ping",
            "Control::Ping(7) (tag 3)",
            Control::Ping(7).encode(),
        ),
        (
            "control-pong",
            "Control::Pong(7) (tag 4)",
            Control::Pong(7).encode(),
        ),
        (
            "control-cancel",
            "Control::Cancel(5) (tag 5)",
            Control::Cancel(5).encode(),
        ),
        (
            "control-shutdown",
            "Control::Shutdown (tag 6)",
            Control::Shutdown.encode(),
        ),
        (
            "frame-hello",
            "frame on channel 0, flags 0, carrying control-hello",
            frame(0, 0, hello().encode()),
        ),
        (
            "frame-request-fs-open",
            "frame on channel 2 (plugin-initiated), flags OPEN|END, request fs.open(\"~/.ssh/config\", read)",
            frame(
                2,
                flags::OPEN | flags::END,
                request_payload("fs.open", &open_args),
            ),
        ),
        (
            "frame-response-fs-open",
            "frame on channel 2, flags END|HANDLE, response returned ok(0); the descriptor travels beside it",
            frame(
                2,
                flags::END | flags::HANDLE,
                Response::Returned(Ok::<u32, WitError>(0).to_bytes()).payload(),
            ),
        ),
        (
            "request-fs-open",
            "request payload: fs.open(\"~/.ssh/config\", open-mode.read)",
            request_payload("fs.open", &open_args),
        ),
        (
            "response-fs-open-denied",
            "response payload: returned err(error.denied(\"fs.read\"))",
            Response::Returned(Err::<u32, WitError>(WitError::Denied("fs.read".into())).to_bytes())
                .payload(),
        ),
        (
            "request-fs-stat",
            "request payload: fs.stat(\"/etc/ssh/ssh_config\")",
            request_payload("fs.stat", &("/etc/ssh/ssh_config".to_owned(),).to_bytes()),
        ),
        (
            "response-fs-stat",
            "response payload: returned ok((1234, 1700000000000, false))",
            Response::Returned(
                Ok::<(u64, u64, bool), WitError>((1234, 1_700_000_000_000, false)).to_bytes(),
            )
            .payload(),
        ),
        (
            "request-fs-replace",
            "request payload: fs.replace(\"~/.ssh/config.d/x.conf\", \"Host x\\n\")",
            request_payload(
                "fs.replace",
                &(
                    "~/.ssh/config.d/x.conf".to_owned(),
                    Bytes(b"Host x\n".to_vec()),
                )
                    .to_bytes(),
            ),
        ),
        (
            "request-process-run",
            "request payload: process.run({program: \"ssh\", args: [\"-G\", \"--\", \"web1\"], env: [{LANG, C}], stdin: [], timeout-ms: 5000})",
            request_payload("process.run", &(command(),).to_bytes()),
        ),
        (
            "response-process-run",
            "response payload: returned ok({code: some(-1), stdout: \"ok\\n\", stderr: \"\", timed-out: false})",
            Response::Returned(
                Ok::<Output, WitError>(Output {
                    code: Some(-1),
                    stdout: b"ok\n".to_vec(),
                    stderr: Vec::new(),
                    timed_out: false,
                })
                .to_bytes(),
            )
            .payload(),
        ),
        (
            "request-activate",
            "request payload: guest.activate({reason: \"onStartupFinished\", api-version: \"1.0.0-draft.1\", host-version: \"0.0.0\", granted: [\"agent.sock\"], restored-state: none})",
            request_payload(
                "guest.activate",
                &(Activation {
                    reason: "onStartupFinished".into(),
                    api_version: "1.0.0-draft.1".into(),
                    host_version: "0.0.0".into(),
                    granted: vec!["agent.sock".into()],
                    restored_state: None,
                },)
                    .to_bytes(),
            ),
        ),
        (
            "request-run-action",
            "request payload: guest.run-action(\"connect\", some(\"web1\"), {window: some(1), pane: none})",
            request_payload(
                "guest.run-action",
                &(
                    "connect".to_owned(),
                    Some("web1".to_owned()),
                    ActionContext {
                        window: Some(1),
                        pane: None,
                    },
                )
                    .to_bytes(),
            ),
        ),
        (
            "response-guest-err",
            "response payload: returned err(\"no such host\") (result<_, string>)",
            Response::Returned(Err::<(), String>("no such host".into()).to_bytes()).payload(),
        ),
        (
            "response-failed",
            "response payload: status 1 (failed), \"unknown function x.y\"",
            Response::Failed("unknown function x.y".into()).payload(),
        ),
        (
            "value-integers",
            "values: u32 300, s32 -129, s64 -1, u64 2^64-1, bool true",
            (300u32, -129i32, -1i64, u64::MAX)
                .to_bytes()
                .into_iter()
                .chain(true.to_bytes())
                .collect(),
        ),
    ]
}

#[test]
fn fixtures_match_the_encoder() {
    let bless = std::env::var_os("BLESS").is_some();
    let mut missing = Vec::new();
    for (name, title, bytes) in fixtures() {
        let path = dir().join(format!("{name}.hex"));
        if bless {
            std::fs::create_dir_all(dir()).unwrap();
            std::fs::write(&path, to_hex(title, &bytes)).unwrap();
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => assert_eq!(
                parse_hex(&text),
                bytes,
                "{name}: encoder and fixture differ"
            ),
            Err(_) => missing.push(name),
        }
    }
    assert!(missing.is_empty(), "missing fixtures {missing:?}");
}

#[test]
fn fixtures_decode() {
    let read =
        |n: &str| parse_hex(&std::fs::read_to_string(dir().join(format!("{n}.hex"))).unwrap());
    assert_eq!(Control::decode(&read("control-hello")).unwrap(), hello());
    assert_eq!(Control::decode(&read("control-ready")).unwrap(), ready());
    assert_eq!(
        Control::decode(&read("control-shutdown")).unwrap(),
        Control::Shutdown
    );
    let mut d = hermitty_plugin_rpc::FrameDecoder::new();
    d.push(&read("frame-request-fs-open"));
    let f = d.next_frame().unwrap().unwrap();
    assert_eq!((f.channel, f.flags), (2, flags::OPEN | flags::END));
    let (name, args) = hermitty_plugin_rpc::call::parse_request(&f.payload).unwrap();
    assert_eq!(name, "fs.open");
    assert_eq!(
        <(String, OpenMode)>::from_bytes(args).unwrap(),
        ("~/.ssh/config".to_owned(), OpenMode::Read)
    );
    let req = read("request-process-run");
    let (name, args) = hermitty_plugin_rpc::call::parse_request(&req).unwrap();
    assert_eq!(name, "process.run");
    assert_eq!(<(Command,)>::from_bytes(args).unwrap().0, command());
    assert_eq!(
        Response::parse(&read("response-failed")).unwrap(),
        Response::Failed("unknown function x.y".into())
    );
}
