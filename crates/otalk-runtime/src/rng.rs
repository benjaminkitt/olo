//! Deterministic PRNG: the same seed produces the same sequence on every machine.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rng(u64, u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut r = Rng(0x853c_49e6_748f_ea9b, (seed << 1) | 1);
        r.whole();
        r.0 = r.0.wrapping_add(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        r.whole();
        r
    }

    fn half(&mut self) -> u32 {
        // PCG, by Melissa O'Neill.
        let old = self.0;
        self.0 = old.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(self.1);
        let x = (((old >> 18) ^ old) >> 27) as u32;
        x.rotate_right((old >> 59) as u32)
    }

    pub fn whole(&mut self) -> u64 {
        (self.half() as u64) << 32 | self.half() as u64
    }

    /// From 0 up to but not including 1.
    pub fn share(&mut self) -> f64 {
        (self.whole() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// From 0 up to but not including n.
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            return 0;
        }
        ((self.whole() as u128 * n as u128) >> 64) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_and_spreads() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        let mut c = Rng::new(8);
        let first: Vec<u64> = (0..5).map(|_| a.whole()).collect();
        assert_eq!(first, (0..5).map(|_| b.whole()).collect::<Vec<_>>());
        assert_ne!(first, (0..5).map(|_| c.whole()).collect::<Vec<_>>());
        let mut seen = [0; 6];
        for _ in 0..6000 {
            seen[a.below(6) as usize] += 1;
        }
        assert!(seen.iter().all(|n| (850..1150).contains(n)), "{seen:?}");
    }
}
