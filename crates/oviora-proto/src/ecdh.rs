//! secp256k1 ECDH key agreement and HMAC-SHA256 public-key authentication matching `ecdh.c`.
//!
//! Note: the PS4/PS5 Remote Play protocol uses **secp256k1** (`NID_secp256k1` /
//! `MBEDTLS_ECP_DP_SECP256K1`), implemented here in pure Rust via `k256`.

use crate::rpcrypt::gkcrypt::{ECDH_SECRET_SIZE, HANDSHAKE_KEY_SIZE};
use crate::types::{ProtoError, random_bytes};
use hmac::{Hmac, KeyInit, Mac};
use k256::elliptic_curve::sec1::ToSec1Point;
use k256::{PublicKey, SecretKey};
use sha2::Sha256;
use zeroize::Zeroize;

/// Size of an uncompressed secp256k1 SEC1 public key (`0x04 || X(32) || Y(32)`).
pub const ECDH_PUBLIC_KEY_SIZE: usize = 65;

/// Size of the HMAC-SHA256 signature over the serialized public key.
pub const ECDH_SIGNATURE_SIZE: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// Ephemeral secp256k1 ECDH key pair for a Remote Play stream session.
///
/// The underlying `k256::SecretKey` is automatically zeroized on drop.
pub struct Ecdh {
    secret_key: SecretKey,
}

impl Ecdh {
    /// Generates a fresh random secp256k1 key pair using the OS cryptographic RNG.
    pub fn generate() -> Result<Self, ProtoError> {
        loop {
            let mut raw = random_bytes::<32>()?;
            let parsed = SecretKey::from_bytes((&raw).into());
            raw.zeroize();
            if let Ok(secret_key) = parsed {
                return Ok(Self { secret_key });
            }
        }
    }

    /// Constructs an `Ecdh` instance from a big-endian private scalar (1..=32 bytes, left-padded
    /// with zeros just like OpenSSL `BN_bin2bn`).
    pub fn from_private_key(private_key: &[u8]) -> Result<Self, ProtoError> {
        if private_key.is_empty() || private_key.len() > 32 {
            return Err(ProtoError::InvalidData);
        }
        let mut padded = [0u8; 32];
        padded[32 - private_key.len()..].copy_from_slice(private_key);
        let res = SecretKey::from_bytes((&padded).into()).map_err(|_| ProtoError::InvalidData);
        padded.zeroize();
        Ok(Self { secret_key: res? })
    }

    /// Constructs an `Ecdh` instance from explicit private and public key bytes, mirroring
    /// `chiaki_ecdh_set_local_key` while additionally verifying that `public_key` matches
    /// `private_key` on secp256k1.
    pub fn from_private_and_public_key(
        private_key: &[u8],
        public_key: &[u8],
    ) -> Result<Self, ProtoError> {
        let ecdh = Self::from_private_key(private_key)?;
        let expected = PublicKey::from_sec1_bytes(public_key).map_err(|_| ProtoError::InvalidData)?;
        if ecdh.secret_key.public_key() != expected {
            return Err(ProtoError::InvalidData);
        }
        Ok(ecdh)
    }

    /// Returns the 65-byte uncompressed SEC1 encoding (`0x04 || X || Y`) of the local public key.
    pub fn local_public_key_uncompressed(&self) -> [u8; ECDH_PUBLIC_KEY_SIZE] {
        let encoded = self.secret_key.public_key().to_sec1_point(false);
        let mut out = [0u8; ECDH_PUBLIC_KEY_SIZE];
        out.copy_from_slice(encoded.as_bytes());
        out
    }

    /// Computes `HMAC-SHA256(handshake_key, pub_key)` matching `chiaki_ecdh_get_local_pub_key`.
    pub fn sign_public_key(
        pub_key: &[u8],
        handshake_key: &[u8; HANDSHAKE_KEY_SIZE],
    ) -> [u8; ECDH_SIGNATURE_SIZE] {
        let mut mac = HmacSha256::new_from_slice(handshake_key)
            .expect("HMAC-SHA256 accepts 16-byte handshake keys");
        mac.update(pub_key);
        let tag = mac.finalize().into_bytes();
        let mut out = [0u8; ECDH_SIGNATURE_SIZE];
        out.copy_from_slice(&tag);
        out
    }

