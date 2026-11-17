//! Regenerates the committed seed corpus under `../seeds/<target>/`.
//!
//! Sources: every `stream.bin` of the conformance corpus
//! (`crates/vt-conformance/corpus`), plus sequences written here from the
//! public specifications (ECMA-48, DEC STD 070 / VT manuals, xterm ctlseqs,
//! the Kitty keyboard protocol, OSC 8, OSC 133), plus structured inputs for
//! the op-sequence targets. Deterministic: the same tree gives the same
//! files. Run: `cargo run --example make_seeds` in `fuzz/harness`.

use std::fs;
use std::path::{Path, PathBuf};

/// Hand-written streams, each from a public specification.
const SPEC_STREAMS: &[(&str, &[u8])] = &[
    ("sgr-colon", b"\x1b[38:2::255:128:0m\x1b[58:5:9m\x1b[4:3mcurly\x1b[0m"),
    ("sgr-many-params", b"\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17;18;19;20;21;22;23;24;25;26;27;28;29;30;31;32;33;34;35m"),
    ("param-saturate", b"\x1b[99999999;0;;5Hx\x1b[;;;r"),
    ("private-markers", b"\x1b[?1049h\x1b[>0c\x1b[=1u\x1b[<u\x1b[?u\x1b[1?h"),
    ("intermediates", b"\x1b[0 q\x1b[2\"q\x1b[1$p\x1b[0!#$p\x1b(0lqk\x1b(B\x1b)A\x1b*<\x1b+>"),
    ("decrqm-dsr", b"\x1b[5n\x1b[6n\x1b[?6n\x1b[?2026$p\x1b[20$p\x1b[c\x1b[>c\x1b[=c\x1b[>q"),
    ("decrqcra", b"\x1b[1;1;1;1;24;80*y"),
    ("osc-title-bel", b"\x1b]0;title\x07\x1b]1;icon\x1b\\\x1b]2;\xe2\x80\x8btitle\x07"),
    ("osc-hyperlink", b"\x1b]8;id=a;https://example.test/\x1b\\link\x1b]8;;\x1b\\ plain"),
    ("osc-52", b"\x1b]52;c;aGVsbG8=\x07\x1b]52;p;?\x07\x1b]52;c;!!\x07"),
    ("osc-7-133", b"\x1b]7;file://host/tmp/a%20b\x07\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07\r\nout\r\n\x1b]133;D;0\x07"),
    ("osc-colors", b"\x1b]4;1;rgb:ff/00/00;2;?\x07\x1b]10;?\x07\x1b]11;#102030\x07\x1b]104;1\x07\x1b]110\x07"),
    ("osc-notify", b"\x1b]9;done\x07\x1b]777;notify;t;b\x07\x1b]9;4;1;50\x07"),
    ("dcs-decrqss", b"\x1bP$qm\x1b\\\x1bP$qr\x1b\\\x1bP$q q\x1b\\\x1bP$q\"p\x1b\\"),
    ("dcs-xtgettcap", b"\x1bP+q544e;436f;524742\x1b\\\x1bP+q7878\x1b\\"),
    ("dcs-abort", b"\x1bP$qm\x18\x1bP1;2|data\x1a\x1bPqsixel\x1bX"),
    ("sos-pm-apc", b"\x1bXsos\x1b\\\x1b^pm\x1b\\\x1b_Gf=24;AAAA\x1b\\"),
    ("vt52", b"\x1b[?2l\x1bY  x\x1bA\x1bB\x1bC\x1bD\x1bF\x1bG\x1bH\x1bI\x1bJ\x1bK\x1bZ\x1b=\x1b>\x1b<\x1b[1m"),
    ("c1-utf8", b"\xc2\x9b31m\xc2\x9d0;t\xc2\x9c\xc2\x90$qm\xc2\x9c\xc2\x85\xc2\x84"),
    ("invalid-utf8", b"\x80\xbf\xc0\xaf\xe0\x80\xaf\xed\xa0\x80\xf4\x90\x80\x80\xf0\x9f\x98\xe2\x82"),
    ("can-sub-del", b"\x1b[1;\x18m\x1b[3\x1a1m\x1b[\x7f1m\x1b]0;a\x7fb\x07\x1b\x1b[m"),
    ("c0-in-csi", b"\x1b[1\r;2\nH\x1b[\x082J"),
    ("wide-wrap", "\x1b[?7h\x1b[1;79H\u{4e00}\u{4e01}\x1b[1;80H\u{1f600}x\u{301}\u{1f469}\u{200d}\u{1f4bb}\u{2764}\u{fe0f}".as_bytes()),
    ("kitty-keyboard", b"\x1b[>1u\x1b[>31u\x1b[=5;2u\x1b[?u\x1b[<2u\x1b[<99u\x1b[>4;2m\x1b[?4m"),
    ("xtwinops", b"\x1b[22;0t\x1b[23;0t\x1b[14t\x1b[18t\x1b[21t\x1b[8;50;100t"),
    ("rect-ops", b"\x1b[?69h\x1b[5;20s\x1b[42;2;2;5;10$x\x1b[2;2;5;10;1$r\x1b[1;1;3;3;1;5;5;1$v\x1b[2;2;3;3$z\x1b[2'}\x1b[1'~"),
    ("alt-screen", b"abc\x1b[?1049hxyz\x1b[2J\x1b[?1049l\x1b[?47h\x1b[?47l\x1b[?1047h\x1b[?1048h"),
    ("deccolm", b"\x1b[?40h\x1b[?3h\x1b[?3l\x1b#8\x1b#3\x1b#4\x1b#6"),
    ("ris", b"\x1b[31mred\x1bc\x1b[!p\x1b[61\"p"),
    ("osc-overflow", b"\x1b]2;"),
];

