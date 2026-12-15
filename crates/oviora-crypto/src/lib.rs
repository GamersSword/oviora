//! End-to-end encrypted messages between friends, byte-compatible with the C module it replaces
//! (third_party/chiaki-ng/lib/src/e2e.c), plus the Ed25519 check used for signed update manifests.
//!
//! Every device has an X25519 identity key pair; only the public key leaves the device. A message is
//! encrypted separately for each device that should read it:
//!
//! ```text
//! e   = fresh X25519 key pair (per message and device)
//! ikm = X25519(e, recipient) || X25519(sender, recipient)
//! key = HKDF-SHA256(ikm, salt = e.pub || sender.pub || recipient.pub, info = "Oviora E2E v1", 32 bytes)
//! ct  = AES-256-GCM(key, nonce = 12 random bytes, aad, plaintext) with the 16 byte tag appended
//! ```
//!
//! The static-static part ties the message to the sender's key; the ephemeral part means a later leak of the
//! sender's private key alone does not open old messages. `aad` binds the message to its metadata (sender
//! user, recipient user, message id) so the server cannot move it elsewhere.
#![forbid(unsafe_code)]

// Re-exported so callers wipe secrets with the same version this crate uses
pub use zeroize;

use aes_gcm::aead::{AeadInOut, KeyInit, Nonce, Tag};
use aes_gcm::{Aes256Gcm, Key};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use x25519_dalek::{X25519_BASEPOINT_BYTES, x25519};
use zeroize::{Zeroize, Zeroizing};

pub const KEY_SIZE: usize = 32;
pub const NONCE_SIZE: usize = 12;
pub const TAG_SIZE: usize = 16;
/// Bytes of the "safety code" fingerprint (shown as digit groups by the apps)
pub const FINGERPRINT_SIZE: usize = 32;
pub const ED25519_PUBLIC_KEY_SIZE: usize = 32;
pub const ED25519_SIGNATURE_SIZE: usize = 64;

const E2E_INFO: &[u8] = b"Oviora E2E v1";

/// Failures, each mapping to the `ChiakiErrorCode` the C module returned in the same situation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Random source failed, a shared secret came out all-zero (a low-order public key), or a length limit hit
    Unknown,
    /// Ciphertext shorter than the tag
    InvalidData,
    /// The message was not made by that sender for this recipient, or was changed
    InvalidMac,
}

impl Error {
    /// The numeric `ChiakiErrorCode` (common.h) for this error
    pub const fn code(self) -> i32 {
        match self {
            Error::Unknown => 1,
            Error::InvalidData => 11,
            Error::InvalidMac => 17,
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::Unknown => "e2e: internal failure",
            Error::InvalidData => "e2e: malformed message",
            Error::InvalidMac => "e2e: message not authentic",
        })
    }
}

impl std::error::Error for Error {}

pub type PrivateKey = [u8; KEY_SIZE];
pub type PublicKey = [u8; KEY_SIZE];

/// The public key of a private key (X25519 clamps any 32 bytes into a valid scalar)
pub fn public_key(private: &PrivateKey) -> PublicKey {
    x25519(*private, X25519_BASEPOINT_BYTES)
}

/// A new identity key pair from the OS random source
pub fn keygen() -> Result<(Zeroizing<PrivateKey>, PublicKey), Error> {
    let mut private = Zeroizing::new([0u8; KEY_SIZE]);
    getrandom::fill(private.as_mut()).map_err(|_| Error::Unknown)?;
    let public = public_key(&private);
    Ok((private, public))
}

/// X25519(private, public) into `out`. An all-zero result (a low-order public key) is refused; OpenSSL 3's
/// X25519 derive fails there, which the C module reported as CHIAKI_ERR_UNKNOWN.
fn dh(private: &PrivateKey, public: &PublicKey, out: &mut [u8]) -> Result<(), Error> {
    let mut shared = Zeroizing::new(x25519(*private, *public));
    // Constant-time all-zero test
    let acc = shared.iter().fold(0u8, |acc, b| acc | b);
    if acc == 0 {
        return Err(Error::Unknown);
    }
    out.copy_from_slice(shared.as_ref());
    shared.zeroize();
    Ok(())
}

