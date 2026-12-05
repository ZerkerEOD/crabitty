//! Fuzz-style tests on stable (spec 10.5, 21): random and mutated bytes
//! through the server's decoding and validation never panic, and the
//! committed fuzz seeds (`fuzz/seeds/read_frame`) and regressions
//! (`fuzz/regressions/read_frame`) replay cleanly.

use std::path::Path;

use crabitty_ipc::{
    ClientHello, IpcError, OpenRequest, OpenSessionRequest, OsBytes, Request, ServerHello,
    fuzz_server_input, read_frame, write_frame,
};

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn valid_stream() -> Vec<u8> {
    let mut v = Vec::new();
    write_frame(&mut v, &ClientHello::current("0.0.0")).unwrap();
    write_frame(
        &mut v,
        &Request::Open(OpenRequest {
            command: vec![OsBytes(b"htop".to_vec()), OsBytes(b"-d".to_vec())],
            working_directory: Some(OsBytes(b"/".to_vec())),
            profile: Some("fish".into()),
            as_tab: Some(true),
            activation_token: Some("tok".into()),
        }),
    )
    .unwrap();
    v
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..50_000 {
        let len = rng.below(96);
        let mut data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        // Half the time, a plausible length prefix so decoding goes deeper.
        if len >= 4 && rng.below(2) == 0 {
            let n = (len - 4) as u32;
            data[..4].copy_from_slice(&n.to_le_bytes());
        }
        fuzz_server_input(&data);
        let _ = read_frame::<ServerHello>(&mut data.as_slice());
        let _ = read_frame::<crabitty_ipc::Response>(&mut data.as_slice());
    }
}

#[test]
fn mutated_valid_frames_never_panic() {
    let base = valid_stream();
    let mut rng = Rng(42);
    for _ in 0..50_000 {
        let mut d = base.clone();
        for _ in 0..=rng.below(4) {
            match rng.below(4) {
                0 => {
                    let i = rng.below(d.len());
                    d[i] = rng.next() as u8;
                }
                1 => {
                    let i = rng.below(d.len());
                    d[i] ^= 1 << rng.below(8);
                }
                2 => d.truncate(rng.below(d.len() + 1)),
                _ => {
                    let i = rng.below(d.len() + 1);
                    d.insert(i, rng.next() as u8);
                }
            }
            if d.is_empty() {
                break;
            }
        }
        fuzz_server_input(&d);
    }
}

#[test]
fn length_claims_beyond_the_data_are_errors_not_allocations() {
    // A length within the cap but more than is sent: an I/O error (the
    // stream ends), never a 256 KiB wait on a slice.
    let mut d = (200_000u32).to_le_bytes().to_vec();
    d.extend([0u8; 10]);
    assert!(matches!(
        read_frame::<ClientHello>(&mut d.as_slice()),
        Err(IpcError::Io(_))
    ));
    // A vector length claim of 2^32 inside a small frame.
    let mut d = Vec::new();
    let body = [&[0u8; 8][..], &[0xff, 0xff, 0xff, 0xff, 0x0f]].concat();
    d.extend((body.len() as u32).to_le_bytes());
    d.extend(body);
    assert!(read_frame::<ClientHello>(&mut d.as_slice()).is_err());
}

fn replay(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0;
    for e in entries {
        let p = e.unwrap().path();
        if p.is_file() {
            fuzz_server_input(&std::fs::read(&p).unwrap());
            n += 1;
        }
    }
    n
}