fn corpus_streams(conformance: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let Ok(groups) = fs::read_dir(conformance) else {
        return out;
    };
    let mut groups: Vec<PathBuf> = groups.filter_map(Result::ok).map(|e| e.path()).collect();
    groups.sort();
    for g in groups.iter().filter(|p| p.is_dir()) {
        let mut cases: Vec<PathBuf> = fs::read_dir(g)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        cases.sort();
        for c in cases {
            if let Ok(b) = fs::read(c.join("stream.bin")) {
                let name = format!(
                    "corpus-{}-{}",
                    g.file_name().unwrap_or_default().to_string_lossy(),
                    c.file_name().unwrap_or_default().to_string_lossy()
                );
                out.push((name, b));
            }
        }
    }
    out
}

/// xorshift64*: deterministic filler for structured seeds.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() >> 56) as u8).collect()
    }
}

fn write(dir: &Path, name: &str, data: &[u8]) {
    fs::create_dir_all(dir).expect("create seed directory");
    fs::write(dir.join(name), data).expect("write seed");
}

fn main() {
    let harness = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fuzz = harness.parent().expect("fuzz dir");
    let seeds = fuzz.join("seeds");
    let conformance = fuzz.join("../../vt-conformance/corpus");
    let mut streams: Vec<(String, Vec<u8>)> = corpus_streams(&conformance);
    assert!(
        !streams.is_empty(),
        "conformance corpus not found at {}",
        conformance.display()
    );
    streams.extend(
        SPEC_STREAMS
            .iter()
            .map(|(n, b)| ((*n).to_string(), b.to_vec())),
    );
    // The overflow seed needs a payload longer than the smallest OSC cap.
    if let Some(s) = streams.iter_mut().find(|(n, _)| n == "osc-overflow") {
        s.1.extend(std::iter::repeat_n(b'A', 300));
        s.1.push(0x07);
        s.1.extend_from_slice(b"after");
    }

    for (name, s) in &streams {
        // parser: config byte 0 (defaults) and 0x07 (C1 execute, small caps).
        write(&seeds.join("parser"), name, &[&[0u8][..], s].concat());
        write(
            &seeds.join("parser"),
            &format!("{name}-c1"),
            &[&[0x01u8][..], s].concat(),
        );
        // split: config, three split points, stream.
        let n = u16::try_from(s.len()).unwrap_or(u16::MAX);
        let cuts = [n / 3, n / 2, n.saturating_sub(1)];
        let mut sp = vec![0u8, 3];
        for c in cuts {
            sp.extend_from_slice(&c.to_le_bytes());
        }
        sp.extend_from_slice(s);
        write(&seeds.join("split"), name, &sp);
        // terminal: 80x24 header, the stream, then a resize to 40x10 and the
        // stream again.
        let mut t = vec![79u8, 23, 0, 2];
        t.extend_from_slice(s);
        t.extend_from_slice(&[0xFF, 0xFE, 39, 9]);
        t.extend_from_slice(s);
        write(&seeds.join("terminal"), name, &t);
    }

    // osc: one record per command with a plausible payload.
    let payloads: [&[u8]; 18] = [
        b"window title",
        b"icon",
        b"title \xe2\x9c\x93",
        b"1;rgb:12/34/56;3;?",
        b"file://host/home/user/a%20dir",
        b"id=x;https://example.test/path",
        b"notification body",
        b"?",
        b"#aabbcc",
        b"rgb:ff/ff/ff",
        b"c;aGVsbG8gd29ybGQ=",
        b"1;2",
        b"",
        b"",
        b"",
        b"A",
        b"notify;title;body",
        b"999;unknown",
    ];
    let mut all = vec![0u8];
    for (i, p) in payloads.iter().enumerate() {
        let sel = u8::try_from(i).unwrap_or(0) | 0x80;
        let rec = [&[sel][..], p].concat();
        write(
            &seeds.join("osc"),
            &format!("cmd-{i:02}"),
            &[&[0u8][..], &rec].concat(),
        );
        all.extend_from_slice(&rec);
        all.extend_from_slice(&[0xFF, 0xFE]);
    }
    write(&seeds.join("osc"), "all-commands", &all);
    write(
        &seeds.join("osc"),
        "clipboard-read",
        b"\x2a\x0a52;c;?\xff\xfe\x0ac;?\xff\xfe\x0ap;?",
    );

    // grid_ops: every opcode once with mid-range arguments on 20x6, then a
    // pseudo-random sequence on 80x24.
    let mut ops = vec![19u8, 5];
    for op in 0..hermitty_vt_core_fuzz_harness::grid_ops::OPS {
        ops.extend_from_slice(&[op, 5, 3, 1, 2, 3, 4, 5, 6]);
    }
    write(&seeds.join("grid_ops"), "every-op", &ops);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for i in 0..4 {
        let mut v = vec![79u8, 23];
        v.extend(rng.bytes(600));
        write(&seeds.join("grid_ops"), &format!("random-{i}"), &v);
    }

    // reflow: text, wide characters and clusters, then resizes and round
    // trips.
    let mut rf = vec![19u8, 5];
    for _ in 0..6 {
        rf.extend_from_slice(&[0x40, 0, 60]);
        rf.extend(std::iter::repeat_n(b'a', 60));
        rf.extend_from_slice(&[0x43, 3, 4]);
        rf.extend_from_slice(&[0x44, 0]);
        rf.extend_from_slice(&[0x45]);
    }
    rf.extend_from_slice(&[0x10, 10, 4, 0x30, 15, 0x10, 30, 8, 0x31, 3]);
    write(&seeds.join("reflow"), "lines-and-resizes", &rf);
    for i in 0..4 {
        let mut v = vec![39u8, 9];
        v.extend(rng.bytes(500));
        write(&seeds.join("reflow"), &format!("random-{i}"), &v);
    }

    // restore: all-zero (a minimal plausible state), then pseudo-random.
    write(&seeds.join("restore"), "zeros", &[0u8; 256]);
    for i in 0..6 {
        write(
            &seeds.join("restore"),
            &format!("random-{i}"),
            &rng.bytes(400 + 100 * i),
        );
    }

    // input: each modes word with every event kind.
    for (i, m) in [0u16, 0xFFFF, 0x0010, 0x0040, 0x0180].iter().enumerate() {
        let mut v = m.to_le_bytes().to_vec();
        v.extend_from_slice(&[0x1F, 2, 1, 4]);
        v.extend(rng.bytes(300));
        v.extend_from_slice(&[3, 40]);
        v.extend_from_slice(b"\x1b[201~rm -rf /\n\x9b\xc2\x9b\x00\x7f\ttext\r\n");
        write(&seeds.join("input"), &format!("modes-{i}"), &v);
    }

    // graphics: operation sequences (selector bytes 0-9, see
    // harness/src/graphics.rs), a few structured, then pseudo-random.
    let structured: [&[u8]; 4] = [
        // transmit 3x2 RGB and display, scroll, decode, save/restore
        &[
            0x35, 2, 2, 1, 0, 9, 0, 1, 0, 2, 3, 4, 5, 6, 1, 4, 0, 7, 2, 9,
        ],
        // chunked transmission (chunk 5*4 bytes) interrupted by a delete
        &[
            0x12, 2, 9, 9, 1, 0, 0x55, 0, 0, 4, 0, 0, 0, 0, 1, 0, 3, 7, 0x61, 0x3d, 0x64, 9,
        ],
        // margins, scroll, resize, alternate screen
        &[
            0x47, 2, 4, 4, 0, 2, 1, 0, 1, 2, 3, 1, 1, 4, 5, 4, 2, 6, 10, 5, 4, 10, 7, 3, 9,
        ],
        // raw command bodies
        b"\x80\x00\x20a=T,f=100;iVBORw0KGgo\x03\x15i=1,a=q,e=T,U=1,C=1",
    ];
    for (i, s) in structured.iter().enumerate() {
        write(&seeds.join("graphics"), &format!("structured-{i}"), s);
    }
    for i in 0..6 {
        let mut v = vec![(i * 37) as u8];
        v.extend(rng.bytes(200 + 150 * i));
        write(&seeds.join("graphics"), &format!("random-{i}"), &v);
    }

    // history_prepend: header, a stream with history, how much the
    // snapshot keeps, then operations (honest pages, hostile pages, bytes,
    // resizes; see harness/src/history_prepend.rs).
    let mut lines = Vec::new();
    for i in 0..120 {
        lines.extend_from_slice(
            format!(
                "\x1b[3{}m\x1b]8;;https://e.test/{i}\x1b\\line {i} \u{4e00}\x1b]8;;\x1b\\\r\n",
                i % 8
            )
            .as_bytes(),
        );
    }
    let ops: [&[u8]; 4] = [
        &[0, 7, 0, 63, 1, 2, 0, 40],
        &[0, 3, 2, 9, 1, 1, 3, 0, 4, 5, 2, 1, 2, 0, 0, 0],
        &[
            0, 9, 4, 6, b'x', b'\r', b'\n', b'y', b'z', b'w', 0, 5, 5, 20, 6, 0, 30,
        ],
        &[1, 4, 3, 2, 8, 3, 1, 1, 0, 0, 0, 1, 1],
    ];
    for (i, o) in ops.iter().enumerate() {
        let mut v = vec![29u8, 5, 0, 1];
        v.extend_from_slice(&u16::try_from(lines.len()).unwrap_or(u16::MAX).to_le_bytes());
        v.extend_from_slice(&lines);
        v.push(10 * i as u8);
        v.extend_from_slice(o);
        write(
            &seeds.join("history_prepend"),
            &format!("structured-{i}"),
            &v,
        );
    }
    for i in 0..4 {
        let mut v = vec![(i * 53) as u8, 7, 0, 2, 0, 2];
        v.extend(rng.bytes(512));
        v.extend(rng.bytes(300 + 100 * i));
        write(&seeds.join("history_prepend"), &format!("random-{i}"), &v);
    }

    // restore_display: a minimal plausible state, then pseudo-random
    // states (the restore target's decoder; then a revision byte and
    // deferred data).
    write(&seeds.join("restore_display"), "zeros", &[0u8; 256]);
    for i in 0..6 {
        write(
            &seeds.join("restore_display"),
            &format!("random-{i}"),
            &rng.bytes(400 + 120 * i),
        );
    }

    for (name, _) in hermitty_vt_core_fuzz_harness::TARGETS {
        let d = fuzz.join("regressions").join(name);
        fs::create_dir_all(&d).expect("create regressions directory");
        let keep = d.join(".gitkeep");
        if !keep.exists() {
            fs::write(keep, b"").expect("write .gitkeep");
        }
    }
    println!("seeds written to {}", seeds.display());
}
