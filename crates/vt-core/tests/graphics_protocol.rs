//! Inline images: commands, responses, geometry, chunking, limits
//! (`docs/specs/inline-images.md` sections 3 to 6 and 9). Response strings
//! follow the published protocol page exactly.

mod graphics_support;

use std::sync::Arc;

use graphics_support::*;
use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::graphics::{DecodeError, ImageFormat, ImageState, OwnedPixels};

#[test]
fn query_then_da1_answers_in_order() {
    // The documented detection recipe.
    let mut t = term(80, 24);
    let r = feed(&mut t, "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
    assert!(r.starts_with("\x1b_Gi=31;OK\x1b\\\x1b[?"), "{r:?}");
    assert_eq!(t.images().count(), 0, "a query stores nothing");
}

#[test]
fn query_reports_errors_and_stores_nothing() {
    let mut t = term(80, 24);
    // 1x1 RGB needs 3 bytes; "AAA=" is 2.
    assert_eq!(
        feed(&mut t, &cmd("i=1,a=q,s=1,v=1,f=24", "AAA=")),
        "\x1b_Gi=1;ENODATA:insufficient image data\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("i=2,a=q,f=100", &b64(b"not a png"))),
        "\x1b_Gi=2;EBADPNG:invalid PNG header\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("i=3,a=q,f=100", &b64(&png_header(4, 4)))),
        "\x1b_Gi=3;OK\x1b\\"
    );
    assert_eq!(t.images().count(), 0);
}

#[test]
fn transmit_rgba_answers_at_once_and_queues_a_decode() {
    let mut t = term(80, 24);
    assert_eq!(send_rgba(&mut t, "i=7", 3, 2), "\x1b_Gi=7;OK\x1b\\");
    let info: Vec<_> = t.images().collect();
    assert_eq!(info.len(), 1);
    assert_eq!((info[0].id, info[0].width, info[0].height), (7, 3, 2));
    assert_eq!(info[0].state, ImageState::Pending);
    let jobs = decode_all(&mut t);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].format, ImageFormat::Rgba);
    assert_eq!(jobs[0].data.len(), 24);
    assert!(!jobs[0].zlib);
    assert_eq!(replies(&mut t), "", "already answered");
    assert_eq!(t.images().next().unwrap().state, ImageState::Ready);
    assert!(t.image_pixels(info[0].key).is_some());
    // Jobs are handed out once.
    let mut again = Vec::new();
    t.take_image_decodes(&mut again);
    assert!(again.is_empty());
    // No id: no response at all.
    assert_eq!(send_rgba(&mut t, "", 1, 1), "");
}

#[test]
fn png_and_zlib_answer_after_decoding() {
    let mut t = term(80, 24);
    assert_eq!(feed(&mut t, &cmd("i=5,f=100", &b64(&png_header(4, 3)))), "");
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    assert_eq!((jobs[0].width, jobs[0].height), (4, 3));
    assert_eq!(jobs[0].format, ImageFormat::Png);
    t.finish_image_decode(
        jobs[0].key,
        Ok(Arc::new(OwnedPixels {
            width: 4,
            height: 3,
            data: vec![0; 48],
        })),
    );
    assert_eq!(replies(&mut t), "\x1b_Gi=5;OK\x1b\\");

    // A failure answers with the decoder's code; wrong-size pixels count
    // as corrupt.
    feed(&mut t, &cmd("i=6,f=24,s=2,v=2,o=z", &b64(b"zz")));
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    assert!(jobs[0].zlib);
    t.finish_image_decode(jobs[0].key, Err(DecodeError::Short));
    assert_eq!(
        replies(&mut t),
        "\x1b_Gi=6;ENODATA:insufficient image data\x1b\\"
    );
    feed(&mut t, &cmd("i=8,f=100", &b64(&png_header(2, 2))));
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    t.finish_image_decode(
        jobs[0].key,
        Ok(Arc::new(OwnedPixels {
            width: 3,
            height: 2,
            data: vec![0; 24],
        })),
    );
    assert_eq!(
        replies(&mut t),
        "\x1b_Gi=8;EBADPNG:corrupt image data\x1b\\"
    );
    let failed = t.images().find(|i| i.id == 8).unwrap();
    assert_eq!(failed.state, ImageState::Failed);
    // A result for a replaced image is ignored.
    t.finish_image_decode(failed.key, Err(DecodeError::Corrupt));
    assert_eq!(replies(&mut t), "");
}

