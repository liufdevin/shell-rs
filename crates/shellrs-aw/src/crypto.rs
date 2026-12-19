//! Allwinner `IMAGEWTY` block-cipher decryption (RC6-32/20/32 & Twofish-256).
//!
//! Encrypted Allwinner `.img` firmware packages encrypt:
//! - the 1024-byte header with RC6-32/20/32 using key `[0; 31] || b'i'`,
//! - each file-table entry with RC6-32/20/32 using key `[1; 31] || b'm'`,
//! - FEX / standard file payloads with RC6-32/20/32 using key `[2; 31] || b'g'`,
//! - non-FEX payloads with Twofish-256 using the Allwinner Fibonacci word key
//!   `[5, 4, 9, 13, 22, 35, 57, 92]` (little-endian).

const RC6_ROUNDS: usize = 20;
const RC6_P32: u32 = 0xb7e1_5163;
const RC6_Q32: u32 = 0x9e37_79b9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryCipher {
    None,
    Rc6Content,
    TwofishNonFex,
}

#[derive(Clone, Debug)]
pub struct Rc6 {
    s: [u32; 2 * RC6_ROUNDS + 4],
}

impl Rc6 {
    pub fn new(key: &[u8]) -> Self {
        let mut l = [0u32; 8];
        let c = key.len().div_ceil(4).clamp(1, 8);
        for (i, &b) in key.iter().take(32).enumerate() {
            l[i / 4] |= u32::from(b) << ((i % 4) * 8);
        }
        let t = 2 * RC6_ROUNDS + 4;
        let mut s = [0u32; 2 * RC6_ROUNDS + 4];
        s[0] = RC6_P32;
        for i in 1..t {
            s[i] = s[i - 1].wrapping_add(RC6_Q32);
        }
        let (mut a, mut b) = (0u32, 0u32);
        let (mut i, mut j) = (0usize, 0usize);
        let v = 3 * t.max(c);
        for _ in 0..v {
            a = s[i].wrapping_add(a).wrapping_add(b).rotate_left(3);
            s[i] = a;
            b = l[j]
                .wrapping_add(a)
                .wrapping_add(b)
                .rotate_left(a.wrapping_add(b));
            l[j] = b;
            i = (i + 1) % t;
            j = (j + 1) % c;
        }
        Self { s }
    }

    #[cfg(test)]
    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        let mut a = u32::from_le_bytes(block[0..4].try_into().unwrap());
        let mut b = u32::from_le_bytes(block[4..8].try_into().unwrap());
        let mut c = u32::from_le_bytes(block[8..12].try_into().unwrap());
        let mut d = u32::from_le_bytes(block[12..16].try_into().unwrap());

        b = b.wrapping_add(self.s[0]);
        d = d.wrapping_add(self.s[1]);
        for round in 1..=RC6_ROUNDS {
            let t = b
                .wrapping_mul(b.wrapping_mul(2).wrapping_add(1))
                .rotate_left(5);
            let u = d
                .wrapping_mul(d.wrapping_mul(2).wrapping_add(1))
                .rotate_left(5);
            a = (a ^ t).rotate_left(u).wrapping_add(self.s[2 * round]);
            c = (c ^ u).rotate_left(t).wrapping_add(self.s[2 * round + 1]);
            (a, b, c, d) = (b, c, d, a);
        }
        a = a.wrapping_add(self.s[2 * RC6_ROUNDS + 2]);
        c = c.wrapping_add(self.s[2 * RC6_ROUNDS + 3]);

