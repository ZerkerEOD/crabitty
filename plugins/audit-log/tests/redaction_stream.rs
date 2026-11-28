//! Redaction of command output as it arrives (best effort): the output
//! corpus (`tests/redaction-corpus/output-*.txt`), secrets split by colour
//! sequences, across events, inside `\r` progress lines, in lines longer
//! than the buffer, at a cut; what is accepted (help pages fire the
//! rules); invalid UTF-8 around a match; and that any split of the stream
//! gives the same result as none.

use crabitty_plugin_audit_log::redact::{MARK_PREFIX, Redactor};
use crabitty_plugin_audit_log::redact_stream::{
    LINE_TEXT, MAX_MARK, OVERLAP, StreamRedactor, redact_all,
};

/// Decodes `\e`, `\r`, `\n`, `\xHH`; returns the bytes and the split
/// points (`|`) and secrets (`«…»`).
fn decode(line: &str) -> (Vec<u8>, Vec<usize>, Vec<Vec<u8>>) {
    let mut out = Vec::new();
    let mut splits = Vec::new();
    let mut secrets = Vec::new();
    let mut open: Option<usize> = None;
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '|' => splits.push(out.len()),
            '«' => open = Some(out.len()),
            '»' => {
                let a = open.take().unwrap();
                secrets.push(out[a..].to_vec());
            }
            '\\' => match it.next().unwrap() {
                'e' => out.push(0x1b),
                'r' => out.push(b'\r'),
                'n' => out.push(b'\n'),
                'x' => {
                    let h: String = [it.next().unwrap(), it.next().unwrap()].iter().collect();
                    out.push(u8::from_str_radix(&h, 16).unwrap());
                }
                o => panic!("escape {o}"),
            },
            c => {
                let mut b = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            }
        }
    }
    // A secret split by `|` or escapes: its parts are what must go.
    (out, splits, secrets)
}

fn corpus(name: &str) -> Vec<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/redaction-corpus")
        .join(name);
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Runs `input` through one redactor in the pieces `splits` cut it into.
fn split_run(r: &Redactor, input: &[u8], splits: &[usize]) -> (Vec<u8>, Vec<String>) {
    let mut s = StreamRedactor::new();
    let mut out = Vec::new();
    let mut at = 0;
    for &p in splits.iter().chain(std::iter::once(&input.len())) {
        s.push(r, &input[at..p], &mut out);
        at = p;
    }
    s.finish(r, &mut out);
    (out, s.fired_list())
}

/// The pieces of a secret between escape sequences and line ends (what
/// a reader of the screen sees as its parts), two bytes or longer.
fn visible_parts(secret: &[u8]) -> Vec<Vec<u8>> {
    let mut parts = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0;
    while i < secret.len() {
        match secret[i] {
            0x1b => {
                parts.push(std::mem::take(&mut cur));
                i += 1;
                if secret.get(i) == Some(&b'[') {
                    i += 1;
                    while i < secret.len() && !(0x40..=0x7e).contains(&secret[i]) {
                        i += 1;
                    }
                }
                i += 1;
            }
            b'\n' | b'\r' => {
                parts.push(std::mem::take(&mut cur));
                i += 1;
            }
            b => {
                cur.push(b);
                i += 1;
            }
        }
    }
    parts.push(cur);
    parts.into_iter().filter(|p| p.len() >= 2).collect()
}

#[test]
fn output_corpus_true_positives() {
    let r = Redactor::builtin();
    let mut n = 0;
    let mut failures = Vec::new();
    for line in corpus("output-positive.txt") {
        let (rule, marked) = line.split_once('\t').unwrap();
        let (input, splits, secrets) = decode(marked);
        let (whole, fired) = split_run(&r, &input, &[]);
        let (split, _) = split_run(&r, &input, &splits);
        let prefix = decode(&marked[..marked.find('«').unwrap()]).0;
        let leaked: Vec<String> = secrets
            .iter()
            .flat_map(|s| visible_parts(s))
            .filter(|p| contains(&whole, p))
            .map(|p| String::from_utf8_lossy(&p).into_owned())
            .collect();
        let named = fired.iter().any(|f| f.starts_with(&format!("{rule}:")));
        let prefixed = rule == "private-key" || whole.starts_with(&prefix);
        if !leaked.is_empty() || !named || !prefixed || whole != split {
            failures.push(format!(
                "{marked}\n  -> {:?} {fired:?} leaked {leaked:?}",
                String::from_utf8_lossy(&whole)
            ));
        }
        assert!(contains(&whole, MARK_PREFIX.as_bytes()));
        n += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(n >= 12, "{n}");
}

#[test]
fn output_corpus_false_positives_pass_unchanged() {
    let r = Redactor::builtin();
    for line in corpus("output-negative.txt") {
        let (input, _, _) = decode(&line);
        let (out, fired) = redact_all(&r, &input);
        assert_eq!(out, input, "{line}");
        assert!(fired.is_empty(), "{line}: {fired:?}");
    }
}

#[test]
fn a_secret_split_by_colour_sequences_goes_whole() {
    // The colour sequences inside the match go with it; the one before
    // it stays.
    let r = Redactor::builtin();
    let (out, _) = redact_all(&r, b"TOKEN=\x1b[31mab\x1b[1mcd\x1b[0mef ok\n");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "TOKEN=\x1b[31m[REDACTED:env-assignment] ok\n"
    );
}