/// The AES key of one message from both DH results and the three public keys
fn message_key(
    ikm: &[u8; 2 * KEY_SIZE],
    eph_pub: &PublicKey,
    sender_pub: &PublicKey,
    recipient_pub: &PublicKey,
) -> Result<Zeroizing<[u8; KEY_SIZE]>, Error> {
    let mut salt = [0u8; 3 * KEY_SIZE];
    salt[..KEY_SIZE].copy_from_slice(eph_pub);
    salt[KEY_SIZE..2 * KEY_SIZE].copy_from_slice(sender_pub);
    salt[2 * KEY_SIZE..].copy_from_slice(recipient_pub);
    let mut key = Zeroizing::new([0u8; KEY_SIZE]);
    Hkdf::<Sha256>::new(Some(&salt), ikm)
        .expand(E2E_INFO, key.as_mut())
        .map_err(|_| Error::Unknown)?;
    Ok(key)
}

fn cipher(key: &[u8; KEY_SIZE]) -> Aes256Gcm {
    Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key))
}

/// What travels with a message besides the ciphertext
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub eph_pub: PublicKey,
    pub nonce: [u8; NONCE_SIZE],
    pub tag: [u8; TAG_SIZE],
}

/// Encrypts `buf` (the plaintext) in place for one recipient device with a fresh ephemeral key and nonce
pub fn encrypt_detached(
    sender_priv: &PrivateKey,
    recipient_pub: &PublicKey,
    aad: &[u8],
    buf: &mut [u8],
) -> Result<Header, Error> {
    let (eph_priv, _) = keygen()?;
    let mut nonce = [0u8; NONCE_SIZE];
    getrandom::fill(&mut nonce).map_err(|_| Error::Unknown)?;
    let (eph_pub, tag) =
        encrypt_detached_with(sender_priv, recipient_pub, &eph_priv, &nonce, aad, buf)?;
    Ok(Header {
        eph_pub,
        nonce,
        tag,
    })
}

/// [`encrypt_detached`] with a caller-chosen ephemeral key and nonce. Only for test vectors: reusing either
/// breaks the scheme. Returns the ephemeral public key and the tag.
pub fn encrypt_detached_with(
    sender_priv: &PrivateKey,
    recipient_pub: &PublicKey,
    eph_priv: &PrivateKey,
    nonce: &[u8; NONCE_SIZE],
    aad: &[u8],
    buf: &mut [u8],
) -> Result<(PublicKey, [u8; TAG_SIZE]), Error> {
    let eph_pub = public_key(eph_priv);
    let sender_pub = public_key(sender_priv);
    let mut ikm = Zeroizing::new([0u8; 2 * KEY_SIZE]);
    dh(eph_priv, recipient_pub, &mut ikm[..KEY_SIZE])?;
    dh(sender_priv, recipient_pub, &mut ikm[KEY_SIZE..])?;
    let key = message_key(&ikm, &eph_pub, &sender_pub, recipient_pub)?;
    let tag = cipher(&key)
        .encrypt_inout_detached(&Nonce::<Aes256Gcm>::from(*nonce), aad, buf.into())
        .map_err(|_| Error::Unknown)?;
    Ok((eph_pub, tag.into()))
}

