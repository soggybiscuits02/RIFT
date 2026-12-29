//! CPython-compatible MT19937 (`random.Random`) — bit-exact.
//!
//! Implements CPython's seeding (`init_by_array` over the
//! little-endian 32-bit words of |seed|), `getrandbits`, `random()`
//! (53-bit), `_randbelow` rejection sampling, `randint`, `uniform`
//! and `choice` index selection, so deterministic-mode runs produce
//! the identical Rand stream as the Python oracle.

const N: usize = 624;
const M: usize = 397;
const MATRIX_A: u32 = 0x9908b0df;
const UPPER_MASK: u32 = 0x80000000;
const LOWER_MASK: u32 = 0x7fffffff;

pub struct PyRandom {
    mt: [u32; N],
    mti: usize,
}

impl PyRandom {
    pub fn new(seed: i128) -> Self {
        // CPython random_seed: key = little-endian 32-bit words of
        // abs(seed); seed 0 becomes [0].
        let mut n = if seed < 0 { -seed } else { seed } as u128;
        let mut key: Vec<u32> = Vec::new();
        while n > 0 {
            key.push((n & 0xffff_ffff) as u32);
            n >>= 32;
        }
        if key.is_empty() {
            key.push(0);
        }
        let mut r = PyRandom {
            mt: [0; N],
            mti: N + 1,
        };
        r.init_genrand(19650218);
        // init_by_array(key)
        let mut i = 1usize;
        let mut j = 0usize;
        let k_total = N.max(key.len());
        for _ in 0..k_total {
            let prev = r.mt[i - 1];
            r.mt[i] = (r.mt[i] ^ (prev ^ (prev >> 30)).wrapping_mul(1664525))
                .wrapping_add(key[j])
                .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= N {
                r.mt[0] = r.mt[N - 1];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        let mut kk = N - 1;
        while kk > 0 {
            let prev = r.mt[i - 1];
            r.mt[i] = (r.mt[i] ^ (prev ^ (prev >> 30)).wrapping_mul(1566083941))
                .wrapping_sub(i as u32);
            i += 1;
            if i >= N {
                r.mt[0] = r.mt[N - 1];
                i = 1;
            }
            kk -= 1;
        }
        r.mt[0] = 0x80000000;
        r.mti = N;
        r
    }

    fn init_genrand(&mut self, s: u32) {
        self.mt[0] = s;
        for i in 1..N {
            let prev = self.mt[i - 1];
            self.mt[i] = 1812433253u32
                .wrapping_mul(prev ^ (prev >> 30))
                .wrapping_add(i as u32);
        }
        self.mti = N;
    }

    fn genrand_uint32(&mut self) -> u32 {
        if self.mti >= N {
            self.twist();
            self.mti = 0;
        }
        let mut y = self.mt[self.mti];
        self.mti += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c5680;
        y ^= (y << 15) & 0xefc60000;
        y ^= y >> 18;
        y
    }

    fn twist(&mut self) {
        // Canonical in-place twist (as in CPython's _randommodule.c
        // and mt19937ar.c): the second loop reads entries already
        // rewritten by this pass, as does the final step's mt[0].
        for kk in 0..N - M {
            let y = (self.mt[kk] & UPPER_MASK) | (self.mt[kk + 1] & LOWER_MASK);
            self.mt[kk] = self.mt[kk + M] ^ (y >> 1) ^ if y & 1 != 0 { MATRIX_A } else { 0 };
        }
        for kk in N - M..N - 1 {
            let y = (self.mt[kk] & UPPER_MASK) | (self.mt[kk + 1] & LOWER_MASK);
            self.mt[kk] = self.mt[kk - (N - M)] ^ (y >> 1) ^ if y & 1 != 0 { MATRIX_A } else { 0 };
        }
        let y = (self.mt[N - 1] & UPPER_MASK) | (self.mt[0] & LOWER_MASK);
        self.mt[N - 1] = self.mt[M - 1] ^ (y >> 1) ^ if y & 1 != 0 { MATRIX_A } else { 0 };
    }

    pub fn getrandbits(&mut self, k: usize) -> u128 {
        if k == 0 {
            return 0;
        }
        if k <= 32 {
            return (self.genrand_uint32() >> (32 - k)) as u128;
        }
        // CPython assembles little-endian 32-bit words; the most
        // significant word is trimmed to the remaining bits.
        // (Result type u128 covers k <= 128; _randbelow only needs
        // k = bit_length of an i64-bounded range width.)
        let words = (k + 31) / 32;
        let mut result: u128 = 0;
        for i in 0..words {
            let mut r = self.genrand_uint32();
            if i == words - 1 {
                let excess = 32 * words - k;
                r >>= excess;
            }
            result |= (r as u128) << (32 * i);
        }
        result
    }

    /// Value in [0, n) via CPython `_randbelow_with_getrandbits`.
    pub fn randbelow(&mut self, n: i128) -> i128 {
        debug_assert!(n > 0);
        let k = 128 - (n as u128).leading_zeros() as usize; // bit_length
        loop {
            let r = self.getrandbits(k) as i128;
            if r < n {
                return r;
            }
        }
    }

    pub fn randint(&mut self, lo: i128, hi: i128) -> i128 {
        lo + self.randbelow(hi - lo + 1)
    }

    pub fn random(&mut self) -> f64 {
        let a = (self.genrand_uint32() >> 5) as f64;
        let b = (self.genrand_uint32() >> 6) as f64;
        (a * 67108864.0 + b) * (1.0 / 9007199254740992.0)
    }

    pub fn uniform(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.random()
    }

    /// Index for `seq[self._randbelow(len(seq))]`.
    pub fn choice_index(&mut self, len: usize) -> usize {
        self.randbelow(len as i128) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpython_vectors() {
        let mut r = PyRandom::new(0);
        let v: Vec<i128> = (0..5).map(|_| r.randint(1, 100)).collect();
        assert_eq!(v, vec![50, 98, 54, 6, 34]);

        let mut r = PyRandom::new(42);
        assert_eq!(r.random(), 0.6394267984578837);
        assert_eq!(r.random(), 0.025010755222666936);

        let mut r = PyRandom::new(0);
        assert_eq!(r.randint(0, 1 << 40), 849735321549);
        assert_eq!(r.randint(-5, 5), 1);

        let mut r = PyRandom::new(7);
        assert_eq!(r.getrandbits(32), 1390851128);
        assert_eq!(r.getrandbits(5), 30);

        let mut r = PyRandom::new(0);
        assert_eq!('a' as i128 + r.choice_index(26) as i128, 'm' as i128);

        let mut r = PyRandom::new(123);
        assert_eq!(r.uniform(-100.0, 100.0), -89.52728022981114);
    }
}
