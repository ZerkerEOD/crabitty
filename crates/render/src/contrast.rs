//! Minimum contrast for terminal text.
//!
//! A program may ask for text in a colour that cannot be read on the
//! cell's background (dark blue on black is the usual case).
//! [`ensure_contrast`] moves such a text colour towards white or black
//! until the pair reaches a contrast ratio the user chose
//! (`colors.minimum_contrast`), and leaves every pair that already
//! reaches it untouched.
//!
//! The ratio is the WCAG 2.2 contrast ratio
//! (<https://www.w3.org/TR/WCAG22/#dfn-contrast-ratio>): relative
//! luminance from sRGB channels linearised with the 0.04045 threshold,
//! weights 0.2126, 0.7152 and 0.0722, ratio `(L1 + 0.05) / (L2 + 0.05)`.
//! The linear value of each of the 256 channel levels is a constant
//! table, so nothing here calls `powf`, allocates or locks.

use crabitty_vt_core::grid::Rgb;

/// The linear-light value of each sRGB channel level: `c / 255 / 12.92`
/// up to 0.04045 and `((c / 255 + 0.055) / 1.055) ^ 2.4` above it. A
/// test compares every entry with the formula.
#[rustfmt::skip]
const LINEAR: [f64; 256] = [
    0.0, 0.0003035269835488375, 0.000607053967097675, 0.0009105809506465125,
    0.00121410793419535, 0.0015176349177441874, 0.001821161901293025, 0.0021246888848418626,
    0.0024282158683907, 0.0027317428519395373, 0.003035269835488375, 0.003346535763899161,
    0.003676507324047436, 0.004024717018496307, 0.004391442037410293, 0.004776953480693729,
    0.005181516702338386, 0.005605391624202723, 0.006048833022857054, 0.006512090792594475,
    0.006995410187265387, 0.007499032043226175, 0.008023192985384994, 0.008568125618069307,
    0.009134058702220787, 0.00972121732023785, 0.010329823029626936, 0.010960094006488246,
    0.011612245179743885, 0.012286488356915872, 0.012983032342173012, 0.013702083047289686,
    0.014443843596092545, 0.01520851442291271, 0.01599629336550963, 0.016807375752887384,
    0.017641954488384078, 0.018500220128379697, 0.019382360956935723, 0.0202885630566524,
    0.021219010376003555, 0.02217388479338738, 0.02315336617811041, 0.024157632448504756,
    0.02518685962736163, 0.026241221894849898, 0.027320891639074894, 0.028426039504420793,
    0.0295568344378088, 0.030713443732993635, 0.03189603307301153, 0.033104766570885055,
    0.03433980680868217, 0.03560131487502034, 0.03688945040110004, 0.0382043715953465,
    0.03954623527673284, 0.04091519690685319, 0.042311410620809675, 0.043735029256973465,
    0.04518620438567554, 0.046665086336880095, 0.04817182422688942, 0.04970656598412723,
    0.05126945837404324, 0.052860647023180246, 0.05448027644244237, 0.05612849004960009,
    0.05780543019106723, 0.0595112381629812, 0.06124605423161761, 0.06301001765316767,
    0.06480326669290577, 0.06662593864377289, 0.06847816984440017, 0.07036009569659588,
    0.07227185068231748, 0.07421356838014963, 0.07618538148130785, 0.07818742180518633,
    0.08021982031446832, 0.0822827071298148, 0.08437621154414882, 0.08650046203654976,
    0.08865558628577294, 0.09084171118340768, 0.09305896284668745, 0.0953074666309647,
    0.09758734714186246, 0.09989872824711389, 0.10224173308810132, 0.10461648409110419,
    0.10702310297826761, 0.10946171077829933, 0.1119324278369056, 0.11443537382697373,
    0.11697066775851084, 0.11953842798834562, 0.12213877222960187, 0.12477181756095049,
    0.12743768043564743, 0.1301364766903643, 0.13286832155381798, 0.13563332965520566,
    0.13843161503245183, 0.14126329114027164, 0.14412847085805777, 0.14702726649759498,
    0.14995978981060856, 0.15292615199615017, 0.1559264637078274, 0.1589608350608804,
    0.162029375639111, 0.1651321945016676, 0.16826940018969075, 0.1714411007328226,
    0.17464740365558504, 0.17788841598362912, 0.18116424424986022, 0.184474994500441,
    0.18782077230067787, 0.19120168274079138, 0.1946178304415758, 0.19806931955994886,
    0.20155625379439707, 0.20507873639031693, 0.20863687014525575, 0.21223075741405523,
    0.21586050011389926, 0.2195261997292692, 0.2232279573168085, 0.22696587351009836,
    0.23074004852434915, 0.23455058216100522, 0.238397573812271, 0.24228112246555486,
    0.24620132670783548, 0.25015828472995344, 0.25415209433082675, 0.2581828529215958,
    0.26225065752969623, 0.26635560480286247, 0.2704977910130658, 0.27467731206038465,
    0.2788942634768104, 0.2831487404299921, 0.2874408377269175, 0.29177064981753587,
    0.2961382707983211, 0.3005437944157765, 0.3049873140698863, 0.30946892281750854,
    0.31398871337571754, 0.31854677812509186, 0.32314320911295075, 0.3277780980565422,
    0.33245153634617935, 0.33716361504833037, 0.3419144249086609, 0.3467040563550296,
    0.35153259950043936, 0.3564001441459435, 0.3613067797835095, 0.3662525955988395,
    0.3712376804741491, 0.3762621229909065, 0.38132601143253014, 0.386429433787049,
    0.39157247774972326, 0.39675523072562685, 0.4019777798321958, 0.4072402119017367,
    0.41254261348390375, 0.4178850708481375, 0.4232676699860717, 0.4286904966139066,
    0.43415363617474895, 0.4396571738409188, 0.44520119451622786, 0.45078578283822346,
    0.45641102318040466, 0.4620769996544071, 0.467783796112159, 0.47353149614800955,
    0.4793201831008268, 0.4851499400560704, 0.4910208498478356, 0.4969329950608704,
    0.5028864580325687, 0.5088813208549338, 0.5149176653765214, 0.5209955732043543,
    0.5271151257058131, 0.5332764040105052, 0.5394794890121072, 0.5457244613701866,
    0.5520114015120001, 0.5583403896342679, 0.5647115057049292, 0.5711248294648731,
    0.5775804404296506, 0.5840784178911641, 0.5906188409193369, 0.5972017883637634,
    0.6038273388553378, 0.6104955708078648, 0.6172065624196511, 0.6239603916750761,
    0.6307571363461468, 0.6375968739940326, 0.6444796819705821, 0.6514056374198242,
    0.6583748172794485, 0.665387298282272, 0.6724431569576875, 0.6795424696330938,
    0.6866853124353135, 0.6938717612919899, 0.7011018919329731, 0.7083757798916868,
    0.7156935005064807, 0.7230551289219693, 0.7304607400903537, 0.7379104087727308,
    0.7454042095403874, 0.7529422167760779, 0.7605245046752924, 0.768151147247507,
    0.7758222183174236, 0.7835377915261935, 0.7912979403326302, 0.799102738014409,
    0.8069522576692516, 0.8148465722161012, 0.8227857543962835, 0.8307698767746546,
    0.83879901174074, 0.846873231509858, 0.8549926081242338, 0.8631572134541023,
    0.8713671191987972, 0.8796223968878317, 0.8879231178819663, 0.8962693533742664,
    0.9046611743911496, 0.9130986517934192, 0.9215818562772946, 0.9301108583754237,
    0.938685728457888, 0.9473065367331999, 0.9559733532492861, 0.9646862478944651,
    0.9734452903984125, 0.9822505503331171, 0.9911020971138298, 1.0,
];