#[test]
fn a_secret_across_two_data_events() {
    let r = Redactor::builtin();
    let input = b"export AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI\n";
    for at in 0..=input.len() {
        let (out, fired) = split_run(&r, input, &[at]);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "export AWS_SECRET_ACCESS_KEY=[REDACTED:env-assignment]\n",
            "split at {at}"
        );
        assert_eq!(fired, ["env-assignment:1"]);
    }
}

#[test]
fn a_secret_inside_a_progress_line() {
    let r = Redactor::builtin();
    let (out, _) = redact_all(&r, b"10%\r50%\rDB_PASSWORD=opensesame\r100%\r\n");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "10%\r50%\rDB_PASSWORD=[REDACTED:env-assignment]\r100%\r\n"
    );
}

#[test]
fn a_secret_in_a_line_longer_than_the_buffer() {
    let r = Redactor::builtin();
    // Around every window boundary: the overlap keeps the match whole.
    for pad in [
        0,
        LINE_TEXT - OVERLAP - 20,
        LINE_TEXT - 30,
        LINE_TEXT - 5,
        LINE_TEXT + 7,
        3 * LINE_TEXT - OVERLAP + 3,
    ] {
        let mut input = vec![b'x'; pad];
        input.extend_from_slice(b" GITHUB_TOKEN=abcdef123456 ");
        input.extend(std::iter::repeat_n(b'y', 9000));
        input.push(b'\n');
        let (out, fired) = redact_all(&r, &input);
        assert!(!contains(&out, b"abcdef123456"), "pad {pad}");
        assert_eq!(fired, [("env-assignment".to_owned(), 1)], "pad {pad}");
        assert_eq!(
            out.len(),
            input.len() - 12 + "[REDACTED:env-assignment]".len()
        );
    }
}

#[test]
fn a_cut_flushes_and_starts_again() {
    // Pinned: the part before the cut is matched on its own; what follows
    // the cut starts a new line.
    let r = Redactor::builtin();
    let mut s = StreamRedactor::new();
    let mut out = Vec::new();
    s.push(&r, b"TOKEN=abcd", &mut out);
    assert!(out.is_empty(), "held until the line ends");
    s.finish(&r, &mut out);
    s.push(&r, b"\x1b[0mmore\n", &mut out);
    s.finish(&r, &mut out);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "TOKEN=[REDACTED:env-assignment]\x1b[0mmore\n"
    );
}

#[test]
fn help_text_that_looks_like_a_secret_is_hidden_too() {
    // Accepted: rules written for command lines fire on documentation.
    let r = Redactor::builtin();
    let (out, fired) = redact_all(&r, b"  --password PASSWORD  the database password\n");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "  --password [REDACTED:secret-flag]  the database password\n"
    );
    assert_eq!(fired, [("secret-flag".to_owned(), 1)]);
}

#[test]
fn invalid_utf8_around_a_match_passes_untouched() {
    let r = Redactor::builtin();
    let input = b"\xff\x80 TOKEN=s3cret \xc3\x28 \xe2\x82\n";
    let (out, _) = redact_all(&r, input);
    let mut want = b"\xff\x80 TOKEN=".to_vec();
    want.extend_from_slice(b"[REDACTED:env-assignment] \xc3\x28 \xe2\x82\n");
    assert_eq!(out, want);
}

