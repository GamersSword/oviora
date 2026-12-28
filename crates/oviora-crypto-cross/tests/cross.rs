//! oviora-crypto against the C e2e module (third_party, OpenSSL) and OpenSSL's Ed25519, case by case.
#![cfg(oviora_c_ref)]

use oviora_crypto as rs;
use oviora_crypto_cross::c;

const CASES: usize = 10_000;

/// splitmix64: reproducible inputs (the seed is printed so a failure can be replayed)
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let seed = std::env::var("OVIORA_CROSS_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0x0f1a_2026);
        println!("seed {seed}");
        Rng(seed)
    }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    fn arr<const N: usize>(&mut self) -> [u8; N] {
        self.bytes(N).try_into().unwrap()
    }
    /// Message lengths: mostly short chat messages, some empty, some around block edges, some large
    fn len(&mut self) -> usize {
        match self.below(10) {
            0 => 0,
            1 => 16 * self.below(8) + self.below(3),
            2 => self.below(70_000),
            _ => self.below(512),
        }
    }
}

#[test]
fn public_keys_and_fingerprints_match() {
    let mut r = Rng::new();
    for _ in 0..CASES {
        let k: [u8; 32] = r.arr();
        let (rc, p) = c::public(&k);
        assert_eq!(rc, 0);
        assert_eq!(rs::public_key(&k), p);
        let other: [u8; 32] = r.arr();
        assert_eq!(rs::fingerprint(&p, &other), c::fingerprint(&p, &other));
        assert_eq!(rs::fingerprint(&other, &p), c::fingerprint(&p, &other));
    }
    let k: [u8; 32] = r.arr();
    assert_eq!(rs::fingerprint(&k, &k), c::fingerprint(&k, &k));
    // keys made by either side open messages from the other
    let (rc, ck, cp) = c::keygen();
    assert_eq!(rc, 0);
    assert_eq!(rs::public_key(&ck), cp);
    let (rk, rp) = rs::keygen().unwrap();
    assert_eq!(c::public(&rk), (0, rp));
}

#[test]
fn c_encrypts_rust_decrypts() {
    let mut r = Rng::new();
    for i in 0..CASES {
        let (s, r_) = (r.arr::<32>(), r.arr::<32>());
        let (s_pub, r_pub) = (rs::public_key(&s), rs::public_key(&r_));
        let n = r.below(80);
        let aad = r.bytes(n);
        let n = r.len();
        let plain = r.bytes(n);
        let (rc, eph, nonce, ct) = c::encrypt(&s, &r_pub, &aad, &plain);
        assert_eq!(rc, 0, "case {i}");
        let out = rs::decrypt(&r_, &s_pub, &eph, &nonce, &aad, &ct)
            .unwrap_or_else(|e| panic!("case {i}: {e}"));
        assert_eq!(&out[..], &plain[..], "case {i}");
        tamper_agrees(&mut r, &r_, &s_pub, &eph, &nonce, &aad, &ct);
    }
}

#[test]
fn rust_encrypts_c_decrypts() {
    let mut r = Rng::new();
    for i in 0..CASES {
        let (s, r_) = (r.arr::<32>(), r.arr::<32>());
        let (s_pub, r_pub) = (rs::public_key(&s), rs::public_key(&r_));
        let n = r.below(80);
        let aad = r.bytes(n);
        let n = r.len();
        let plain = r.bytes(n);
        let m = rs::encrypt(&s, &r_pub, &aad, &plain).unwrap();
        let (rc, out) = c::decrypt(&r_, &s_pub, &m.eph_pub, &m.nonce, &aad, &m.ct);
        assert_eq!(rc, 0, "case {i}");
        assert_eq!(out, plain, "case {i}");
        tamper_agrees(&mut r, &r_, &s_pub, &m.eph_pub, &m.nonce, &aad, &m.ct);
    }
}

