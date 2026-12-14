//! Deterministic randomness for the bench: the same seed gives the same workload and schedule.

/// JavaScript's `ToUint32` (`x >>> 0`): truncate toward zero, modulo 2^32; NaN and infinities are 0.
pub fn to_u32(x: f64) -> u32 {
    if !x.is_finite() {
        return 0;
    }
    let t = x.trunc();
    t.rem_euclid(4_294_967_296.0) as u32
}

/// mulberry32: floats in [0, 1), the sequence of bench/prng.ts `prng(seed)`.
#[derive(Debug, Clone)]
pub struct Prng {
    a: u32,
}

impl Prng {
    /// `prng(seed)`; the seed is a JavaScript number (`seed >>> 0`).
    pub fn new(seed: f64) -> Prng {
        Prng { a: to_u32(seed) }
    }

    /// The next float in [0, 1).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> f64 {
        self.a = self.a.wrapping_add(0x6d2b_79f5);
        let mut t = self.a;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }
}

/// An index in [0, n) with P(rank r) ∝ 1 / (r+1)^s (s = 0 uniform; larger s more skewed).
pub fn zipf(rand: &mut Prng, n: usize, s: f64) -> usize {
    let weights: Vec<f64> = (0..n).map(|r| 1.0 / ((r + 1) as f64).powf(s)).collect();
    let total = weights.iter().fold(0.0, |x, y| x + y);
    let mut u = rand.next() * total;
    for (r, w) in weights.iter().enumerate() {
        u -= w;
        if u <= 0.0 {
            return r;
        }
    }
    n - 1
}

/// A uniformly chosen element.
pub fn pick<'a, T>(rand: &mut Prng, xs: &'a [T]) -> &'a T {
    &xs[(rand.next() * xs.len() as f64).floor() as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mulberry32_matches_the_typescript_sequence() {
        // The TypeScript bench's first three values for seed 1 (frozen: that bench was removed).
        let mut r = Prng::new(1.0);
        assert_eq!([r.next(), r.next(), r.next()], [0.6270739405881613, 0.002735721180215478, 0.5274470399599522]);
        let mut r = Prng::new(7919.0 * 3.0 + 17.0);
        assert_eq!([r.next(), r.next()], [0.7951061737257987, 0.8760840957984328]);
        // workload.ts's task stream: seed * 104729 + skew * 1000 + 3, a float sum.
        let mut r = Prng::new(2.0 * 104729.0 + 0.8 * 1000.0 + 3.0);
        assert_eq!([r.next(), r.next()], [0.876257618656382, 0.26405270863324404]);
    }

    #[test]
    fn to_u32_wraps_like_javascript() {
        assert_eq!(to_u32(-1.0), u32::MAX);
        assert_eq!(to_u32(4_294_967_297.0), 1);
        assert_eq!(to_u32(1.9), 1);
        assert_eq!(to_u32(f64::NAN), 0);
    }

    #[test]
    fn zipf_uniform_and_skewed() {
        let mut r = Prng::new(5.0);
        let mut counts = [0; 4];
        for _ in 0..4000 {
            counts[zipf(&mut r, 4, 1.5)] += 1;
        }
        assert!(counts[0] > counts[1] && counts[1] > counts[3]);
    }
}
