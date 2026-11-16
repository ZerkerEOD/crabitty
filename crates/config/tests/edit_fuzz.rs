//! The editor never panics, whatever the file holds, and whatever it
//! returns as success loads (daily-driver spec 12.4; files are untrusted
//! input). A deterministic generator stands in for a fuzzer so the test
//! runs everywhere.

use hermitty_config::edit::{self, Edit, Table, Value};
use hermitty_config::{Layer, parse_str};

const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/edit-corpus");

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const TOKENS: &[&str] = &[
    "[",
    "]",
    "[[",
    "]]",
    "{",
    "}",
    "=",
    ",",
    ".",
    "\"",
    "'",
    "\"\"\"",
    "'''",
    "#",
    "\n",
    "\r\n",
    "\r",
    " ",
    "\t",
    "font",
    "size",
    "colors",
    "keybinds",
    "shell",
    "env",
    "theme",
    "12.5",
    "1_0",
    "0x1f",
    "true",
    "inf",
    "nan",
    "1979-05-27",
    "\\",
    "\\u0000",
    "\u{feff}",
    "é",
    "\0",
    "x.y",
    "[font]",
    "[font.size]",
    "font.size = 1",
    "theme = {",
    "a = [",
    "[[keybinds]]",
];

fn edits(rng: &mut Rng) -> Vec<Edit> {
    let paths = [
        "font.size",
        "font.family",
        "font.ligatures",
        "theme",
        "theme.dark",
        "colors.foreground",
        "colors.palette",
        "cursor.shape",
        "shell.env",
        "shell.env.X",
        "keybinds",
        "window.padding",
        "version",
        "mouse.scroll_lines",
        "search.max_matches",
    ];
    let values = || -> Vec<Value> {
        let mut t = Table::new();
        t.insert("dark".into(), "a".into());
        t.insert("light".into(), "b".into());
        vec![
            Value::from(12.5),
            Value::from(3),
            Value::from(true),
            Value::from("bar"),
            Value::from("#102030"),
            Value::Array(vec!["a".into(), "b".into()]),
            Value::Array(vec![]),
            Value::Table(t),
            Value::Table(Table::new()),
        ]
    };
    let n = 1 + rng.below(3);
    (0..n)
        .map(|_| {
            let path = paths[rng.below(paths.len())];
            if rng.below(3) == 0 {
                Edit::unset(path)
            } else {
                let vs = values();
                Edit::set(path, vs[rng.below(vs.len())].clone())
            }
        })
        .collect()
}

fn check(text: &str, rng: &mut Rng) {
    let e = edits(rng);
    if let Ok(out) = edit::apply_edits(text, &e) {
        parse_str(&out, Layer::User)
            .unwrap_or_else(|r| panic!("accepted an invalid result for {text:?} {e:?}: {r:?}"));
    }
    let _ = edit::preview(text, &e);
}

#[test]
fn arbitrary_bytes_never_panic() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..1500 {
        let len = rng.below(200);
        let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let text = String::from_utf8_lossy(&bytes);
        check(&text, &mut rng);
    }
}

#[test]
fn token_soup_never_panics() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for _ in 0..3000 {
        let n = rng.below(30);
        let text: String = (0..n).map(|_| TOKENS[rng.below(TOKENS.len())]).collect();
        check(&text, &mut rng);
    }
}

#[test]
fn mutated_corpus_never_panics() {
    let files: Vec<String> = std::fs::read_dir(CORPUS)
        .expect("corpus")
        .map(|e| std::fs::read_to_string(e.expect("entry").path()).expect("read"))
        .collect();
    let mut rng = Rng(0x0dd_ba11_cafe_f00d);
    for _ in 0..2000 {
        let mut text = files[rng.below(files.len())].clone().into_bytes();
        for _ in 0..1 + rng.below(4) {
            if text.is_empty() {
                break;
            }
            let at = rng.below(text.len());
            match rng.below(3) {
                0 => {
                    text.remove(at);
                }
                1 => {
                    let tok = TOKENS[rng.below(TOKENS.len())].as_bytes();
                    text.splice(at..at, tok.iter().copied());
                }
                _ => text[at] = rng.next() as u8,
            }
        }
        check(&String::from_utf8_lossy(&text), &mut rng);
    }
}

#[test]
fn huge_inputs_are_refused_not_processed() {
    let big = format!("[font]\nsize = 12.0\n{}", "# pad\n".repeat(200_000));
    assert!(edit::apply_edits(&big, &[Edit::set("font.size", 13.0)]).is_err());
    let deep = format!("x = {}{}", "[".repeat(5000), "]".repeat(5000));
    let _ = edit::apply_edits(&deep, &[Edit::set("font.size", 13.0)]);
    let mut v = Value::from(1);
    for _ in 0..1000 {
        v = Value::Array(vec![v]);
    }
    assert!(edit::apply_edits("", &[Edit::set("font.family", v)]).is_err());
}