#[test]
fn any_split_gives_the_same_output_within_the_bound() {
    let r = Redactor::builtin();
    let mut samples: Vec<Vec<u8>> = corpus("output-positive.txt")
        .iter()
        .chain(&corpus("output-negative.txt"))
        .map(|l| decode(l.split_once('\t').map_or(l, |x| x.1)).0)
        .collect();
    samples.push(b"a\x1b]52;c;c2VjcmV0\x07b TOKEN=q\x1bPq#0\x1b\\z\n".to_vec());
    let mut seed = 0x1234_5678_u64;
    for s in &samples {
        let (whole, f1) = redact_all(&r, s);
        assert!(whole.len() <= MAX_MARK * s.len() + MAX_MARK);
        for _ in 0..40 {
            let mut cuts: Vec<usize> = (0..3)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed % (s.len() as u64 + 1)) as usize
                })
                .collect();
            cuts.sort_unstable();
            let (out, f2) = split_run(&r, s, &cuts);
            assert_eq!(out, whole, "{:?} at {cuts:?}", String::from_utf8_lossy(s));
            assert_eq!(f2.len(), f1.len());
        }
    }
}

/// `input` split at every byte position gives `want`, and counts `n`
/// control strings.
fn every_split(input: &[u8], want: &[u8], n: u64) {
    let r = Redactor::builtin();
    for at in 0..=input.len() {
        let (out, fired) = split_run(&r, input, &[at]);
        assert_eq!(
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(want),
            "{:?} split at {at}",
            String::from_utf8_lossy(input)
        );
        let strings: Vec<&String> = fired.iter().filter(|f| f.starts_with("strings:")).collect();
        if n == 0 {
            assert!(strings.is_empty(), "{fired:?}");
        } else {
            assert_eq!(strings, [&format!("strings:{n}")], "split at {at}");
        }
    }
}

#[test]
fn osc_sequences_are_not_stored() {
    every_split(b"a\x1b]0;my title\x07b\n", b"ab\n", 1);
    every_split(b"\x1b]7;file://host/home/u\x1b\\$ ls\n", b"$ ls\n", 1);
    every_split(
        b"see \x1b]8;;https://bob:pa55@example.com/\x1b\\the link\x1b]8;;\x1b\\ now\n",
        b"see the link now\n",
        2,
    );
    every_split(b"a\x1b]52;c;c2VjcmV0\x07b\n", b"ab\n", 1);
    every_split(
        b"\x1b]133;D;0\x07\x1b[1mbold\x1b[0m\n",
        b"\x1b[1mbold\x1b[0m\n",
        1,
    );
}

#[test]
fn dcs_apc_pm_and_sos_are_not_stored() {
    every_split(b"a\x1bP1$r0m\x1b\\b\n", b"ab\n", 1);
    every_split(b"a\x1b_Gf=100;AAAA\x1b\\b\n", b"ab\n", 1);
    every_split(b"a\x1b^private\x1b\\b\n", b"ab\n", 1);
    every_split(b"a\x1bXstart of string\x1b\\b\n", b"ab\n", 1);
}

#[test]
fn unterminated_strings_end_as_a_terminal_ends_them() {
    // CAN and SUB abort; the ESC of the next sequence ends it and stays.
    every_split(b"a\x1b]0;title\x18b\n", b"ab\n", 1);
    every_split(b"a\x1bPdata\x1ab\n", b"ab\n", 1);
    every_split(b"a\x1b]0;title\x1b[31mb\n", b"a\x1b[31mb\n", 1);
    // Unterminated to the end of the output: nothing of it is kept.
    every_split(b"a\x1b]0;never ends\n and more", b"a", 1);
}

#[test]
fn eight_bit_strings_only_where_the_stream_is_not_utf8() {
    every_split(b"a\x9d0;title\x9cb\n", b"ab\n", 1);
    every_split(b"a\x90q#0\x9cb\n", b"ab\n", 1);
    every_split(b"a\x9fapc\x9cb\n", b"ab\n", 1);
    every_split(b"a\x9epm\x9cb\n", b"ab\n", 1);
    every_split(b"a\x98sos\x9cb\n", b"ab\n", 1);
    // As part of a UTF-8 character the same bytes are text: "Ý" is C3 9D.
    every_split("café Ý\n".as_bytes(), "café Ý\n".as_bytes(), 0);
    // Inside a string a UTF-8 character ending in 9C ("Ŝ", C5 9C) does
    // not end it.
    every_split("a\x1b]0;Ŝx\x07b\n".as_bytes(), b"ab\n", 1);
}
