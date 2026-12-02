//! `random.Random(str)` bit-for-bit: MT19937 seeded the way CPython 3.12 seeds from a str (seed version 2:
//! `int.from_bytes(s + sha512(s))` -> `init_by_array`), `random()` (53-bit) and `betavariate` (gamma ratio).
//! The router seeds one of these with the task id, so a decision stays reproducible AND identical to the Python Core.
use sha2::{Digest, Sha512};

const N: usize = 624;
const M: usize = 397;

pub struct PyRandom {
    mt: [u32; N],
    idx: usize,
}

impl PyRandom {
    fn init_genrand(s: u32) -> [u32; N] {
        let mut mt = [0u32; N];
        mt[0] = s;
        for i in 1..N {
            mt[i] = 1812433253u32.wrapping_mul(mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_add(i as u32);
        }
        mt
    }

    fn from_key(key: &[u32]) -> PyRandom {
        let mut mt = Self::init_genrand(19650218);
        let (mut i, mut j) = (1usize, 0usize);
        for _ in 0..N.max(key.len()) {
            mt[i] = (mt[i] ^ (mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_mul(1664525)).wrapping_add(key[j]).wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= N {
                mt[0] = mt[N - 1];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        for _ in 0..N - 1 {
            mt[i] = (mt[i] ^ (mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_mul(1566083941)).wrapping_sub(i as u32);
            i += 1;
            if i >= N {
                mt[0] = mt[N - 1];
                i = 1;
            }
        }
        mt[0] = 0x8000_0000;
        PyRandom { mt, idx: N }
    }

    /// `random.Random(seed_str)`.
    pub fn seeded(seed: &str) -> PyRandom {
        let mut bytes = seed.as_bytes().to_vec();
        bytes.extend_from_slice(&Sha512::digest(seed.as_bytes()));
        // big-endian integer -> little-endian 32-bit words, most significant zero words dropped (CPython's key length)
        let mut words: Vec<u32> = bytes.rchunks(4).map(|c| c.iter().fold(0u32, |a, b| (a << 8) | *b as u32)).collect();
        while words.len() > 1 && *words.last().unwrap() == 0 {
            words.pop();
        }
        Self::from_key(&words)
    }

    fn next_u32(&mut self) -> u32 {
        if self.idx >= N {
            for k in 0..N {
                let y = (self.mt[k] & 0x8000_0000) | (self.mt[(k + 1) % N] & 0x7fff_ffff);
                let mut v = self.mt[(k + M) % N] ^ (y >> 1);
                if y & 1 == 1 {
                    v ^= 0x9908_b0df;
                }
                self.mt[k] = v;
            }
            self.idx = 0;
        }
        let mut y = self.mt[self.idx];
        self.idx += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^ (y >> 18)
    }

    pub fn random(&mut self) -> f64 {
        let (a, b) = ((self.next_u32() >> 5) as f64, (self.next_u32() >> 6) as f64);
        (a * 67108864.0 + b) * (1.0 / 9007199254740992.0)
    }

    /// `gammavariate(alpha, 1.0)` (Cheng for alpha > 1, exponential at 1, Kennedy-Gentle GS below 1).
    pub fn gammavariate(&mut self, alpha: f64) -> f64 {
        if alpha > 1.0 {
            let ainv = (2.0 * alpha - 1.0).sqrt();
            let bbb = alpha - 4f64.ln();
            let ccc = alpha + ainv;
            loop {
                let u1 = self.random();
                if !(1e-7 < u1 && u1 < 0.9999999) {
                    continue;
                }
                let u2 = 1.0 - self.random();
                let v = (u1 / (1.0 - u1)).ln() / ainv;
                let x = alpha * v.exp();
                let z = u1 * u1 * u2;
                let r = bbb + ccc * v - x;
                if r + (1.0 + 4.5f64.ln()) - 4.5 * z >= 0.0 || r >= z.ln() {
                    return x;
                }
            }
        } else if alpha == 1.0 {
            -(1.0 - self.random()).ln()
        } else {
            loop {
                let u = self.random();
                let b = (std::f64::consts::E + alpha) / std::f64::consts::E;
                let p = b * u;
                let x = if p <= 1.0 { p.powf(1.0 / alpha) } else { -((b - p) / alpha).ln() };
                let u1 = self.random();
                if p > 1.0 {
                    if u1 <= x.powf(alpha - 1.0) {
                        return x;
                    }
                } else if u1 <= (-x).exp() {
                    return x;
                }
            }
        }
    }

    pub fn betavariate(&mut self, alpha: f64, beta: f64) -> f64 {
        let y = self.gammavariate(alpha);
        if y != 0.0 {
            y / (y + self.gammavariate(beta))
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cpython_random_and_betavariate() {
        let mut r = PyRandom::seeded("tsk_abc123");
        assert_eq!([r.random(), r.random(), r.random()], [0.3290937081698073, 0.5310612788946895, 0.21368236425474574]);
        let mut r = PyRandom::seeded("tsk_abc123");
        let got: Vec<f64> = [(3.0, 3.0), (10.6, 4.2), (1.5, 0.7), (1.0, 1.0), (0.5, 0.5)].iter().map(|(a, b)| r.betavariate(*a, *b)).collect();
        assert_eq!(got, [0.5656480371967697, 0.7794713057675623, 0.45165421673072936, 0.8815765082502369, 0.723943389930858]);
        assert_eq!(PyRandom::seeded("").random(), 0.9602256525641875);
        assert_eq!(PyRandom::seeded("ünïcode-ağ").betavariate(4.8, 1.2), 0.8846360327421878);
    }
}