const WHITE: Rgb = Rgb::new(255, 255, 255);
const BLACK: Rgb = Rgb::new(0, 0, 0);

/// The largest ratio two colours can have (black and white).
pub const MAX_CONTRAST: f32 = 21.0;

/// Text alpha of faint (SGR 2) text: it is drawn at half strength over
/// its background.
pub(crate) const FAINT_ALPHA: u8 = 128;

/// WCAG relative luminance, 0 (black) to 1 (white).
fn luminance(c: Rgb) -> f64 {
    0.2126 * LINEAR[usize::from(c.r)]
        + 0.7152 * LINEAR[usize::from(c.g)]
        + 0.0722 * LINEAR[usize::from(c.b)]
}

fn ratio_of(a: f64, b: f64) -> f64 {
    let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

/// The WCAG contrast ratio of two colours, from 1 (the same luminance) to
/// 21 (black and white).
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    ratio_of(luminance(a), luminance(b))
}

/// `text` as faint text shows it on `bg`: blended at [`FAINT_ALPHA`] in
/// sRGB, the way the frame is drawn.
pub(crate) fn faded(text: Rgb, bg: Rgb) -> Rgb {
    let a = u32::from(FAINT_ALPHA);
    let ch = |t: u8, b: u8| {
        // The premultiplied text channel, then `ONE, ONE_MINUS_SRC_ALPHA`.
        let t = (u32::from(t) * a + 127) / 255;
        // At most 255 by construction.
        ((t * 255 + u32::from(b) * (255 - a) + 127) / 255).min(255) as u8
    };
    Rgb::new(ch(text.r, bg.r), ch(text.g, bg.g), ch(text.b, bg.b))
}