#[test]
fn quiet_levels() {
    let mut t = term(80, 24);
    assert_eq!(send_rgba(&mut t, "i=1,q=1", 1, 1), "");
    assert_eq!(
        feed(&mut t, &cmd("i=2,q=1,f=24,s=1,v=1", "")),
        "\x1b_Gi=2;ENODATA:insufficient image data\x1b\\"
    );
    assert_eq!(feed(&mut t, &cmd("i=2,q=2,f=24,s=1,v=1", "")), "");
    assert_eq!(feed(&mut t, &cmd("a=p,i=99,q=2", "")), "");
}

#[test]
fn size_checks() {
    let mut t = term(80, 24);
    assert_eq!(
        feed(&mut t, &cmd("i=1,f=32", "AAAA")),
        "\x1b_Gi=1;EINVAL:width and height are required\x1b\\"
    );
    // Extra data is ignored.
    let data = b64(&[9u8; 7]);
    assert_eq!(
        feed(&mut t, &cmd("i=2,f=24,s=2,v=1", &data)),
        "\x1b_Gi=2;OK\x1b\\"
    );
    let jobs = decode_all(&mut t);
    assert_eq!(jobs[0].data.len(), 6);
    assert_eq!(
        feed(&mut t, &cmd("i=3,f=24,s=20000,v=1", "")),
        "\x1b_Gi=3;EFBIG:image too large\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("i=4,f=24,s=10000,v=10000", "")),
        "\x1b_Gi=4;EFBIG:image too large\x1b\\"
    );
}

#[test]
fn malformed_and_conflicting_keys() {
    let mut t = term(80, 24);
    assert_eq!(
        feed(&mut t, &cmd("i=1,s=x", "")),
        "\x1b_Gi=1;EINVAL:malformed command\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("i=1,I=2", "")),
        "\x1b_Gi=1,I=2;EINVAL:i and I cannot be used together\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("i=1,a=Z", "")),
        "\x1b_Gi=1;EINVAL:unknown action\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("i=1,f=32,s=1,v=1", "AA!A")),
        "\x1b_Gi=1;EINVAL:invalid base64 data\x1b\\"
    );
    // Without an id malformed commands vanish silently.
    assert_eq!(feed(&mut t, &cmd("s=x", "")), "");
    // Other APC strings are ignored.
    assert_eq!(feed(&mut t, "\x1b_Hi=1\x1b\\"), "");
}

#[test]
fn file_and_shared_memory_media_are_refused() {
    let mut t = term(80, 24);
    for medium in ["f", "t", "s"] {
        let path = b64(b"/etc/passwd");
        assert_eq!(
            feed(&mut t, &cmd(&format!("i=4,t={medium},f=100"), &path)),
            "\x1b_Gi=4;EINVAL:transmission medium not supported\x1b\\"
        );
    }
    assert_eq!(t.images().count(), 0);
}

#[test]
fn unsupported_features_answer_einval() {
    let mut t = term(80, 24);
    send_rgba(&mut t, "i=1", 1, 1);
    for (keys, msg) in [
        ("a=f,i=1", "EINVAL:animation is not supported"),
        ("a=a,i=1", "EINVAL:animation is not supported"),
        ("a=c,i=1", "EINVAL:animation is not supported"),
        (
            "a=p,i=1,U=1",
            "EINVAL:unicode placeholders are not supported",
        ),
        (
            "a=p,i=1,P=2,Q=3",
            "EINVAL:relative placements are not supported",
        ),
        ("i=2,f=8,s=1,v=1", "EINVAL:unsupported format"),
        (
            "i=2,f=100,o=z",
            "EINVAL:compressed PNG data is not supported",
        ),
        ("i=2,f=24,s=1,v=1,o=x", "EINVAL:unsupported compression"),
    ] {
        let id = if keys.contains("i=2") { 2 } else { 1 };
        assert_eq!(
            feed(&mut t, &cmd(keys, "")),
            format!("\x1b_Gi={id};{msg}\x1b\\"),
            "{keys}"
        );
    }
    assert!(placements(&t).is_empty());
}

#[test]
fn feature_queries() {
    let mut t = term(80, 24);
    // The documentation's example, for a terminal without placeholders.
    assert_eq!(
        feed(&mut t, &cmd("a=q,i=31,e=T,U=1,C=1", "")),
        "\x1b_Gi=31,e=T,C=1;OK\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("a=q,i=31,e=f,r=1,X=1", "")),
        "\x1b_Gi=31;OK\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("a=q,i=32,e=t,f=100,t=f,o=z,s=4", "")),
        "\x1b_Gi=32,e=t,f=100,o=z,s=4;OK\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("a=q,i=33,e=d,d=F", "")),
        "\x1b_Gi=33,e=d;OK\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("a=q,i=33,e=d,d=Z,z=-1", "")),
        "\x1b_Gi=33,e=d,d=Z,z=-1;OK\x1b\\"
    );
    // No id: no reply. It does not disturb a transmission in progress.
    assert_eq!(feed(&mut t, &cmd("a=q,e=T", "")), "");
    feed(&mut t, &cmd("i=9,f=24,s=1,v=1,m=1", "AA"));
    feed(&mut t, &cmd("a=q,i=31,e=T", ""));
    assert!(t.image_upload_in_progress());
    assert_eq!(feed(&mut t, &cmd("m=0", "AA")), "\x1b_Gi=9;OK\x1b\\");
}