        block[0..4].copy_from_slice(&a.to_le_bytes());
        block[4..8].copy_from_slice(&b.to_le_bytes());
        block[8..12].copy_from_slice(&c.to_le_bytes());
        block[12..16].copy_from_slice(&d.to_le_bytes());
    }

    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        let mut a = u32::from_le_bytes(block[0..4].try_into().unwrap());
        let mut b = u32::from_le_bytes(block[4..8].try_into().unwrap());
        let mut c = u32::from_le_bytes(block[8..12].try_into().unwrap());
        let mut d = u32::from_le_bytes(block[12..16].try_into().unwrap());

        c = c.wrapping_sub(self.s[2 * RC6_ROUNDS + 3]);
        a = a.wrapping_sub(self.s[2 * RC6_ROUNDS + 2]);
        for round in (1..=RC6_ROUNDS).rev() {
            (a, b, c, d) = (d, a, b, c);
            let u = d
                .wrapping_mul(d.wrapping_mul(2).wrapping_add(1))
                .rotate_left(5);
            let t = b
                .wrapping_mul(b.wrapping_mul(2).wrapping_add(1))
                .rotate_left(5);
            c = c.wrapping_sub(self.s[2 * round + 1]).rotate_right(t) ^ u;
            a = a.wrapping_sub(self.s[2 * round]).rotate_right(u) ^ t;
        }
        d = d.wrapping_sub(self.s[1]);
        b = b.wrapping_sub(self.s[0]);

        block[0..4].copy_from_slice(&a.to_le_bytes());
        block[4..8].copy_from_slice(&b.to_le_bytes());
        block[8..12].copy_from_slice(&c.to_le_bytes());
        block[12..16].copy_from_slice(&d.to_le_bytes());
    }

    pub fn decrypt_ecb(&self, data: &mut [u8]) {
        for block in data.as_chunks_mut::<16>().0 {
            self.decrypt_block(block);
        }
    }

    #[cfg(test)]
    pub fn encrypt_ecb(&self, data: &mut [u8]) {
        for block in data.as_chunks_mut::<16>().0 {
            self.encrypt_block(block);
        }
    }
}

// --- Twofish-256 (standard Schneier specification) ---

const Q0_T0: [u8; 16] = [
    0x8, 0x1, 0x7, 0xd, 0x6, 0xf, 0x3, 0x2, 0x0, 0xb, 0x5, 0x9, 0xe, 0xc, 0xa, 0x4,
];
const Q0_T1: [u8; 16] = [
    0xe, 0xc, 0xb, 0x8, 0x1, 0x2, 0x3, 0x5, 0xf, 0x4, 0xa, 0x6, 0x7, 0x0, 0x9, 0xd,
];
const Q0_T2: [u8; 16] = [
    0xb, 0xa, 0x5, 0xe, 0x6, 0xd, 0x9, 0x0, 0xc, 0x8, 0xf, 0x3, 0x2, 0x4, 0x7, 0x1,
];
const Q0_T3: [u8; 16] = [
    0xd, 0x7, 0xf, 0x4, 0x1, 0x2, 0x6, 0xe, 0x9, 0xb, 0x3, 0x0, 0x8, 0x5, 0xc, 0xa,
];

const Q1_T0: [u8; 16] = [
    0x2, 0x8, 0xb, 0xd, 0xf, 0x7, 0x6, 0xe, 0x3, 0x1, 0x9, 0x4, 0x0, 0xa, 0xc, 0x5,
];
const Q1_T1: [u8; 16] = [
    0x1, 0xe, 0x2, 0xb, 0x4, 0xc, 0x3, 0x7, 0x6, 0xd, 0xa, 0x5, 0xf, 0x9, 0x0, 0x8,
];
const Q1_T2: [u8; 16] = [
    0x4, 0xc, 0x7, 0x5, 0x1, 0x6, 0x9, 0xa, 0x0, 0xe, 0xd, 0x8, 0x2, 0xb, 0x3, 0xf,
];
const Q1_T3: [u8; 16] = [
    0xb, 0x9, 0x5, 0x1, 0xc, 0x3, 0xd, 0xe, 0x6, 0x4, 0x7, 0xf, 0x2, 0x0, 0x8, 0xa,
];

const MDS: [[u8; 4]; 4] = [
    [0x01, 0xef, 0x5b, 0x5b],
    [0x5b, 0xef, 0xef, 0x01],
    [0xef, 0x5b, 0x01, 0xef],
    [0xef, 0x01, 0xef, 0x5b],
];