/// `c` moved towards `end` by `k / 255`, per channel in sRGB. Every
/// channel moves by at most one level per step of `k`, so stepping `k`
/// visits every colour on the way.
fn mix(c: Rgb, end: Rgb, k: u32) -> Rgb {
    let ch = |a: u8, b: u8| {
        let (a, b) = (i32::from(a), i32::from(b));
        // Between `a` and `b`, so in 0..=255.
        (a + ((b - a) * k as i32 + if b >= a { 127 } else { -127 }) / 255) as u8
    };
    Rgb::new(ch(c.r, end.r), ch(c.g, end.g), ch(c.b, end.b))
}

/// The text colour to draw for `fg` on `bg` so that the two have a
/// contrast ratio of at least `minimum`.
///
/// A pair that already reaches `minimum` is returned unchanged. Otherwise
/// `fg` is mixed towards white or towards black by the smallest amount
/// that reaches it: towards the end that can reach it, the nearer one
/// when both can, and all the way to the end with the higher contrast
/// when neither can.
///
/// `faint` judges the colour as faint text shows it, at half strength
/// over `bg`: the returned colour is the one whose faded form reaches
/// `minimum`, or pure white or black when no colour does.
///
/// A `minimum` of 1 or less, or one that is not a finite number, switches
/// this off: `fg` is returned at once. Values above 21 count as 21.
pub fn ensure_contrast(fg: Rgb, bg: Rgb, minimum: f32, faint: bool) -> Rgb {
    if minimum.is_nan() || minimum <= 1.0 || minimum.is_infinite() {
        return fg;
    }
    let want = f64::from(minimum.min(MAX_CONTRAST));
    let against = luminance(bg);
    let shown = luminance(if faint { faded(fg, bg) } else { fg });
    // Nearly every pair leaves here, without a division. The margin is
    // far wider than a rounding error, so a pair that passes this test
    // has a ratio of at least `want`; the few it holds back are judged
    // exactly below.
    let (hi, lo) = if shown >= against {
        (shown, against)
    } else {
        (against, shown)
    };
    if hi + 0.05 >= want * (lo + 0.05) * (1.0 + 1e-9) {
        return fg;
    }
    let ratio = |text: Rgb| {
        let shown = if faint { faded(text, bg) } else { text };
        ratio_of(luminance(shown), against)
    };
    if ratio(fg) >= want {
        return fg;
    }
    let (white, black) = (ratio(WHITE), ratio(BLACK));
    // The fewest steps towards `end` that reach the minimum. On the way
    // to an end that reaches it, every step after the first one that does
    // reaches it too, so a bisection finds that first step.
    let steps = |end: Rgb| {
        let (mut lo, mut hi) = (0, 255);
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if ratio(mix(fg, end, mid)) >= want {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    };
    match (white >= want, black >= want) {
        (true, false) => mix(fg, WHITE, steps(WHITE)),
        (false, true) => mix(fg, BLACK, steps(BLACK)),
        (true, true) => {
            let (w, b) = (steps(WHITE), steps(BLACK));
            if w < b || (w == b && white >= black) {
                mix(fg, WHITE, w)
            } else {
                mix(fg, BLACK, b)
            }
        }
        (false, false) => {
            if white >= black {
                WHITE
            } else {
                BLACK
            }
        }
    }
}

/// The grey level a see-through background is taken to have behind it.
/// What is really there (a wallpaper, another window) is not known to the
/// terminal, so the middle is assumed: a dark background is judged a little
/// lighter than it is, a light one a little darker.
const BACKDROP: f32 = 128.0;

/// The colour text on a see-through background is judged against: `bg`
/// drawn at `opacity` (0 to 1) over a mid-grey backdrop, per channel in
/// sRGB. An opaque background, or an `opacity` that is not a number, is
/// `bg` itself.
///
/// A background drawn at 72 % lets 28 % of what is behind the window
/// through. Text that just reaches the minimum against the background
/// colour alone would fall short of it there, so the cells that show the
/// see-through background are judged against this colour instead.
pub fn seen_through(bg: Rgb, opacity: f32) -> Rgb {
    if opacity.is_nan() || opacity >= 1.0 {
        return bg;
    }
    let o = opacity.max(0.0);
    // Between the channel and the backdrop, so in 0..=255.
    let ch = |c: u8| (f32::from(c) * o + BACKDROP * (1.0 - o)).round() as u8;
    Rgb::new(ch(bg.r), ch(bg.g), ch(bg.b))
}

/// The pairs one capture has judged already. A screen uses few colour
/// pairs and uses them again and again, so nearly every run of cells
/// finds its answer here instead of working it out.
///
/// One memo serves one minimum: a capture makes its own, and the options
/// do not change during a capture.
pub(crate) struct ContrastMemo {
    /// The pair, faint, and a bit that marks the slot as used; 0 is an
    /// empty slot.
    keys: [u64; Self::SLOTS],
    /// The text colour to draw for the key in the same slot.
    text: [Rgb; Self::SLOTS],
}

impl Default for ContrastMemo {
    fn default() -> Self {
        Self {
            keys: [0; Self::SLOTS],
            text: [BLACK; Self::SLOTS],
        }
    }
}

impl ContrastMemo {
    const SLOTS: usize = 64;
    /// A pair lives in its home slot or in one of the next three, so a
    /// few pairs with the same home do not push each other out.
    const REACH: usize = 4;

    /// [`ensure_contrast`], remembered.
    #[inline(always)]
    pub(crate) fn text(&mut self, fg: Rgb, bg: Rgb, minimum: f32, faint: bool) -> Rgb {
        let rgb = |c: Rgb| u64::from(c.r) | u64::from(c.g) << 8 | u64::from(c.b) << 16;
        let key = 1 << 49 | u64::from(faint) << 48 | rgb(fg) << 24 | rgb(bg);
        // The top six bits of a multiplicative hash pick the home slot.
        let home = (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize;
        if self.keys[home] == key {
            return self.text[home];
        }
        self.find(home, key, fg, bg, minimum, faint)
    }

    /// A pair that is not in its home slot: in a slot after it, or new.
    #[inline(never)]
    fn find(&mut self, home: usize, key: u64, fg: Rgb, bg: Rgb, minimum: f32, faint: bool) -> Rgb {
        let mut free = (self.keys[home] == 0).then_some(home);
        for step in 1..Self::REACH {
            let at = (home + step) % Self::SLOTS;
            if self.keys[at] == key {
                return self.text[at];
            }
            if free.is_none() && self.keys[at] == 0 {
                free = Some(at);
            }
        }
        // New: into a free slot within reach, else in place of the pair
        // in the home slot.
        let text = ensure_contrast(fg, bg, minimum, faint);
        let at = free.unwrap_or(home);
        self.keys[at] = key;
        self.text[at] = text;
        text
    }
}

/// Whether `ch` keeps the colour a program asked for whatever the minimum
/// contrast is: box drawing and block elements (U+2500 to U+259F), the
/// legacy computing symbols (U+1FB00 to U+1FBFF) and the powerline shapes
/// (U+E0B0 to U+E0D7). Programs build pictures, frames and prompt
/// segments from these, where a shape has to match the colour beside it.
pub fn keeps_its_colour(ch: char) -> bool {
    matches!(
        ch,
        '\u{2500}'..='\u{259F}' | '\u{1FB00}'..='\u{1FBFF}' | '\u{E0B0}'..='\u{E0D7}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rgb(v: u32) -> Rgb {
        Rgb::new((v >> 16) as u8, (v >> 8) as u8, v as u8)
    }

    /// The ratio of `text` on `bg` as it is shown.
    fn shown_ratio(text: Rgb, bg: Rgb, faint: bool) -> f64 {
        contrast_ratio(if faint { faded(text, bg) } else { text }, bg)
    }

    /// The rule, step by step and without a bisection: the first step
    /// towards each end that reaches `minimum`, if that end reaches it.
    fn reference(fg: Rgb, bg: Rgb, minimum: f64, faint: bool) -> Rgb {
        if shown_ratio(fg, bg, faint) >= minimum {
            return fg;
        }
        let first =
            |end: Rgb| (0..=255u32).find(|&k| shown_ratio(mix(fg, end, k), bg, faint) >= minimum);
        let (w, b) = (shown_ratio(WHITE, bg, faint), shown_ratio(BLACK, bg, faint));
        let lighter = match (first(WHITE), first(BLACK)) {
            (Some(kw), Some(kb)) if kw != kb => {
                return if kw < kb {
                    mix(fg, WHITE, kw)
                } else {
                    mix(fg, BLACK, kb)
                };
            }
            (Some(kw), Some(_)) if w >= b => return mix(fg, WHITE, kw),
            (Some(_), Some(kb)) => return mix(fg, BLACK, kb),
            (Some(kw), None) => return mix(fg, WHITE, kw),
            (None, Some(kb)) => return mix(fg, BLACK, kb),
            (None, None) => w >= b,
        };
        if lighter { WHITE } else { BLACK }
    }

    #[test]
    fn the_table_is_the_srgb_transfer_function() {
        for (c, &have) in LINEAR.iter().enumerate() {
            let s = c as f64 / 255.0;
            let want = if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            };
            assert!((have - want).abs() < 1e-15, "{c}: {have} {want}");
        }
        assert_eq!((LINEAR[0], LINEAR[255]), (0.0, 1.0));
    }

    #[test]
    fn wcag_reference_ratios() {
        assert_eq!(contrast_ratio(BLACK, WHITE), 21.0);
        assert_eq!(contrast_ratio(WHITE, BLACK), 21.0);
        assert_eq!(contrast_ratio(rgb(0x090909), rgb(0x090909)), 1.0);
        // #767676 on white is the well-known 4.54:1 grey.
        let r = contrast_ratio(rgb(0x767676), WHITE);
        assert!((r - 4.54).abs() < 0.01, "{r}");
    }

    #[test]
    fn faint_text_is_judged_as_the_frame_blends_it() {
        // The CPU backend's blend of a premultiplied colour at the faint
        // alpha over an opaque background, for every channel pair.
        let a = f32::from(FAINT_ALPHA) / 255.0;
        for t in 0..=255u8 {
            for b in 0..=255u8 {
                let src = f32::from(crate::color::premul(Rgb::new(t, t, t), FAINT_ALPHA)[0]);
                let out = src / 255.0 + (f32::from(b) / 255.0) * (1.0 - a);
                let want = (out * 255.0 + 0.5).floor().clamp(0.0, 255.0) as u8;
                assert_eq!(
                    faded(Rgb::new(t, t, t), Rgb::new(b, b, b)).r,
                    want,
                    "{t} {b}"
                );
            }
        }
    }

    #[test]
    fn mixing_reaches_both_ends_one_level_at_a_time() {
        let c = rgb(0x10c0ff);
        for end in [WHITE, BLACK, rgb(0x7f7f7f)] {
            assert_eq!(mix(c, end, 0), c);
            assert_eq!(mix(c, end, 255), end);
            for k in 0..255 {
                let (p, q) = (mix(c, end, k), mix(c, end, k + 1));
                for (x, y, e) in [(p.r, q.r, end.r), (p.g, q.g, end.g), (p.b, q.b, end.b)] {
                    assert!(x.abs_diff(y) <= 1, "{k}");
                    assert!(y.abs_diff(e) <= x.abs_diff(e), "{k}");
                }
            }
        }
    }

    /// (text, background, minimum, faint, what is drawn).
    const PAIRS: &[(u32, u32, f32, bool, u32)] = &[
        // Black on black: the darkest grey that reaches 3 on black.
        (0x000000, 0x000000, 3.0, false, 0x5a5a5a),
        // Colours 17 and 18 of the 256-colour table on black.
        (0x00005f, 0x000000, 3.0, false, 0x535393),
        (0x000087, 0x000000, 3.0, false, 0x4e4eac),
        // A light grey on white goes darker: lighter cannot reach 3.
        (0xeeeeee, 0xffffff, 3.0, false, 0x949494),
        // Mid grey on mid grey: both ends reach 3, black sooner.
        (0x808080, 0x808080, 3.0, false, 0x373737),
        // And neither reaches 7: all the way to the stronger end.
        (0x808080, 0x808080, 7.0, false, 0x000000),
        // Pairs that already reach the minimum, bit for bit.
        (0xededed, 0x000000, 3.0, false, 0xededed),
        (0x5a5a5a, 0x000000, 3.0, false, 0x5a5a5a),
        (0xd7263d, 0x000000, 3.0, false, 0xd7263d),
        (0x000000, 0xffffff, 21.0, false, 0x000000),
        (0xffffff, 0x000000, 21.0, false, 0xffffff),
        // One level under the minimum is corrected by that one level.
        (0x595959, 0x000000, 3.0, false, 0x5a5a5a),
        // Faint text shows at half strength: white still reads on black,
        // a mid grey does not and is raised until its faded form does.
        (0xffffff, 0x000000, 3.0, true, 0xffffff),
        (0x808080, 0x000000, 3.0, true, 0xb3b3b3),
        (0x00005f, 0x000000, 3.0, true, 0xafafcd),
        // Faint text cannot reach 7 on black: pure white is the best.
        (0x808080, 0x000000, 7.0, true, 0xffffff),
        (0x808080, 0xffffff, 7.0, true, 0x000000),
        // 21 is black on white only: everything else goes to the stronger end.
        (0x000000, 0x000000, 21.0, false, 0xffffff),
        (0x808080, 0xc0c0c0, 21.0, false, 0x000000),
        (0x123456, 0x000000, 50.0, false, 0xffffff),
        // 1 and everything that is not a ratio: off.
        (0x000000, 0x000000, 1.0, false, 0x000000),
        (0x00005f, 0x000000, 1.0, true, 0x00005f),
        (0x00005f, 0x000000, 0.0, false, 0x00005f),
        (0x00005f, 0x000000, -4.0, false, 0x00005f),
        (0x00005f, 0x000000, f32::NAN, false, 0x00005f),
        (0x00005f, 0x000000, f32::INFINITY, false, 0x00005f),
        (0x00005f, 0x000000, f32::NEG_INFINITY, false, 0x00005f),
    ];

    #[test]
    fn the_table_of_pairs() {
        for &(fg, bg, minimum, faint, want) in PAIRS {
            let (fg, bg) = (rgb(fg), rgb(bg));
            let got = ensure_contrast(fg, bg, minimum, faint);
            assert_eq!(
                got,
                rgb(want),
                "{fg:?} on {bg:?} at {minimum} faint {faint}"
            );
            if !(minimum.is_finite() && minimum > 1.0) {
                continue;
            }
            // Reached whenever an end can reach it.
            let want = f64::from(minimum.min(MAX_CONTRAST));
            let best = shown_ratio(WHITE, bg, faint).max(shown_ratio(BLACK, bg, faint));
            if best >= want {
                assert!(
                    shown_ratio(got, bg, faint) >= want,
                    "{fg:?} on {bg:?} at {minimum} faint {faint}: {got:?}"
                );
            } else {
                assert!(got == WHITE || got == BLACK);
                assert_eq!(shown_ratio(got, bg, faint), best);
            }
        }
    }

    #[test]
    fn every_result_follows_the_rule_step_by_step() {
        // A spread of colours: greys, primaries, the dark blues, pastels.
        let mut colours = vec![];
        for v in [0x00, 0x1c, 0x5f, 0x80, 0x87, 0xc0, 0xed, 0xff] {
            colours.push(Rgb::new(v, v, v));
            colours.push(Rgb::new(v, 0, 0));
            colours.push(Rgb::new(0, v, 0));
            colours.push(Rgb::new(0, 0, v));
            colours.push(Rgb::new(v, 0xff - v, 0x40));
        }
        let mut corrected = 0;
        for &fg in &colours {
            for &bg in &colours {
                for minimum in [1.5f32, 3.0, 4.5, 7.0, 12.0, 21.0] {
                    for faint in [false, true] {
                        let got = ensure_contrast(fg, bg, minimum, faint);
                        let want = reference(fg, bg, f64::from(minimum), faint);
                        assert_eq!(got, want, "{fg:?} on {bg:?} at {minimum} faint {faint}");
                        let had = shown_ratio(fg, bg, faint);
                        if had >= f64::from(minimum) {
                            assert_eq!(got, fg);
                        } else {
                            corrected += 1;
                            // Never worse than what the program asked for.
                            assert!(shown_ratio(got, bg, faint) >= had);
                        }
                    }
                }
            }
        }
        assert!(corrected > 1000, "{corrected}");
    }

    #[test]
    fn a_pair_at_the_minimum_itself_is_left_alone() {
        // The ratio of each of these pairs, taken as the minimum: the
        // pair reaches it exactly and must come back unchanged.
        for (fg, bg) in [
            (0x5a5a5a, 0x000000),
            (0x767676, 0xffffff),
            (0x00005f, 0x000000),
            (0xd7263d, 0x101010),
            (0xffffff, 0x000000),
        ] {
            let (fg, bg) = (rgb(fg), rgb(bg));
            let exact = contrast_ratio(fg, bg) as f32;
            // The nearest `f32` at or below the ratio.
            let minimum = if f64::from(exact) > contrast_ratio(fg, bg) {
                f32::from_bits(exact.to_bits() - 1)
            } else {
                exact
            };
            assert_eq!(ensure_contrast(fg, bg, minimum, false), fg, "{fg:?} {bg:?}");
        }
    }

    #[test]
    fn a_see_through_background_is_judged_over_mid_grey() {
        // Opaque, and anything that is not an opacity: the colour itself.
        for o in [1.0, 1.5, f32::NAN, f32::INFINITY] {
            assert_eq!(seen_through(rgb(0x102030), o), rgb(0x102030), "{o}");
        }
        // Black at 72 %: 28 % of the backdrop shows.
        assert_eq!(seen_through(BLACK, 0.72), rgb(0x242424));
        assert_eq!(seen_through(WHITE, 0.72), rgb(0xdbdbdb));
        // Nothing of the background left: the backdrop.
        assert_eq!(seen_through(BLACK, 0.0), rgb(0x808080));
        assert_eq!(seen_through(WHITE, -1.0), rgb(0x808080));
        // Mid grey stays what it is at every opacity.
        assert_eq!(seen_through(rgb(0x808080), 0.3), rgb(0x808080));
        // Text that just reaches 3 on black falls short of it on black
        // seen through, and is raised further there.
        let glass = seen_through(BLACK, 0.72);
        assert!(contrast_ratio(rgb(0x5a5a5a), BLACK) >= 3.0);
        assert!(contrast_ratio(rgb(0x5a5a5a), glass) < 3.0);
        let raised = ensure_contrast(BLACK, glass, 3.0, false);
        assert!(contrast_ratio(raised, glass) >= 3.0);
        assert!(contrast_ratio(raised, BLACK) > contrast_ratio(rgb(0x5a5a5a), BLACK));
    }

    #[test]
    fn the_memo_answers_as_the_function_does() {
        let mut memo = ContrastMemo::default();
        // More pairs than slots, each asked twice in two orders, so that
        // slots are filled, hit and taken over.
        let mut pairs = vec![];
        for i in 0..200u32 {
            let fg = rgb((i * 0x030507) & 0xffffff);
            let bg = rgb(if i % 3 == 0 {
                0
            } else {
                (i * 0x110b05) & 0xffffff
            });
            pairs.push((fg, bg, i % 5 == 0));
        }
        for round in 0..4 {
            let order: Vec<_> = if round % 2 == 0 {
                pairs.iter().collect()
            } else {
                pairs.iter().rev().collect()
            };
            for &&(fg, bg, faint) in &order {
                let want = ensure_contrast(fg, bg, 4.5, faint);
                assert_eq!(memo.text(fg, bg, 4.5, faint), want, "{fg:?} {bg:?} {faint}");
                assert_eq!(memo.text(fg, bg, 4.5, faint), want, "{fg:?} {bg:?} {faint}");
            }
        }
        // Black on black, faint or not, is not the empty slot.
        let mut memo = ContrastMemo::default();
        assert_eq!(memo.text(BLACK, BLACK, 3.0, false), rgb(0x5a5a5a));
        assert_eq!(
            memo.text(BLACK, BLACK, 3.0, true),
            ensure_contrast(BLACK, BLACK, 3.0, true)
        );
    }

    #[test]
    fn characters_that_keep_their_colour() {
        for ch in [
            '\u{2500}',
            '\u{2502}',
            '\u{256C}',
            '\u{2580}',
            '\u{2588}',
            '\u{2591}',
            '\u{259F}',
            '\u{1FB00}',
            '\u{1FB3B}',
            '\u{1FBFF}',
            '\u{E0B0}',
            '\u{E0B2}',
            '\u{E0D7}',
        ] {
            assert!(keeps_its_colour(ch), "{ch:?}");
        }
        for ch in [
            'a',
            ' ',
            '#',
            '\u{24FF}',
            '\u{25A0}',
            '\u{2800}',
            '\u{28FF}',
            '\u{E0A0}',
            '\u{E0AF}',
            '\u{E0D8}',
            '\u{1FAFF}',
            '\u{1FC00}',
            '中',
        ] {
            assert!(!keeps_its_colour(ch), "{ch:?}");
        }
    }
}