/// Opens `buf` (the ciphertext without the tag) in place. On failure `buf` is zeroed, so no unauthenticated
/// plaintext is ever left behind.
pub fn decrypt_detached(
    recipient_priv: &PrivateKey,
    sender_pub: &PublicKey,
    eph_pub: &PublicKey,
    nonce: &[u8; NONCE_SIZE],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; TAG_SIZE],
) -> Result<(), Error> {
    let recipient_pub = public_key(recipient_priv);
    let mut ikm = Zeroizing::new([0u8; 2 * KEY_SIZE]);
    let result = dh(recipient_priv, eph_pub, &mut ikm[..KEY_SIZE])
        .and_then(|()| dh(recipient_priv, sender_pub, &mut ikm[KEY_SIZE..]))
        .and_then(|()| message_key(&ikm, eph_pub, sender_pub, &recipient_pub))
        .and_then(|key| {
            cipher(&key)
                .decrypt_inout_detached(
                    &Nonce::<Aes256Gcm>::from(*nonce),
                    aad,
                    buf.into(),
                    &Tag::<Aes256Gcm>::from(*tag),
                )
                .map_err(|_| Error::InvalidMac)
        });
    if result.is_err() {
        buf.zeroize();
    }
    result
}

/// A sealed message for one device
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub eph_pub: PublicKey,
    pub nonce: [u8; NONCE_SIZE],
    /// Ciphertext with the 16 byte tag appended
    pub ct: Vec<u8>,
}

/// Encrypts `plain` for one recipient device
pub fn encrypt(
    sender_priv: &PrivateKey,
    recipient_pub: &PublicKey,
    aad: &[u8],
    plain: &[u8],
) -> Result<Sealed, Error> {
    let mut ct = Vec::with_capacity(plain.len() + TAG_SIZE);
    ct.extend_from_slice(plain);
    let header = encrypt_detached(sender_priv, recipient_pub, aad, &mut ct)?;
    ct.extend_from_slice(&header.tag);
    Ok(Sealed {
        eph_pub: header.eph_pub,
        nonce: header.nonce,
        ct,
    })
}