const RS: [[u8; 8]; 4] = [
    [0x01, 0xa4, 0x55, 0x87, 0x5a, 0x58, 0xdb, 0x9e],
    [0xa4, 0x56, 0x82, 0xf3, 0x1e, 0xc6, 0x68, 0xe5],
    [0x02, 0xa1, 0xfc, 0xc1, 0x47, 0xae, 0x3d, 0x19],
    [0xa4, 0x55, 0x87, 0x5a, 0x58, 0xdb, 0x9e, 0x03],
];

fn q_perm(x: u8, t0: &[u8; 16], t1: &[u8; 16], t2: &[u8; 16], t3: &[u8; 16]) -> u8 {
    let a0 = x >> 4;
    let b0 = x & 0x0f;
    let a1 = a0 ^ b0;
    let b1 = a0 ^ ((b0 >> 1) | ((b0 & 1) << 3)) ^ ((8u8.wrapping_mul(a0)) & 0x0f);
    let a2 = t0[a1 as usize];
    let b2 = t1[b1 as usize];
    let a3 = a2 ^ b2;
    let b3 = a2 ^ ((b2 >> 1) | ((b2 & 1) << 3)) ^ ((8u8.wrapping_mul(a2)) & 0x0f);
    let a4 = t2[a3 as usize];
    let b4 = t3[b3 as usize];
    (b4 << 4) | a4
}

fn q0(x: u8) -> u8 {
    q_perm(x, &Q0_T0, &Q0_T1, &Q0_T2, &Q0_T3)
}

fn q1(x: u8) -> u8 {
    q_perm(x, &Q1_T0, &Q1_T1, &Q1_T2, &Q1_T3)
}

fn gf_mul(mut a: u8, mut b: u8, poly: u16) -> u8 {
    let mut r = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            r ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= (poly & 0xff) as u8;
        }
        b >>= 1;
    }
    r
}

fn h_func(x: u32, l: &[u32; 4]) -> u32 {
    let mut y = x.to_le_bytes();
    let l3 = l[3].to_le_bytes();
    let l2 = l[2].to_le_bytes();
    let l1 = l[1].to_le_bytes();
    let l0 = l[0].to_le_bytes();

    y[0] = q1(y[0]) ^ l3[0];
    y[1] = q0(y[1]) ^ l3[1];
    y[2] = q0(y[2]) ^ l3[2];
    y[3] = q1(y[3]) ^ l3[3];

    y[0] = q1(y[0]) ^ l2[0];
    y[1] = q1(y[1]) ^ l2[1];
    y[2] = q0(y[2]) ^ l2[2];
    y[3] = q0(y[3]) ^ l2[3];

    y[0] = q1(q0(q0(y[0]) ^ l1[0]) ^ l0[0]);
    y[1] = q0(q0(q1(y[1]) ^ l1[1]) ^ l0[1]);
    y[2] = q1(q1(q0(y[2]) ^ l1[2]) ^ l0[2]);
    y[3] = q0(q1(q1(y[3]) ^ l1[3]) ^ l0[3]);

    let mut z = [0u8; 4];
    for row in 0..4 {
        let mut acc = 0u8;
        for col in 0..4 {
            acc ^= gf_mul(MDS[row][col], y[col], 0x169);
        }
        z[row] = acc;
    }
    u32::from_le_bytes(z)
}

#[derive(Clone, Debug)]
pub struct Twofish256 {
    k: [u32; 40],
    s: [u32; 4],
}