/// One random change to a message: both sides must refuse it with the same code
fn tamper_agrees(
    r: &mut Rng,
    priv_: &[u8; 32],
    sender: &[u8; 32],
    eph: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ct: &[u8],
) {
    let (mut sender, mut eph, mut nonce, mut aad, mut ct) =
        (*sender, *eph, *nonce, aad.to_vec(), ct.to_vec());
    let bit = 1u8 << r.below(8);
    match r.below(6) {
        0 => {
            let i = r.below(ct.len());
            ct[i] ^= bit;
        }
        1 => {
            let n = ct.len();
            ct[n - 1 - r.below(16)] ^= bit; // the tag
        }
        2 => nonce[r.below(12)] ^= bit,
        3 => eph[r.below(31)] ^= bit, // not the top byte's high bit: X25519 ignores it, see below
        4 => sender[r.below(31)] ^= bit,
        _ => {
            if aad.is_empty() || r.below(2) == 0 {
                aad.push(r.next() as u8);
            } else {
                let i = r.below(aad.len());
                aad[i] ^= bit;
            }
        }
    }
    let (c_rc, _) = c::decrypt(priv_, &sender, &eph, &nonce, &aad, &ct);
    let rs_rc = rs::decrypt(priv_, &sender, &eph, &nonce, &aad, &ct)
        .map(|_| ())
        .err()
        .map_or(0, rs::Error::code);
    assert_ne!(c_rc, 0, "C accepted a changed message");
    assert_eq!(rs_rc, c_rc);
}

