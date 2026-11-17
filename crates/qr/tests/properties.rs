//! Properties of the encoder (supporter-services spec 7.8, 23.1): every
//! input up to the capacity reads back through our own reader (format and
//! version information, unmasking, the Reed-Solomon check of every block,
//! the byte segment), in the smallest version, with every mask.

use hermitty_qr::{MAX_BYTES, MAX_VERSION, QrError, encode, encode_with_mask, read};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// The byte-mode capacities at level M of versions 1 to 25 (the
/// standard's capacity table).
const CAPACITY: [usize; 25] = [
    14, 26, 42, 62, 84, 106, 122, 152, 180, 213, 251, 287, 331, 362, 412, 450, 504, 560, 624, 666,
    711, 779, 857, 911, 997,
];

fn version_of(size: usize) -> usize {
    (size - 17) / 4
}

#[test]
fn every_length_reads_back_in_the_smallest_version() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // Every length up to 200, every 13th after it, and both sides of each
    // version's capacity (a debug build encodes a version 25 symbol in
    // tens of milliseconds).
    let mut lengths: Vec<usize> = (0..=200).chain((201..=MAX_BYTES).step_by(13)).collect();
    lengths.extend(CAPACITY.iter().flat_map(|&c| [c, c + 1]));
    lengths.retain(|&l| l <= MAX_BYTES);
    for len in lengths {
        let input = rng.bytes(len);
        let m = encode(&input).unwrap();
        let v = version_of(m.size);
        let smallest = CAPACITY.iter().position(|&c| c >= len).unwrap() + 1;
        assert_eq!(v, smallest, "length {len}");
        assert_eq!(read::data(&m).as_deref(), Ok(&input[..]), "length {len}");
    }
    assert_eq!(CAPACITY[usize::from(MAX_VERSION) - 1], MAX_BYTES);
    assert_eq!(encode(&rng.bytes(MAX_BYTES + 1)), Err(QrError::TooLong));
}

#[test]
fn every_mask_reads_back() {
    let mut rng = Rng(7);
    for len in [0, 1, 14, 15, 106, 180, 181, 500, MAX_BYTES] {
        let input = rng.bytes(len);
        let chosen = read::format(&encode(&input).unwrap()).unwrap().mask;
        for mask in 0..8 {
            let m = encode_with_mask(&input, mask).unwrap();
            let f = read::format(&m).unwrap();
            assert_eq!((f.level, f.mask), (0, mask), "length {len}");
            assert_eq!(read::data(&m).as_deref(), Ok(&input[..]), "length {len}");
            if mask == chosen {
                assert_eq!(m, encode(&input).unwrap());
            }
        }
        // Mask numbers are taken modulo 8.
        assert_eq!(encode_with_mask(&input, 8 + chosen), encode(&input));
    }
}

#[test]
fn a_corrupted_codeword_fails_the_block_check() {
    // Turning one data module fails the Reed-Solomon check (the reader
    // corrects nothing); the bottom-right module is the first data bit.
    let input = b"a pairing URI stand-in";
    let mut m = encode(input).unwrap();
    let (x, y) = (m.size - 1, m.size - 1);
    m.set(x, y, !m.get(x, y));
    assert!(matches!(read::data(&m), Err(read::ReadError::Block(_))));
}

#[test]
fn encoding_is_deterministic() {
    let mut rng = Rng(3);
    let input = rng.bytes(300);
    assert_eq!(encode(&input), encode(&input));
}