impl Twofish256 {
    pub fn new(key: &[u8; 32]) -> Self {
        let mut me = [0u32; 4];
        let mut mo = [0u32; 4];
        for i in 0..4 {
            me[i] = u32::from_le_bytes(key[i * 8..i * 8 + 4].try_into().unwrap());
            mo[i] = u32::from_le_bytes(key[i * 8 + 4..i * 8 + 8].try_into().unwrap());
        }
        let mut s = [0u32; 4];
        for i in 0..4 {
            let chunk = &key[i * 8..i * 8 + 8];
            let mut sb = [0u8; 4];
            for row in 0..4 {
                let mut acc = 0u8;
                for col in 0..8 {
                    acc ^= gf_mul(RS[row][col], chunk[col], 0x14d);
                }
                sb[row] = acc;
            }
            s[3 - i] = u32::from_le_bytes(sb);
        }

        let mut k = [0u32; 40];
        let rho = 0x0101_0101u32;
        for i in 0..20 {
            let a = h_func((2 * i as u32).wrapping_mul(rho), &me);
            let b = h_func((2 * i as u32 + 1).wrapping_mul(rho), &mo).rotate_left(8);
            k[2 * i] = a.wrapping_add(b);
            k[2 * i + 1] = a.wrapping_add(b.wrapping_mul(2)).rotate_left(9);
        }
        Self { k, s }
    }

    fn g(&self, x: u32) -> u32 {
        h_func(x, &self.s)
    }

    #[cfg(test)]
    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        let mut r0 = u32::from_le_bytes(block[0..4].try_into().unwrap()) ^ self.k[0];
        let mut r1 = u32::from_le_bytes(block[4..8].try_into().unwrap()) ^ self.k[1];
        let mut r2 = u32::from_le_bytes(block[8..12].try_into().unwrap()) ^ self.k[2];
        let mut r3 = u32::from_le_bytes(block[12..16].try_into().unwrap()) ^ self.k[3];

        for round in 0..16 {
            let t0 = self.g(r0);
            let t1 = self.g(r1.rotate_left(8));
            let f0 = t0.wrapping_add(t1).wrapping_add(self.k[2 * round + 8]);
            let f1 = t0
                .wrapping_add(t1.wrapping_mul(2))
                .wrapping_add(self.k[2 * round + 9]);
            let n2 = (r2 ^ f0).rotate_right(1);
            let n3 = r3.rotate_left(1) ^ f1;
            r2 = r0;
            r3 = r1;
            r0 = n2;
            r1 = n3;
        }

        let c0 = r2 ^ self.k[4];
        let c1 = r3 ^ self.k[5];
        let c2 = r0 ^ self.k[6];
        let c3 = r1 ^ self.k[7];
        block[0..4].copy_from_slice(&c0.to_le_bytes());
        block[4..8].copy_from_slice(&c1.to_le_bytes());
        block[8..12].copy_from_slice(&c2.to_le_bytes());
        block[12..16].copy_from_slice(&c3.to_le_bytes());
    }

    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        let mut r2 = u32::from_le_bytes(block[0..4].try_into().unwrap()) ^ self.k[4];
        let mut r3 = u32::from_le_bytes(block[4..8].try_into().unwrap()) ^ self.k[5];
        let mut r0 = u32::from_le_bytes(block[8..12].try_into().unwrap()) ^ self.k[6];
        let mut r1 = u32::from_le_bytes(block[12..16].try_into().unwrap()) ^ self.k[7];

        for round in (0..16).rev() {
            let t0 = self.g(r2);
            let t1 = self.g(r3.rotate_left(8));
            let f0 = t0.wrapping_add(t1).wrapping_add(self.k[2 * round + 8]);
            let f1 = t0
                .wrapping_add(t1.wrapping_mul(2))
                .wrapping_add(self.k[2 * round + 9]);
            let p2 = r0.rotate_left(1) ^ f0;
            let p3 = (r1 ^ f1).rotate_right(1);
            r0 = r2;
            r1 = r3;
            r2 = p2;
            r3 = p3;
        }

        let p0 = r0 ^ self.k[0];
        let p1 = r1 ^ self.k[1];
        let p2 = r2 ^ self.k[2];
        let p3 = r3 ^ self.k[3];
        block[0..4].copy_from_slice(&p0.to_le_bytes());
        block[4..8].copy_from_slice(&p1.to_le_bytes());
        block[8..12].copy_from_slice(&p2.to_le_bytes());
        block[12..16].copy_from_slice(&p3.to_le_bytes());
    }

    pub fn decrypt_ecb(&self, data: &mut [u8]) {
        for block in data.as_chunks_mut::<16>().0 {
            self.decrypt_block(block);
        }
    }
}