/// Opens a message for this device; `ct` includes the tag
pub fn decrypt(
    recipient_priv: &PrivateKey,
    sender_pub: &PublicKey,
    eph_pub: &PublicKey,
    nonce: &[u8; NONCE_SIZE],
    aad: &[u8],
    ct: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Error> {
    let plain_len = ct.len().checked_sub(TAG_SIZE).ok_or(Error::InvalidData)?;
    let (body, tag) = ct.split_at(plain_len);
    let tag: [u8; TAG_SIZE] = tag.try_into().map_err(|_| Error::InvalidData)?;
    let mut plain = Zeroizing::new(body.to_vec());
    decrypt_detached(
        recipient_priv,
        sender_pub,
        eph_pub,
        nonce,
        aad,
        &mut plain,
        &tag,
    )?;
    Ok(plain)
}

/// The safety code of two keys, the same on both sides (order-independent): SHA-256 over the two public keys
/// sorted. Friends compare it to know nobody (not even the server) swapped a key.
pub fn fingerprint(a_pub: &PublicKey, b_pub: &PublicKey) -> [u8; FINGERPRINT_SIZE] {
    let (first, second) = if a_pub <= b_pub {
        (a_pub, b_pub)
    } else {
        (b_pub, a_pub)
    };
    let mut h = Sha256::new();
    h.update(first);
    h.update(second);
    h.finalize().into()
}

/// Ed25519 signature check (RFC 8032, the plain variant without prehash or context), as OpenSSL's
/// EVP_DigestVerify with an ED25519 key does it. Wrong lengths or an undecodable key are simply "not valid".
pub fn ed25519_verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let Ok(public_key) = <&[u8; ED25519_PUBLIC_KEY_SIZE]>::try_from(public_key) else {
        return false;
    };
    let Ok(signature) = <&[u8; ED25519_SIGNATURE_SIZE]>::try_from(signature) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    key.verify(message, &Signature::from_bytes(signature))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Zeroizing<PrivateKey>, PublicKey) {
        keygen().unwrap()
    }

    #[test]
    fn rfc7748_vector() {
        // RFC 7748 section 6.1
        let a = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let a_pub = hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let b_pub = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let shared = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
        assert_eq!(public_key(&a), a_pub);
        let mut out = [0u8; 32];
        dh(&a, &b_pub, &mut out).unwrap();
        assert_eq!(out, shared);
    }

    #[test]
    fn roundtrip_and_tamper() {
        let (s, s_pub) = pair();
        let (r, r_pub) = pair();
        let aad = b"alice|bob|42";
        for len in [0usize, 1, 15, 16, 17, 1000] {
            let plain: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let m = encrypt(&s, &r_pub, aad, &plain).unwrap();
            assert_eq!(m.ct.len(), len + TAG_SIZE);
            let p = decrypt(&r, &s_pub, &m.eph_pub, &m.nonce, aad, &m.ct).unwrap();
            assert_eq!(&p[..], &plain[..]);
            // wrong aad, wrong sender, flipped bits
            assert_eq!(
                decrypt(&r, &r_pub, &m.eph_pub, &m.nonce, aad, &m.ct),
                Err(Error::InvalidMac)
            );
            assert_eq!(
                decrypt(&r, &s_pub, &m.eph_pub, &m.nonce, b"x", &m.ct),
                Err(Error::InvalidMac)
            );
            for i in 0..m.ct.len() {
                let mut ct = m.ct.clone();
                ct[i] ^= 0x80;
                assert_eq!(
                    decrypt(&r, &s_pub, &m.eph_pub, &m.nonce, aad, &ct),
                    Err(Error::InvalidMac)
                );
            }
            let mut nonce = m.nonce;
            nonce[0] ^= 1;
            assert_eq!(
                decrypt(&r, &s_pub, &m.eph_pub, &nonce, aad, &m.ct),
                Err(Error::InvalidMac)
            );
        }
        assert_eq!(
            decrypt(&r, &s_pub, &s_pub, &[0; 12], b"", &[0; 15]),
            Err(Error::InvalidData)
        );
    }

    #[test]
    fn low_order_key_refused() {
        let (s, _) = pair();
        let mut buf = [1u8; 4];
        assert_eq!(
            encrypt_detached(&s, &[0; 32], b"", &mut buf),
            Err(Error::Unknown)
        );
    }

    #[test]
    fn decrypt_failure_wipes_output() {
        let (s, s_pub) = pair();
        let (r, r_pub) = pair();
        let mut buf = *b"secret";
        let h = encrypt_detached(&s, &r_pub, b"", &mut buf).unwrap();
        let mut bad = h.tag;
        bad[3] ^= 1;
        assert!(decrypt_detached(&r, &s_pub, &h.eph_pub, &h.nonce, b"", &mut buf, &bad).is_err());
        assert_eq!(buf, [0u8; 6]);
    }

    #[test]
    fn fingerprint_is_symmetric() {
        let (_, a) = pair();
        let (_, b) = pair();
        assert_eq!(fingerprint(&a, &b), fingerprint(&b, &a));
        assert_ne!(fingerprint(&a, &b), fingerprint(&a, &a));
    }

    #[test]
    fn ed25519_rfc8032_vectors() {
        // RFC 8032 section 7.1, tests 1 and 2
        let pk = hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let sig = hex64(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        assert!(ed25519_verify(&pk, b"", &sig));
        assert!(!ed25519_verify(&pk, b"x", &sig));
        let pk2 = hex("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        let sig2 = hex64(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        );
        assert!(ed25519_verify(&pk2, &[0x72], &sig2));
        let mut bad = sig2;
        bad[10] ^= 1;
        assert!(!ed25519_verify(&pk2, &[0x72], &bad));
        assert!(!ed25519_verify(&pk2[..31], &[0x72], &sig2));
        assert!(!ed25519_verify(&pk2, &[0x72], &sig2[..63]));
    }

    fn hex(s: &str) -> [u8; 32] {
        let v = hexv(s);
        v.try_into().unwrap()
    }

    fn hex64(s: &str) -> [u8; 64] {
        hexv(s).try_into().unwrap()
    }

    fn hexv(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
