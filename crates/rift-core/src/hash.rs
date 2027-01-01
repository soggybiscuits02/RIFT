//! BLAKE2b-128 content hashing (docs/rust-port.md §3.8.1).
//!
//! Bit-identical to Python `hashlib.blake2b(data, digest_size=16)`:
//! same algorithm, same variable-output parameterisation the Rust
//! `blake2` crate's `Blake2bVar(16)` uses, implemented in-tree so the
//! crate stays zero-dependency and builds offline. Pinned against
//! Python by the golden corpus `source_hash` values in tests.
//!
//! Hash inputs are canonical source bytes, never JSON.

const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    // ChaCha-style quarter round (RFC 7693 §2.5): note `b ^= c`, using
    // the *updated* c — not `b ^= d`.
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for i in 0..16 {
        m[i] = u64::from_le_bytes(block[i * 8..i * 8 + 8].try_into().unwrap());
    }
    let mut v: [u64; 16] = [
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7], IV[0], IV[1], IV[2], IV[3], IV[4], IV[5],
        IV[6], IV[7],
    ];
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for round in 0..12 {
        let s = &SIGMA[round];
        g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// One-shot BLAKE2b with variable output length (1..=64), no key —
/// exactly Python `hashlib.blake2b(data, digest_size=out_len)`.
pub fn blake2b(out_len: usize, data: &[u8]) -> Vec<u8> {
    assert!((1..=64).contains(&out_len));
    let mut h = IV;
    // Parameter block: digest_length | key_length=0<<8 | fanout=1<<16 | depth=1<<24
    h[0] ^= 0x0101_0000 ^ (out_len as u64);
    if data.is_empty() {
        let block = [0u8; 128];
        compress(&mut h, &block, 0, true);
    } else {
        let mut offset = 0usize;
        let mut t: u128 = 0;
        while offset < data.len() {
            let remaining = data.len() - offset;
            let take = remaining.min(128);
            let is_last = offset + take == data.len();
            t += take as u128;
            let mut block = [0u8; 128];
            block[..take].copy_from_slice(&data[offset..offset + take]);
            compress(&mut h, &block, t, is_last);
            offset += take;
        }
    }
    let mut out = Vec::with_capacity(64);
    for word in h.iter() {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(out_len);
    out
}

pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Python `store.content_hash`: BLAKE2b-128 hex of the UTF-8 text.
pub fn content_hash(text: &str) -> String {
    to_hex(&blake2b(16, text.as_bytes()))
}

/// Python `store.short_hash`: `"b2_" + content_hash[:8]`.
pub fn short_hash(text: &str) -> String {
    format!("b2_{}", &content_hash(text)[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        // hashlib.blake2b(data, digest_size=..) reference values.
        assert_eq!(content_hash(""), "cae66941d9efbd404e4d88758ea67670");
        assert_eq!(content_hash("abc"), "cf4ab791c62b8d2b2109c90275287816");
        assert_eq!(
            to_hex(&blake2b(64, b"abc")),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
        assert_eq!(content_hash("hello world"), "e9a804b2e527fd3601d2ffc0bb023cd6");
        // multi-block + exact-block boundary paths (200 / 128 / 129 bytes)
        assert_eq!(
            content_hash(&"a".repeat(200)),
            "d63a46941ee0449fd1a7292005e08096"
        );
        assert_eq!(
            content_hash(&"x".repeat(128)),
            "874acca82a22239ec64a3e70c3ae494e"
        );
        assert_eq!(
            to_hex(&blake2b(32, &vec![b'x'; 129])),
            "03b0758fa71d249c846c2304a2b9996e6ae66ffa7e5528f9e612e089a360fc8d"
        );
        assert_eq!(short_hash("abc"), "b2_cf4ab791");
        // Varied-word patterned data (repeated-byte inputs cannot detect
        // SIGMA permutation errors — words 10/13 in row 8 are the classic
        // transposition; these vectors pin the full schedule).
        let pat = |n: usize| -> Vec<u8> { (0..n).map(|i| ((i * 31 + 17) % 256) as u8).collect() };
        assert_eq!(to_hex(&blake2b(16, &pat(128))), "210540678d64afa23c1a25a0952b7267");
        assert_eq!(to_hex(&blake2b(16, &pat(700))), "0775f8dbe15494940af76479d20d01b9");
        assert_eq!(content_hash(&"a".repeat(1000)), "a0e5a332e985551c28a377c40f4139c3");
    }
}
