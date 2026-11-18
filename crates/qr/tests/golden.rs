//! Golden matrices (supporter-services spec 7.8): twelve inputs at
//! versions 1, 2, 7, 10, 15, 20 and 25, recorded with the system's
//! `qrencode` (`golden/COMMANDS.txt`). Our symbol must equal the recorded
//! one; where only the mask choice differs, the symbol made with the
//! recorded mask must equal it and the fixture must be listed in
//! `MASK_DIFFERS` (spec 7.8: "the difference is reported").

use std::path::Path;

use hermitty_qr::{QrMatrix, encode, encode_with_mask, read};

/// Fixtures whose mask choice differs from the recorded encoder's. 08
/// (version 10): we choose mask 4 (penalty 2719 by our reading of the
/// rules), `qrencode` chose mask 0 (2753 by ours); the codeword placement
/// is equal. Which detail of the penalty rules the two encoders read
/// differently is not known.
const MASK_DIFFERS: &[&str] = &["08"];

fn golden(name: &str) -> (Vec<u8>, QrMatrix) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let input = std::fs::read(dir.join(format!("{name}.bin"))).unwrap();
    let text = std::fs::read_to_string(dir.join(format!("{name}.txt"))).unwrap();
    let rows: Vec<&str> = text.lines().collect();
    let mut m = QrMatrix::new(rows.len());
    for (y, row) in rows.iter().enumerate() {
        assert_eq!(row.len(), rows.len(), "{name}: row {y}");
        for (x, c) in row.chars().enumerate() {
            m.set(x, y, c == '#');
        }
    }
    (input, m)
}

fn names() -> Vec<String> {
    (1..=12).map(|k| format!("{k:02}")).collect()
}

#[test]
fn our_reader_reads_the_recorded_symbols() {
    for name in names() {
        let (input, m) = golden(&name);
        let f = read::format(&m).unwrap_or_else(|| panic!("{name}: format"));
        assert_eq!(f.level, 0b00, "{name}: level M");
        assert_eq!(read::data(&m).as_deref(), Ok(&input[..]), "{name}");
    }
}

#[test]
fn our_symbols_equal_the_recorded_ones() {
    let mut differs = Vec::new();
    for name in names() {
        let (input, want) = golden(&name);
        let ours = encode(&input).unwrap();
        assert_eq!(ours.size, want.size, "{name}: version");
        if ours == want {
            continue;
        }
        let theirs = read::format(&want).unwrap().mask;
        let mine = read::format(&ours).unwrap().mask;
        assert_ne!(mine, theirs, "{name}: same mask, different modules");
        assert_eq!(
            encode_with_mask(&input, theirs).unwrap(),
            want,
            "{name}: different codeword placement"
        );
        eprintln!("{name}: mask {mine}, recorded mask {theirs}");
        differs.push(name);
    }
    assert_eq!(differs, MASK_DIFFERS);
}

#[test]
fn the_recorded_versions() {
    let want = [1, 1, 2, 2, 7, 7, 10, 10, 15, 20, 25, 25];
    for (name, v) in names().iter().zip(want) {
        let (_, m) = golden(name);
        assert_eq!(read::version(&m), Some(v), "{name}");
    }
}
