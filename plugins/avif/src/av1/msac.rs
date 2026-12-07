//! Module: mirante_format_avif::av1::msac
//! Purpose: AV1's multi-symbol arithmetic decoder with adaptive CDFs.
//! Created: 2026-12-06
//! Architecture: A port of dav1d's msac.c (BSD-2-Clause). CDFs are stored
//! inverted (32768 - CDF) with an adaptation counter after the last symbol;
//! `n` arguments count the symbols minus one, as in dav1d.

const PROB_SHIFT: u32 = 6;
const MIN_PROB: u32 = 4;
const WINDOW: i32 = 64;

pub struct Msac<'a> {
    data: &'a [u8],
    position: usize,
    dif: u64,
    rng: u32,
    cnt: i32,
    update: bool,
}

impl<'a> Msac<'a> {
    pub fn new(data: &'a [u8], disable_cdf_update: bool) -> Self {
        let mut msac =
            Self { data, position: 0, dif: 0, rng: 0x8000, cnt: -15, update: !disable_cdf_update };
        msac.refill();
        msac
    }

    fn refill(&mut self) {
        let mut c = WINDOW - self.cnt - 24;
        let mut dif = self.dif;
        loop {
            let Some(&byte) = self.data.get(self.position) else {
                // Past the end the stream reads as ones.
                dif |= !(!0xFF_u64 << c);
                break;
            };
            self.position += 1;
            dif |= u64::from(byte ^ 0xFF) << c;
            c -= 8;
            if c < 0 {
                break;
            }
        }
        self.dif = dif;
        self.cnt = WINDOW - c - 24;
    }

    fn normalize(&mut self, dif: u64, rng: u32) {
        let d = 15 ^ (31 ^ rng.leading_zeros()) as i32;
        let cnt = self.cnt;
        self.dif = dif << d;
        self.rng = rng << d;
        self.cnt = cnt - d;
        if (cnt as u32) < d as u32 {
            self.refill();
        }
    }

    fn decide(&mut self, v: u32) -> bool {
        let shifted = u64::from(v) << (WINDOW - 16);
        let taken = self.dif >= shifted;
        let (dif, rng) = if taken { (self.dif - shifted, self.rng - v) } else { (self.dif, v) };
        self.normalize(dif, rng);
        !taken
    }

    pub fn bool_equi(&mut self) -> bool {
        let v = ((self.rng >> 8) << 7) + MIN_PROB;
        self.decide(v)
    }

    /// A bit with fixed probability `f` (inverted, 15-bit).
    pub fn bool_fixed(&mut self, f: u32) -> bool {
        let v = (((self.rng >> 8) * (f >> PROB_SHIFT)) >> (7 - PROB_SHIFT)) + MIN_PROB;
        self.decide(v)
    }

    pub fn bool_adapt(&mut self, cdf: &mut [u16]) -> bool {
        let bit = self.bool_fixed(u32::from(cdf[0]));
        if self.update {
            let count = cdf[1];
            let rate = 4 + (count >> 4);
            if bit {
                cdf[0] += (32768 - cdf[0]) >> rate;
            } else {
                cdf[0] -= cdf[0] >> rate;
            }
            cdf[1] = count + u16::from(count < 32);
        }
        bit
    }

    /// A symbol in 0..=n from an adaptive CDF of n + 1 symbols.
    pub fn symbol(&mut self, cdf: &mut [u16], n: usize) -> usize {
        let c = (self.dif >> (WINDOW - 16)) as u32;
        let r = self.rng >> 8;
        let mut v = self.rng;
        let mut u;
        let mut value = 0;
        loop {
            u = v;
            v = ((r * (u32::from(cdf[value]) >> PROB_SHIFT)) >> (7 - PROB_SHIFT))
                + MIN_PROB * (n - value) as u32;
            if c >= v {
                break;
            }
            value += 1;
        }
        self.normalize(self.dif - (u64::from(v) << (WINDOW - 16)), u - v);
        if self.update {
            let count = cdf[n];
            let rate = 4 + (count >> 4) + u16::from(n > 2);
            for (i, p) in cdf[..n].iter_mut().enumerate() {
                if i < value {
                    *p += (32768 - *p) >> rate;
                } else {
                    *p -= *p >> rate;
                }
            }
            cdf[n] = count + u16::from(count < 32);
        }
        value
    }

    pub fn bools(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |v, _| v << 1 | u32::from(self.bool_equi()))
    }

    /// A value in 0..n coded with the shortest uniform code.
    pub fn uniform(&mut self, n: u32) -> u32 {
        let l = 32 - n.leading_zeros();
        let m = (1 << l) - n;
        let v = self.bools(l - 1);
        if v < m { v } else { (v << 1) - m + u32::from(self.bool_equi()) }
    }

    /// Coefficient tokens 3..=15, read as up to four 4-ary symbols.
    pub fn hi_tok(&mut self, cdf: &mut [u16]) -> u32 {
        let mut tok = 3;
        for _ in 0..4 {
            let part = self.symbol(cdf, 3) as u32;
            tok += part;
            if part < 3 {
                break;
            }
        }
        tok
    }

    /// A sub-exponential code recentred on `reference`, in 0..n with n >> k == 8.
    pub fn subexp(&mut self, reference: i32, n: i32, mut k: u32) -> i32 {
        let mut a = 0;
        if self.bool_equi() {
            if self.bool_equi() {
                k += u32::from(self.bool_equi()) + 1;
            }
            a = 1 << k;
        }
        let v = (self.bools(k) + a) as i32;
        if reference * 2 <= n {
            inv_recenter(reference, v)
        } else {
            n - 1 - inv_recenter(n - 1 - reference, v)
        }
    }
}

fn inv_recenter(r: i32, v: i32) -> i32 {
    if v > r << 1 {
        v
    } else if v & 1 == 0 {
        (v >> 1) + r
    } else {
        r - ((v + 1) >> 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equiprobable_bits_round_trip_a_known_stream() {
        // Bytes are inverted into the window, so 0xFF reads as the lowest
        // interval: a run of "true" bits; 0x00 the highest: "false".
        let mut ones = Msac::new(&[0xFF; 8], false);
        assert!((0..16).all(|_| ones.bool_equi()));
        let mut zeros = Msac::new(&[0; 8], false);
        assert!((0..16).all(|_| !zeros.bool_equi()));
    }

    #[test]
    fn adaptation_moves_the_cdf_towards_decoded_symbols() {
        let mut cdf = [24576, 16384, 8192, 0];
        let mut msac = Msac::new(&[0x55, 0xAA, 0x33, 0xCC, 0x0F, 0xF0], false);
        let before = cdf;
        for _ in 0..8 {
            assert!(msac.symbol(&mut cdf, 3) <= 3);
        }
        assert_ne!(cdf, before);
        assert_eq!(cdf[3], 8);
    }
}