    /// Returns `(uncompressed_public_key, hmac_sha256_signature)` matching
    /// `chiaki_ecdh_get_local_pub_key`.
    pub fn local_public_key_and_sig(
        &self,
        handshake_key: &[u8; HANDSHAKE_KEY_SIZE],
    ) -> ([u8; ECDH_PUBLIC_KEY_SIZE], [u8; ECDH_SIGNATURE_SIZE]) {
        let pub_key = self.local_public_key_uncompressed();
        let sig = Self::sign_public_key(&pub_key, handshake_key);
        (pub_key, sig)
    }

    /// Verifies `HMAC-SHA256(handshake_key, remote_key) == remote_sig` in constant time.
    pub fn verify_remote_signature(
        remote_key: &[u8],
        handshake_key: &[u8; HANDSHAKE_KEY_SIZE],
        remote_sig: &[u8],
    ) -> Result<(), ProtoError> {
        let mut mac = HmacSha256::new_from_slice(handshake_key)
            .expect("HMAC-SHA256 accepts 16-byte handshake keys");
        mac.update(remote_key);
        mac.verify_slice(remote_sig)
            .map_err(|_| ProtoError::InvalidSignature)
    }

    /// Derives the 32-byte raw ECDH shared secret (X coordinate) from `remote_key` (uncompressed
    /// 65-byte or compressed 33-byte SEC1 point), matching `chiaki_ecdh_derive_secret`.
    ///
    /// Note: `ecdh.c` does not check `remote_sig` inside `chiaki_ecdh_derive_secret`; use
    /// [`Self::derive_secret_verified`] when you also want to verify the peer's HMAC signature.
    pub fn derive_secret(&self, remote_key: &[u8]) -> Result<[u8; ECDH_SECRET_SIZE], ProtoError> {
        let remote_pk =
            PublicKey::from_sec1_bytes(remote_key).map_err(|_| ProtoError::InvalidData)?;
        let shared =
            k256::ecdh::diffie_hellman(self.secret_key.to_nonzero_scalar(), remote_pk.as_affine());
        let mut out = [0u8; ECDH_SECRET_SIZE];
        out.copy_from_slice(shared.raw_secret_bytes().as_slice());
        Ok(out)
    }

    /// Verifies `remote_sig` under `handshake_key` and derives the 32-byte ECDH shared secret.
    pub fn derive_secret_verified(
        &self,
        remote_key: &[u8],
        handshake_key: &[u8; HANDSHAKE_KEY_SIZE],
        remote_sig: &[u8],
    ) -> Result<[u8; ECDH_SECRET_SIZE], ProtoError> {
        Self::verify_remote_signature(remote_key, handshake_key, remote_sig)?;
        self.derive_secret(remote_key)
    }
}

impl core::fmt::Debug for Ecdh {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Ecdh")
            .field("secret_key", &"[REDACTED]")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_key_agreement_and_signature() {
        let handshake_key = [0x42u8; HANDSHAKE_KEY_SIZE];
        let alice = Ecdh::generate().unwrap();
        let bob = Ecdh::generate().unwrap();

        let (alice_pub, alice_sig) = alice.local_public_key_and_sig(&handshake_key);
        let (bob_pub, bob_sig) = bob.local_public_key_and_sig(&handshake_key);

        assert_eq!(alice_pub[0], 0x04);
        assert_eq!(bob_pub[0], 0x04);

        let secret_a = alice
            .derive_secret_verified(&bob_pub, &handshake_key, &bob_sig)
            .unwrap();
        let secret_b = bob
            .derive_secret_verified(&alice_pub, &handshake_key, &alice_sig)
            .unwrap();
        assert_eq!(secret_a, secret_b);

        let mut bad_sig = bob_sig;
        bad_sig[0] ^= 0xff;
        assert_eq!(
            alice.derive_secret_verified(&bob_pub, &handshake_key, &bad_sig),
            Err(ProtoError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_invalid_keys() {
        assert_eq!(Ecdh::from_private_key(&[]).unwrap_err(), ProtoError::InvalidData);
        assert_eq!(
            Ecdh::from_private_key(&[0u8; 32]).unwrap_err(),
            ProtoError::InvalidData
        );
        let ecdh = Ecdh::from_private_key(&[1u8]).unwrap();
        assert_eq!(
            ecdh.derive_secret(&[0x04; 65]).unwrap_err(),
            ProtoError::InvalidData
        );
    }
}