fn h32(s: &str) -> [u8; 32] {
    (0..32)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

/// X25519 public values that give an all-zero (or otherwise degenerate) shared secret, plus non-canonical
/// encodings (>= p) and set high bits
fn odd_points() -> Vec<[u8; 32]> {
    let base = [
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
        "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "0900000000000000000000000000000000000000000000000000000000000000",
        "f0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    ];
    let mut v: Vec<[u8; 32]> = base.iter().map(|s| h32(s)).collect();
    for p in v.clone() {
        let mut q = p;
        q[31] |= 0x80;
        v.push(q);
    }
    v
}

#[test]
fn x25519_matches_openssl_on_odd_inputs() {
    let mut r = Rng::new();
    let mut points = odd_points();
    for _ in 0..CASES {
        points.push(r.arr());
    }
    for u in &points {
        let k: [u8; 32] = r.arr();
        let ours = x25519_dalek::x25519(k, *u);
        match c::x25519(&k, u) {
            Some(theirs) => assert_eq!(ours, theirs, "u {u:02x?}"),
            None => assert_eq!(
                ours, [0; 32],
                "OpenSSL refused a non-zero result, u {u:02x?}"
            ),
        }
    }
}

#[test]
fn degenerate_keys_give_the_same_code() {
    let mut r = Rng::new();
    let s: [u8; 32] = r.arr();
    let rk: [u8; 32] = r.arr();
    let (s_pub, r_pub) = (rs::public_key(&s), rs::public_key(&rk));
    let plain = b"hi".to_vec();
    for p in odd_points() {
        // encrypt to a degenerate recipient
        let (c_rc, ..) = c::encrypt(&s, &p, b"ad", &plain);
        let rs_rc = rs::encrypt(&s, &p, b"ad", &plain)
            .map(|_| ())
            .err()
            .map_or(0, rs::Error::code);
        assert_eq!(rs_rc, c_rc, "encrypt to {p:02x?}");
        // decrypt with a degenerate ephemeral or sender key
        let m = rs::encrypt(&s, &r_pub, b"ad", &plain).unwrap();
        for (sender, eph) in [(s_pub, p), (p, m.eph_pub)] {
            let (c_rc, _) = c::decrypt(&rk, &sender, &eph, &m.nonce, b"ad", &m.ct);
            let rs_rc = rs::decrypt(&rk, &sender, &eph, &m.nonce, b"ad", &m.ct)
                .map(|_| ())
                .err()
                .map_or(0, rs::Error::code);
            assert_eq!(rs_rc, c_rc, "decrypt sender {sender:02x?} eph {eph:02x?}");
        }
    }
    // too short for a tag
    for n in 0..16 {
        let ct = vec![0u8; n];
        let (c_rc, _) = c::decrypt(&rk, &s_pub, &s_pub, &[0; 12], b"", &ct);
        assert_eq!(c_rc, 11);
        assert_eq!(
            rs::decrypt(&rk, &s_pub, &s_pub, &[0; 12], b"", &ct)
                .err()
                .map(rs::Error::code),
            Some(11)
        );
    }
}

/// The high bit of an X25519 public value is ignored by both (RFC 7748), so flipping it changes nothing in the
/// DH but does change the HKDF salt: both must refuse the message alike
#[test]
fn high_bit_of_eph_is_bound_by_the_salt() {
    let mut r = Rng::new();
    for _ in 0..200 {
        let (s, rk) = (r.arr::<32>(), r.arr::<32>());
        let (s_pub, r_pub) = (rs::public_key(&s), rs::public_key(&rk));
        let m = rs::encrypt(&s, &r_pub, b"", b"x").unwrap();
        let mut eph = m.eph_pub;
        eph[31] ^= 0x80;
        let (c_rc, _) = c::decrypt(&rk, &s_pub, &eph, &m.nonce, b"", &m.ct);
        let rs_rc = rs::decrypt(&rk, &s_pub, &eph, &m.nonce, b"", &m.ct)
            .err()
            .map(rs::Error::code);
        assert_eq!(c_rc, 17);
        assert_eq!(rs_rc, Some(17));
    }
}

#[test]
fn ed25519_matches_openssl() {
    let mut r = Rng::new();
    for i in 0..CASES {
        let seed: [u8; 32] = r.arr();
        let pk = c::ed25519_public(&seed);
        let n = r.len().min(4096);
        let msg = r.bytes(n);
        let sig = c::ed25519_sign(&seed, &msg);
        assert!(rs::ed25519_verify(&pk, &msg, &sig), "case {i}");
        // one random change to key, message or signature
        let (mut pk2, mut msg2, mut sig2) = (pk, msg.clone(), sig);
        let bit = 1u8 << r.below(8);
        match r.below(3) {
            0 => pk2[r.below(32)] ^= bit,
            1 if !msg2.is_empty() => {
                let j = r.below(msg2.len());
                msg2[j] ^= bit;
            }
            1 => msg2.push(0),
            _ => sig2[r.below(64)] ^= bit,
        }
        assert_eq!(
            rs::ed25519_verify(&pk2, &msg2, &sig2),
            c::ed25519_verify(&pk2, &msg2, &sig2),
            "case {i} tampered"
        );
    }
}

/// Malleability edges where Ed25519 implementations are known to differ
#[test]
fn ed25519_edge_cases_match_openssl() {
    let mut r = Rng::new();
    let seed: [u8; 32] = r.arr();
    let pk = c::ed25519_public(&seed);
    let msg = b"manifest";
    let sig = c::ed25519_sign(&seed, msg);

    // s + L (non-canonical s)
    let l = h32("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010");
    let mut big = sig;
    let mut carry = 0u16;
    for i in 0..32 {
        let v = u16::from(big[32 + i]) + u16::from(l[i]) + carry;
        big[32 + i] = v as u8;
        carry = v >> 8;
    }
    let mut cases: Vec<([u8; 32], Vec<u8>, [u8; 64])> = vec![(pk, msg.to_vec(), big)];

    // Identity key and identity R with s = 0: passes a cofactorless check unless small-order keys are refused
    let identity = h32("0100000000000000000000000000000000000000000000000000000000000000");
    let mut s0 = [0u8; 64];
    s0[..32].copy_from_slice(&identity);
    cases.push((identity, msg.to_vec(), s0));
    // Non-canonical identity encoding (y = p + 1)
    let noncanon = h32("eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f");
    cases.push((noncanon, msg.to_vec(), s0));
    let mut s0n = s0;
    s0n[..32].copy_from_slice(&noncanon);
    cases.push((identity, msg.to_vec(), s0n));
    cases.push((pk, msg.to_vec(), [0u8; 64]));
    cases.push(([0u8; 32], msg.to_vec(), sig));

    let mut differ = Vec::new();
    for (i, (k, m, s)) in cases.iter().enumerate() {
        let (ours, theirs) = (rs::ed25519_verify(k, m, s), c::ed25519_verify(k, m, s));
        println!("edge {i}: rust {ours} openssl {theirs}");
        if ours != theirs {
            differ.push(i);
        }
    }
    assert!(
        differ.is_empty(),
        "edge cases where the verdicts differ: {differ:?}"
    );
}
