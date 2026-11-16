//! The decoder against well-formed, malformed and hostile input
//! (inline-images spec sections 4.3, 9 and 11).

use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_image::{
    Budget, DecodeError, DecodeJob, Decoder, DecoderOptions, ImageFormat, ImageKey, ImagePixels,
    decode,
};

fn job(format: ImageFormat, zlib: bool, w: u32, h: u32, data: Vec<u8>) -> DecodeJob {
    DecodeJob {
        key: ImageKey(1),
        format,
        zlib,
        width: w,
        height: h,
        data: Arc::from(data),
    }
}

fn budget() -> Arc<Budget> {
    Budget::new(256 << 20)
}

fn png_bytes(
    w: u32,
    h: u32,
    color: png::ColorType,
    depth: png::BitDepth,
    data: &[u8],
    extra: impl FnOnce(&mut png::Encoder<'_, &mut Vec<u8>>),
) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(color);
        e.set_depth(depth);
        extra(&mut e);
        let mut wr = e.write_header().expect("header");
        wr.write_image_data(data).expect("data");
    }
    out
}

#[test]
fn rgb_and_rgba_are_premultiplied() {
    let b = budget();
    let px = decode(
        &job(ImageFormat::Rgb, false, 2, 1, vec![1, 2, 3, 4, 5, 6]),
        &b,
    )
    .unwrap();
    assert_eq!(
        hermitty_image::ImagePixels::rgba(&*px),
        &[1, 2, 3, 255, 4, 5, 6, 255]
    );
    let px = decode(
        &job(ImageFormat::Rgba, false, 1, 1, vec![200, 100, 50, 128]),
        &b,
    )
    .unwrap();
    assert_eq!(hermitty_image::ImagePixels::rgba(&*px), &[100, 50, 25, 128]);
    assert_eq!(b.used(), 8 + 4);
    drop(px);
    assert_eq!(b.used(), 8, "dropping pixels releases the budget");
    assert_eq!(
        decode(&job(ImageFormat::Rgb, false, 2, 1, vec![1, 2, 3]), &b).err(),
        Some(DecodeError::Short)
    );
}

#[test]
fn zlib_exact_short_and_bomb() {
    let b = budget();
    let raw = vec![7u8; 4 * 3 * 3];
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    let px = decode(&job(ImageFormat::Rgba, true, 3, 3, z), &b).unwrap();
    assert_eq!(hermitty_image::ImagePixels::rgba(&*px).len(), 36);
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&raw[..30], 6);
    assert_eq!(
        decode(&job(ImageFormat::Rgba, true, 3, 3, z), &b).err(),
        Some(DecodeError::Short)
    );
    // A bomb: 256 MiB of zeros in a few hundred kilobytes, claimed as a
    // 2x2 image. Refused after inflating at most 17 bytes.
    let zeros = vec![0u8; 64 << 20];
    let bomb = miniz_oxide::deflate::compress_to_vec_zlib(&zeros, 9);
    drop(zeros);
    assert!(bomb.len() < 1 << 20);
    let t = Instant::now();
    assert_eq!(
        decode(&job(ImageFormat::Rgba, true, 2, 2, bomb), &b).err(),
        Some(DecodeError::Corrupt)
    );
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "bomb took {:?}",
        t.elapsed()
    );
    assert_eq!(
        decode(&job(ImageFormat::Rgb, true, 2, 2, b"not zlib".to_vec()), &b).err(),
        Some(DecodeError::Corrupt)
    );
    assert_eq!(b.used(), 36, "failures release their reservation");
}

#[test]
fn png_colour_types_and_depths() {
    use png::{BitDepth as D, ColorType as C};
    let b = budget();
    let cases: Vec<(C, D, Vec<u8>, [u8; 4])> = vec![
        (
            C::Rgba,
            D::Eight,
            vec![255, 0, 0, 128, 0, 0, 0, 0],
            [128, 0, 0, 128],
        ),
        (C::Rgb, D::Eight, vec![1, 2, 3, 4, 5, 6], [1, 2, 3, 255]),
        (C::Grayscale, D::Eight, vec![9, 10], [9, 9, 9, 255]),
        (
            C::GrayscaleAlpha,
            D::Eight,
            vec![200, 0, 0, 0],
            [0, 0, 0, 0],
        ),
        (
            C::Grayscale,
            D::One,
            vec![0b1000_0000],
            [255, 255, 255, 255],
        ),
        (
            C::Rgba,
            D::Sixteen,
            vec![0xff, 0xff, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0],
            [255, 0, 0, 255],
        ),
    ];
    for (color, depth, data, first) in cases {
        let p = png_bytes(2, 1, color, depth, &data, |_| {});
        let px = decode(&job(ImageFormat::Png, false, 2, 1, p), &b)
            .unwrap_or_else(|e| panic!("{color:?} {depth:?}: {e:?}"));
        assert_eq!(
            &hermitty_image::ImagePixels::rgba(&*px)[..4],
            &first,
            "{color:?} {depth:?}"
        );
    }
    // Palette with transparency.
    let p = png_bytes(2, 1, C::Indexed, D::Eight, &[0, 1], |e| {
        e.set_palette(vec![10, 20, 30, 40, 50, 60]);
        e.set_trns(vec![255, 0]);
    });
    let px = decode(&job(ImageFormat::Png, false, 2, 1, p), &b).unwrap();
    assert_eq!(
        hermitty_image::ImagePixels::rgba(&*px),
        &[10, 20, 30, 255, 0, 0, 0, 0]
    );
}

