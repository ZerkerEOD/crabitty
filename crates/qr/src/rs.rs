//! Reed-Solomon codewords over GF(2^8) with the QR field polynomial
//! x^8 + x^4 + x^3 + x^2 + 1 (0x11D) and the generator polynomial
//! ∏ (x − α^i) for i in 0..n, α = 2 (ISO/IEC 18004, error correction
//! coding). Polynomials are coefficient slices, highest degree first.

/// α^i for i in 0..255, and the logarithm table (log[0] unused).
struct Field {
    exp: [u8; 256],
    log: [u8; 256],
}

const fn field() -> Field {
    let mut exp = [0u8; 256];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    exp[255] = exp[0];
    Field { exp, log }
}

static FIELD: Field = field();

/// The product of `a` and `b` in GF(2^8).
pub(crate) fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let s = (usize::from(FIELD.log[usize::from(a)]) + usize::from(FIELD.log[usize::from(b)])) % 255;
    FIELD.exp[s]
}

/// α^i.
pub(crate) fn alpha_pow(i: usize) -> u8 {
    FIELD.exp[i % 255]
}

/// The generator polynomial of degree `n` (n + 1 coefficients, the first 1).
pub(crate) fn generator(n: usize) -> Vec<u8> {
    let mut g = vec![1u8];
    for i in 0..n {
        let a = alpha_pow(i);
        let mut next = vec![0u8; g.len() + 1];
        next[0] = g[0];
        for j in 1..g.len() {
            next[j] = g[j] ^ mul(g[j - 1], a);
        }
        next[g.len()] = mul(g[g.len() - 1], a);
        g = next;
    }
    g
}

/// The `n` error-correction codewords of `data`: the remainder of
/// data(x) · x^n divided by the generator of degree `n`.
pub(crate) fn ec_codewords(data: &[u8], n: usize) -> Vec<u8> {
    let g = generator(n);
    let mut rem = vec![0u8; n];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        rem[n - 1] = 0;
        for (r, &c) in rem.iter_mut().zip(&g[1..]) {
            *r ^= mul(c, factor);
        }
    }
    rem
}

/// Whether the block `codeword` (data then `n` error-correction codewords)
/// has all `n` syndromes zero, i.e. is a codeword of the code.
pub(crate) fn syndromes_zero(codeword: &[u8], n: usize) -> bool {
    (0..n).all(|i| {
        let a = alpha_pow(i);
        codeword.iter().fold(0u8, |s, &c| mul(s, a) ^ c) == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_is_a_cycle_of_255() {
        let mut seen = [false; 256];
        for i in 0..255 {
            let v = alpha_pow(i);
            assert!(v != 0 && !seen[usize::from(v)]);
            seen[usize::from(v)] = true;
        }
        assert_eq!(mul(0x80, 2), 0x1D);
    }

    #[test]
    fn generator_of_degree_7_matches_the_standard() {
        // Annex A of the standard lists the generator polynomials as the
        // exponents of α: degree 7 is
        // x^7 + α^87 x^6 + α^229 x^5 + α^146 x^4 + α^149 x^3 + α^238 x^2 + α^102 x + α^21.
        let g = generator(7);
        let exps = [0, 87, 229, 146, 149, 238, 102, 21];
        let want: Vec<u8> = exps.iter().map(|&e| alpha_pow(e)).collect();
        assert_eq!(g, want);
    }

    #[test]
    fn the_standards_worked_example() {
        // The standard's encoding example (Annex I): "01234567" in
        // numeric mode as a 1-M symbol, its 16 data codewords and the 10
        // error-correction codewords it lists.
        let data = [
            0x10, 0x20, 0x0C, 0x56, 0x61, 0x80, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11,
            0xEC, 0x11,
        ];
        let ec = [0xA5, 0x24, 0xD4, 0xC1, 0xED, 0x36, 0xC7, 0x87, 0x2C, 0x55];
        assert_eq!(ec_codewords(&data, 10), ec);
    }

    #[test]
    fn remainders_are_codewords() {
        let data: Vec<u8> = (0u8..40).map(|i| i.wrapping_mul(37) ^ 0x5A).collect();
        for n in [7, 10, 16, 18, 22, 24, 26, 28, 30] {
            let mut cw = data.clone();
            cw.extend(ec_codewords(&data, n));
            assert!(syndromes_zero(&cw, n), "n = {n}");
            cw[3] ^= 1;
            assert!(!syndromes_zero(&cw, n), "n = {n}");
        }
    }
}