#[test]
fn transmit_and_display_geometry_and_cursor() {
    let mut t = term(80, 24);
    feed(&mut t, "\x1b[3;5H");
    // 25 x 45 pixels at 10 x 20 per cell: 3 x 3 cells.
    assert_eq!(send_rgba(&mut t, "a=T,i=1", 25, 45), "\x1b_Gi=1;OK\x1b\\");
    let p = placements(&t);
    assert_eq!(p.len(), 1);
    assert_eq!((p[0].row, p[0].col, p[0].cols, p[0].rows), (2, 4, 3, 3));
    assert_eq!(p[0].dest, [0, 0, 25, 45]);
    assert_eq!(p[0].src, [0, 0, 25, 45]);
    assert_eq!(p[0].cell, (10, 20));
    // Down by rows, right by cols.
    assert_eq!(cursor(&t), (5, 7));

    // C=1: the cursor stays.
    feed(&mut t, "\x1b[1;1H");
    send_rgba(&mut t, "a=T,i=2,C=1,X=3,Y=50", 5, 5);
    assert_eq!(cursor(&t), (0, 0));
    let p = placements(&t);
    // Y is clamped below the cell height.
    assert_eq!(p[1].dest, [3, 19, 5, 5]);
    assert_eq!((p[1].cols, p[1].rows), (1, 2));
}

#[test]
fn scaling_to_columns_and_rows() {
    let mut t = term(80, 24);
    send_rgba(&mut t, "i=1", 25, 45);
    feed(&mut t, &cmd("a=p,i=1,c=4,C=1", ""));
    feed(&mut t, &cmd("a=p,i=1,r=3,C=1", ""));
    feed(&mut t, &cmd("a=p,i=1,c=4,r=2,C=1", ""));
    feed(&mut t, &cmd("a=p,i=1,x=5,y=5,w=10,h=1000,C=1", ""));
    let p = placements(&t);
    // c=4: 40 px wide, height from the aspect ratio.
    assert_eq!(p[0].dest, [0, 0, 40, 72]);
    assert_eq!((p[0].cols, p[0].rows), (4, 4));
    // r=3: 60 px high.
    assert_eq!(p[1].dest, [0, 0, 33, 60]);
    assert_eq!((p[1].cols, p[1].rows), (4, 3));
    // Both: fitted into 40 x 40 and centred.
    assert_eq!(p[2].dest, [9, 0, 22, 40]);
    assert_eq!((p[2].cols, p[2].rows), (4, 2));
    // Source rectangle cut to the image.
    assert_eq!(p[3].src, [5, 5, 10, 40]);
    assert_eq!(
        feed(&mut t, &cmd("a=p,i=1,x=25", "")),
        "\x1b_Gi=1;EINVAL:source rectangle outside the image\x1b\\"
    );
}

#[test]
fn put_ids_numbers_and_replacement() {
    let mut t = term(80, 24);
    assert_eq!(
        feed(&mut t, &cmd("a=p,i=4", "")),
        "\x1b_Gi=4;ENOENT:image not found\x1b\\"
    );
    send_rgba(&mut t, "i=4,q=1", 10, 20);
    assert_eq!(
        feed(&mut t, &cmd("a=p,i=4,p=7,C=1", "")),
        "\x1b_Gi=4,p=7;OK\x1b\\"
    );
    feed(&mut t, "\x1b[5;5H");
    feed(&mut t, &cmd("a=p,i=4,p=7,C=1,q=1", ""));
    let p = placements(&t);
    assert_eq!(p.len(), 1, "same i and p replace");
    assert_eq!((p[0].row, p[0].col, p[0].id), (4, 4, 7));
    feed(&mut t, &cmd("a=p,i=4,C=1,q=1", ""));
    feed(&mut t, &cmd("a=p,i=4,C=1,q=1", ""));
    assert_eq!(placements(&t).len(), 3, "p=0 adds placements");

    // Numbers: a fresh id each time; puts use the newest.
    let r = send_rgba(&mut t, "I=13", 1, 1);
    assert_eq!(r, "\x1b_Gi=5,I=13;OK\x1b\\");
    let r = send_rgba(&mut t, "I=13", 1, 1);
    assert_eq!(r, "\x1b_Gi=6,I=13;OK\x1b\\");
    assert_eq!(
        feed(&mut t, &cmd("a=p,I=13,C=1", "")),
        "\x1b_Gi=6,I=13;OK\x1b\\"
    );
    assert_eq!(
        feed(&mut t, &cmd("a=p,I=14", "")),
        "\x1b_GI=14;ENOENT:image not found\x1b\\"
    );
    // Retransmitting an id deletes the old image and its placements.
    send_rgba(&mut t, "i=4", 2, 2);
    assert!(placements(&t).iter().all(|p| p.image_id != 4));
}