#[test]
fn png_must_match_the_engine_size_and_be_intact() {
    let b = budget();
    let good = png_bytes(
        4,
        4,
        png::ColorType::Rgb,
        png::BitDepth::Eight,
        &[0; 48],
        |_| {},
    );
    assert_eq!(
        decode(&job(ImageFormat::Png, false, 4, 5, good.clone()), &b).err(),
        Some(DecodeError::Corrupt)
    );
    // Truncated anywhere: refused, never a panic; once every image byte is
    // there (only IEND missing) the decoder may accept it, with the same
    // pixels.
    let full = decode(&job(ImageFormat::Png, false, 4, 4, good.clone()), &b).unwrap();
    for n in 0..good.len() {
        match decode(&job(ImageFormat::Png, false, 4, 4, good[..n].to_vec()), &b) {
            Err(_) => {}
            Ok(px) => {
                assert!(n >= good.len() - 12, "prefix {n} accepted");
                assert_eq!(px.rgba(), full.rgba());
            }
        }
    }
    drop(full);
    assert_eq!(b.used(), 0);
}

/// CRC-32 (ISO 3309, as PNG uses) so mutated chunks keep valid checksums
/// and reach the decompressor.
fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn fix_crcs(p: &mut [u8]) {
    let mut i = 8;
    while i + 12 <= p.len() {
        let len = u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]) as usize;
        let end = i + 8 + len;
        if end + 4 > p.len() {
            break;
        }
        let crc = crc32(&p[i + 4..end]);
        p[end..end + 4].copy_from_slice(&crc.to_be_bytes());
        i = end + 4;
    }
}

#[test]
fn mutated_pngs_never_panic() {
    // A structured property test: byte flips inside a valid PNG with the
    // chunk checksums repaired, so the mutations reach the IDAT inflater
    // and the filters.
    let b = budget();
    let data: Vec<u8> = (0..(16 * 16 * 4)).map(|i| (i * 7) as u8).collect();
    let base = png_bytes(
        16,
        16,
        png::ColorType::Rgba,
        png::BitDepth::Eight,
        &data,
        |_| {},
    );
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut ok = 0;
    for _ in 0..3000 {
        let mut p = base.clone();
        for _ in 0..1 + next() % 4 {
            let i = 33 + (next() as usize) % (p.len() - 33);
            p[i] ^= 1 << (next() % 8);
        }
        fix_crcs(&mut p);
        if decode(&job(ImageFormat::Png, false, 16, 16, p), &b).is_ok() {
            ok += 1;
        }
    }
    assert!(ok < 3000);
    assert_eq!(b.used(), 0);
}

#[test]
fn budget_refuses_and_threads_deliver() {
    let small = Budget::new(16 << 20);
    assert_eq!(
        decode(
            &job(
                ImageFormat::Rgba,
                false,
                4096,
                2048,
                vec![0; 4096 * 2048 * 4]
            ),
            &small
        )
        .err(),
        Some(DecodeError::NoMemory)
    );
    let d = Decoder::new(DecoderOptions {
        threads: 2,
        process_max_bytes: 64 << 20,
    });
    let (tx, rx) = std::sync::mpsc::channel();
    for k in 0..8u64 {
        let tx = tx.clone();
        let mut j = job(ImageFormat::Rgb, false, 2, 2, vec![k as u8; 12]);
        j.key = ImageKey(k);
        d.submit(
            j,
            Box::new(move |key, r| {
                let _ = tx.send((key, r.map(|p| p.rgba()[0])));
            }),
        );
    }
    let mut got: Vec<(u64, u8)> = (0..8)
        .map(|_| {
            let (k, r) = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("decoded in time");
            (k.0, r.expect("decodes"))
        })
        .collect();
    got.sort_unstable();
    assert_eq!(got, (0..8).map(|k| (k, k as u8)).collect::<Vec<_>>());
    assert_eq!(d.budget().used(), 0, "results dropped by the callback");
}