#[test]
fn committed_seeds_and_regressions_replay() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    let seeds = replay(&root.join("seeds/read_frame"));
    assert!(seeds >= 3, "seed corpus present ({seeds})");
    replay(&root.join("regressions/read_frame"));
    // The hand-written seeds are what the server would accept.
    let open = std::fs::read(root.join("seeds/read_frame/hello_open.bin")).unwrap();
    let mut r = open.as_slice();
    let hello: ClientHello = read_frame(&mut r).unwrap();
    hello.check().unwrap();
    assert!(matches!(
        read_frame::<Request>(&mut r).unwrap(),
        Request::Open(_)
    ));
    // So are the version-3 ones: a hello offering version 3, then the
    // request.
    let seed = |name: &str| {
        let bytes = std::fs::read(root.join("seeds/read_frame").join(name)).unwrap();
        let mut r = bytes.as_slice();
        let hello: ClientHello = read_frame(&mut r).unwrap();
        hello.check().unwrap();
        let request = read_frame::<Request>(&mut r);
        assert!(r.is_empty(), "{name}");
        (hello.versions, request)
    };
    let (versions, request) = seed("hello_windows.bin");
    assert_eq!(versions, [3]);
    assert_eq!(request.unwrap(), Request::Windows);
    let (_, request) = seed("hello_promote.bin");
    assert_eq!(
        request.unwrap(),
        Request::Promote {
            window: Some("default-1".into()),
            keep_open: true,
            name: Some("work".into()),
            nested: false,
        }
    );
    let (versions, request) = seed("hello_promote_own.bin");
    assert_eq!(versions, [1, 2, 3]);
    assert_eq!(
        request.unwrap(),
        Request::Promote {
            window: None,
            keep_open: false,
            name: None,
            nested: true,
        }
    );
    let (versions, request) = seed("hello_inside.bin");
    assert_eq!(versions, [3]);
    assert_eq!(request.unwrap(), Request::Inside);
    assert_eq!(seed("hello_v2_inside.bin").0, [1, 2]);
    // A version-2 hello before a version-3 request, a name over the cap
    // and names that are not names: all decode as frames and are for the
    // server to refuse.
    assert_eq!(seed("hello_v2_windows.bin").0, [1, 2]);
    for name in ["promote_long_name.bin", "promote_bad_name.bin"] {
        let (_, request) = seed(name);
        assert!(
            matches!(&request, Ok(Request::Promote { .. })),
            "{name}: {request:?}"
        );
    }
    assert!(seed("promote_long_name.bin").1.unwrap().check().is_err());
    // The version-4 ones: a layout to apply (a path and a hash, never the
    // file's text) and the open windows to save.
    let (versions, request) = seed("hello_layout_apply.bin");
    assert_eq!(versions, [4]);
    assert_eq!(
        request.unwrap(),
        Request::LayoutApply {
            path: OsBytes(b"/home/u/dev.toml".to_vec()),
            file_hash: [7; 32],
            user: true,
        }
    );
    let (versions, request) = seed("hello_layout_save.bin");
    assert_eq!(versions, [1, 2, 3, 4]);
    assert_eq!(
        request.unwrap(),
        Request::LayoutSave {
            window: Some("default-1".into()),
            with_commands: true,
        }
    );
    assert_eq!(
        seed("hello_layout_save_all.bin").1.unwrap(),
        Request::LayoutSave {
            window: None,
            with_commands: false,
        }
    );
    // A version-3 hello before a layout request, a path over the cap, a
    // path that is not absolute and a window name that is not a name: all
    // decode as frames and are for the server to refuse.
    assert_eq!(seed("hello_v3_layout_apply.bin").0, [1, 2, 3]);
    for name in ["layout_long_path.bin", "layout_relative_path.bin"] {
        let (_, request) = seed(name);
        assert!(
            matches!(&request, Ok(Request::LayoutApply { .. })),
            "{name}: {request:?}"
        );
    }
    assert!(seed("layout_long_path.bin").1.unwrap().check().is_err());
    assert!(matches!(
        seed("layout_bad_window.bin").1,
        Ok(Request::LayoutSave { .. })
    ));
    // The version-5 ones (broken, this would show the seeds no longer
    // reaching the noted kind, so the fuzzer would never try it): a
    // session window with a note, and one without.
    let open = OpenSessionRequest {
        session: Some("work".into()),
        ..OpenSessionRequest::default()
    };
    let (versions, request) = seed("hello_session_note.bin");
    assert_eq!(versions, [5]);
    assert_eq!(
        request.unwrap(),
        Request::OpenSessionNoted {
            open: open.clone(),
            note: Some("Also open in: the terminal client on box, a phone.".into()),
        }
    );
    let (versions, request) = seed("hello_session_note_none.bin");
    assert_eq!(versions, [1, 2, 3, 4, 5]);
    assert_eq!(
        request.unwrap(),
        Request::OpenSessionNoted {
            open: open.clone(),
            note: None,
        }
    );
    // A version-4 hello before a noted request, a note over the cap, a
    // note with control and direction characters and a noted request with
    // a hostile host: all decode as frames and are for the server to
    // refuse or clean.
    assert_eq!(seed("hello_v4_session_note.bin").0, [1, 2, 3, 4]);
    for name in [
        "session_note_long.bin",
        "session_note_control.bin",
        "session_note_bad_host.bin",
    ] {
        let (_, request) = seed(name);
        assert!(
            matches!(&request, Ok(Request::OpenSessionNoted { .. })),
            "{name}: {request:?}"
        );
    }
    assert!(seed("session_note_long.bin").1.unwrap().check().is_err());
    assert_eq!(
        seed("session_note_control.bin").1.unwrap(),
        Request::OpenSessionNoted {
            open,
            note: Some("a\u{1b}[2J\nb\u{202e}\u{7}".into()),
        }
    );
}