#[test]
fn anonymous_images_go_with_their_last_placement() {
    let mut t = term(80, 24);
    send_rgba(&mut t, "a=T", 2, 2);
    assert_eq!(t.images().count(), 1);
    feed(&mut t, &cmd("a=d,d=a", ""));
    assert_eq!(t.images().count(), 0);
    // Transmitted without a placement: nothing can show it.
    send_rgba(&mut t, "", 2, 2);
    assert_eq!(t.images().count(), 0);
}

#[test]
fn chunked_transmission() {
    let mut t = term(80, 24);
    let data = b64(&rgba(4, 4, [5, 6, 7, 255]));
    let (a, rest) = data.split_at(20);
    let (b, c) = rest.split_at(13); // not a multiple of 4: tolerated
    feed(&mut t, &cmd("a=T,i=3,f=32,s=4,v=4,m=1", a));
    assert!(t.image_upload_in_progress());
    assert!(placements(&t).is_empty(), "nothing shown before the end");
    feed(&mut t, &cmd("m=1", b));
    feed(&mut t, "\x1b[2;3H");
    assert_eq!(feed(&mut t, &cmd("m=0", c)), "\x1b_Gi=3;OK\x1b\\");
    assert!(!t.image_upload_in_progress());
    let p = placements(&t);
    assert_eq!((p[0].row, p[0].col), (1, 2), "cursor at the last chunk");
    let jobs = decode_all(&mut t);
    assert_eq!(&jobs[0].data[..4], &[5, 6, 7, 255]);

    // q on a later chunk applies.
    feed(&mut t, &cmd("i=4,f=32,s=1,v=1,m=1", "AAAA"));
    assert_eq!(feed(&mut t, &cmd("m=0,q=1", "AA")), "");

    // A delete aborts the transmission; so does any other command.
    feed(&mut t, &cmd("i=5,f=32,s=1,v=1,m=1", "AA"));
    feed(&mut t, &cmd("a=d,d=z,z=99", ""));
    assert!(!t.image_upload_in_progress());
    assert!(t.images().all(|i| i.id != 5));
    feed(&mut t, &cmd("i=6,f=32,s=1,v=1,m=1", "AA"));
    feed(&mut t, &cmd("a=p,i=3,C=1,q=1", ""));
    assert!(!t.image_upload_in_progress());
    // A continuation without a transmission is a new (anonymous) one.
    assert_eq!(feed(&mut t, &cmd("m=0", "AAAA")), "");
    // Out-of-band abort.
    feed(&mut t, &cmd("i=7,f=32,s=1,v=1,m=1", "AA"));
    assert!(t.abort_image_upload());
    assert!(!t.abort_image_upload());
}

#[test]
fn payload_limit_skips_the_rest() {
    let mut t = term_with(80, 24, |c| c.limits.images.max_payload_bytes = 1024);
    let data = b64(&vec![0u8; 900]);
    feed(&mut t, &cmd("i=1,f=24,s=600,v=1,m=1", &data));
    feed(&mut t, &cmd("m=1", &data));
    assert!(t.image_upload_bytes() <= 1024);
    assert_eq!(
        feed(&mut t, &cmd("m=0", &data)),
        "\x1b_Gi=1;EFBIG:image data too large\x1b\\"
    );
    assert_eq!(t.images().count(), 0);
}

#[test]
fn mirror_engines_never_answer() {
    let mut t = term_with(80, 24, |c| c.role = EngineRole::Mirror);
    assert_eq!(send_rgba(&mut t, "a=T,i=1", 2, 2), "");
    assert_eq!(placements(&t).len(), 1, "but the state is the same");
    assert_eq!(feed(&mut t, &cmd("a=q,i=31,e=T", "")), "");
}

#[test]
fn unknown_cell_size_falls_back() {
    let mut t = term_with(80, 24, |c| c.cell_pixels = (0, 0));
    send_rgba(&mut t, "a=T,i=1,C=1", 17, 17);
    let p = placements(&t);
    assert_eq!(p[0].cell, (8, 16));
    assert_eq!((p[0].cols, p[0].rows), (3, 2));
}