/// Standard Allwinner `IMAGEWTY` cipher suite.
#[derive(Clone, Debug)]
pub struct ImageCrypto {
    pub header: Rc6,
    pub table: Rc6,
    pub content: Rc6,
    pub non_fex: Twofish256,
}

impl ImageCrypto {
    pub fn allwinner() -> Self {
        let mut header_key = [0u8; 32];
        header_key[31] = b'i';
        let mut table_key = [1u8; 32];
        table_key[31] = b'm';
        let mut content_key = [2u8; 32];
        content_key[31] = b'g';

        let mut tf_words = [0u32; 8];
        tf_words[0] = 5;
        tf_words[1] = 4;
        for i in 2..8 {
            tf_words[i] = tf_words[i - 2].wrapping_add(tf_words[i - 1]);
        }
        let mut tf_key = [0u8; 32];
        for (i, word) in tf_words.iter().enumerate() {
            tf_key[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }

        Self {
            header: Rc6::new(&header_key),
            table: Rc6::new(&table_key),
            content: Rc6::new(&content_key),
            non_fex: Twofish256::new(&tf_key),
        }
    }

    pub fn decrypt_entry_blocks(&self, cipher: EntryCipher, data: &mut [u8]) {
        match cipher {
            EntryCipher::None => {}
            EntryCipher::Rc6Content => self.content.decrypt_ecb(data),
            EntryCipher::TwofishNonFex => self.non_fex.decrypt_ecb(data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc6_32_20_32_matches_official_test_vector() {
        // Official RC6-32/20/32 (256-bit key) test vector from Rivest et al.
        let key: [u8; 32] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x12, 0x23, 0x34, 0x45, 0x56,
            0x67, 0x78, 0x89, 0x9a, 0xab, 0xbc, 0xcd, 0xde, 0xef, 0xf0, 0x10, 0x32, 0x54, 0x76,
            0x98, 0xba, 0xdc, 0xfe,
        ];
        let plaintext: [u8; 16] = [
            0x02, 0x13, 0x24, 0x35, 0x46, 0x57, 0x68, 0x79, 0x8a, 0x9b, 0xac, 0xbd, 0xce, 0xdf,
            0xe0, 0xf1,
        ];
        let expected_ciphertext: [u8; 16] = [
            0xc8, 0x24, 0x18, 0x16, 0xf0, 0xd7, 0xe4, 0x89, 0x20, 0xad, 0x16, 0xa1, 0x67, 0x4e,
            0x5d, 0x48,
        ];
        let rc6 = Rc6::new(&key);
        let mut buf = plaintext;
        rc6.encrypt_block(&mut buf);
        assert_eq!(buf, expected_ciphertext);
        rc6.decrypt_block(&mut buf);
        assert_eq!(buf, plaintext);
    }

    #[test]
    fn twofish_256_matches_official_test_vector() {
        // Official Twofish-256 ECB test vector (I=1, key=0, pt=0 -> ct from Schneier's ECB_VK/VT).
        let key = [0u8; 32];
        let plaintext = [0u8; 16];
        let expected_ciphertext: [u8; 16] = [
            0x57, 0xff, 0x73, 0x9d, 0x4d, 0xc9, 0x2c, 0x1b, 0xd7, 0xfc, 0x01, 0x70, 0x0c, 0xc8,
            0x21, 0x6f,
        ];
        let tf = Twofish256::new(&key);
        let mut buf = plaintext;
        tf.encrypt_block(&mut buf);
        assert_eq!(buf, expected_ciphertext);
        tf.decrypt_block(&mut buf);
        assert_eq!(buf, plaintext);
    }
}
