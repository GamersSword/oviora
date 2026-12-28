//! PS4/PS5 Remote Play session and registration cryptography (`rpcrypt`) plus stream
//! encryption and GMAC helpers (`gkcrypt`).
//!
//! PS4 (<10.0), PS4 (>=10.0), and PS5 key derivation branches are kept explicitly separate
//! while matching the reference protocol bit-for-bit.

pub mod gkcrypt;
mod tables;

use aes::Aes128;
use cipher::{BlockCipherEncrypt, KeyInit};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::types::{ProtoError, Target};

/// Key and IV size in bytes for `rpcrypt` (AES-128).
pub const RPCRYPT_KEY_SIZE: usize = 0x10;

/// Number of key offset slots in `KEYS_0` / `KEYS_1`.
pub const RPCRYPT_KEY_OFFSET_COUNT: usize = 0x20;

/// Stride in bytes between rows in `KEYS_A` / `KEYS_B`.
const KEYS_AB_ROW_STRIDE: usize = 0x70;

type HmacSha256 = Hmac<Sha256>;

/// Holds the derived AES-128 key (`bright`) and IV seed (`ambassador`) for a session or
/// registration exchange.
///
/// Key material is zeroized automatically on drop.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct RpCrypt {
    #[zeroize(skip)]
    target: Target,
    bright: [u8; RPCRYPT_KEY_SIZE],
    ambassador: [u8; RPCRYPT_KEY_SIZE],
}

impl core::fmt::Debug for RpCrypt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RpCrypt")
            .field("target", &self.target)
            .field("bright", &"[REDACTED]")
            .field("ambassador", &"[REDACTED]")
            .finish()
    }
}

impl RpCrypt {
    /// Constructs an `RpCrypt` directly from target, `bright` (AES key), and `ambassador` (IV seed).
    pub const fn from_raw(
        target: Target,
        bright: [u8; RPCRYPT_KEY_SIZE],
        ambassador: [u8; RPCRYPT_KEY_SIZE],
    ) -> Self {
        Self {
            target,
            bright,
            ambassador,
        }
    }

    /// Initializes `RpCrypt` for session authentication from the server `nonce` and paired `morning` key.
    pub fn init_auth(
        target: Target,
        nonce: &[u8; RPCRYPT_KEY_SIZE],
        morning: &[u8; RPCRYPT_KEY_SIZE],
    ) -> Result<Self, ProtoError> {
        let (bright, ambassador) = bright_ambassador(target, nonce, morning)?;
        Ok(Self {
            target,
            bright,
            ambassador,
        })
    }

    /// Initializes `RpCrypt` for legacy PS4 (<10.0) PIN registration.
    pub fn init_regist_ps4_pre10(ambassador: &[u8; RPCRYPT_KEY_SIZE], pin: u32) -> Self {
        let mut bright = tables::ps4::REGIST_AES_KEY_PRE10;
        let pin_be = pin.to_be_bytes();
        bright[0] ^= pin_be[0];
        bright[1] ^= pin_be[1];
        bright[2] ^= pin_be[2];
        bright[3] ^= pin_be[3];
        Self {
            // Representative target matching `chiaki_rpcrypt_init_regist_ps4_pre10`.
            target: Target::Ps4_9,
            bright,
            ambassador: *ambassador,
        }
    }

    /// Initializes `RpCrypt` for PS4 (>=10.0) or PS5 local PIN registration.
    pub fn init_regist(
        target: Target,
        ambassador: &[u8; RPCRYPT_KEY_SIZE],
        key_0_off: usize,
        pin: u32,
    ) -> Result<Self, ProtoError> {
        if target < Target::Ps4_10 {
            return Err(ProtoError::UnsupportedTarget(target));
        }
        if key_0_off >= RPCRYPT_KEY_OFFSET_COUNT {
            return Err(ProtoError::InvalidKeyOffset(key_0_off));
        }

        let keys_0 = if target.is_ps5() {
            &tables::ps5::KEYS_0
        } else {
            &tables::ps4::KEYS_0
        };

        let mut bright = [0u8; RPCRYPT_KEY_SIZE];
        for (i, slot) in bright.iter_mut().enumerate() {
            *slot = keys_0[i * RPCRYPT_KEY_OFFSET_COUNT + key_0_off];
        }
        let pin_be = pin.to_be_bytes();
        bright[0x0c] ^= pin_be[0];
        bright[0x0d] ^= pin_be[1];
        bright[0x0e] ^= pin_be[2];
        bright[0x0f] ^= pin_be[3];

        Ok(Self {
            target,
            bright,
            ambassador: *ambassador,
        })
    }

    /// Initializes `RpCrypt` for PS4 (>=10.0) or PS5 PSN remote registration.
    pub fn init_regist_psn(
        target: Target,
        ambassador: &[u8; RPCRYPT_KEY_SIZE],
        key_0_off: usize,
        custom_data1: &[u8; RPCRYPT_KEY_SIZE],
        data1: &[u8; RPCRYPT_KEY_SIZE],
        data2: &[u8; RPCRYPT_KEY_SIZE],
    ) -> Result<Self, ProtoError> {
        if target < Target::Ps4_10 {
            return Err(ProtoError::UnsupportedTarget(target));
        }
        if key_0_off >= RPCRYPT_KEY_OFFSET_COUNT {
            return Err(ProtoError::InvalidKeyOffset(key_0_off));
        }

        // Encrypt `custom_data1` with key=`data1` and ambassador=`data2` at counter 0.
        let custom_crypt = Self::from_raw(target, *data1, *data2);
        let mut encrypted_custom_data1 = *custom_data1;
        custom_crypt.encrypt_in_place(0, &mut encrypted_custom_data1);

        let keys_0 = if target.is_ps5() {
            &tables::ps5::KEYS_0
        } else {
            &tables::ps4::KEYS_0
        };

        let mut bright = [0u8; RPCRYPT_KEY_SIZE];
        for (i, slot) in bright.iter_mut().enumerate() {
            *slot = keys_0[i * RPCRYPT_KEY_OFFSET_COUNT + key_0_off] ^ encrypted_custom_data1[i];
        }
        encrypted_custom_data1.zeroize();

        Ok(Self {
            target,
            bright,
            ambassador: *ambassador,
        })
    }

    /// Returns the console target associated with this cipher context.
    #[inline]
    pub const fn target(&self) -> Target {
        self.target
    }

    /// Returns the derived 16-byte AES-128 key (`bright`).
    #[inline]
    pub const fn bright(&self) -> &[u8; RPCRYPT_KEY_SIZE] {
        &self.bright
    }

    /// Returns the 16-byte IV seed (`ambassador`).
    #[inline]
    pub const fn ambassador(&self) -> &[u8; RPCRYPT_KEY_SIZE] {
        &self.ambassador
    }

    /// Selects the HMAC-SHA256 key for IV generation (matches `rpcrypt_hmac_key`).
    const fn hmac_key(&self) -> &'static [u8; RPCRYPT_KEY_SIZE] {
        match self.target {
            Target::Ps5_1 => &tables::ps5::HMAC_KEY,
            Target::Ps4_8 | Target::Ps4_9 => &tables::ps4::HMAC_KEY_PRE10,
            Target::Ps4_10 | Target::Ps4Unknown | Target::Ps5Unknown => &tables::ps4::HMAC_KEY,
        }
    }

    /// Derives the 16-byte AES-CFB IV for `counter` using `HMAC-SHA256(hmac_key, ambassador || counter_be)[..16]`.
    pub fn generate_iv(&self, counter: u64) -> [u8; RPCRYPT_KEY_SIZE] {
        let mut msg = [0u8; RPCRYPT_KEY_SIZE + 8];
        msg[..RPCRYPT_KEY_SIZE].copy_from_slice(&self.ambassador);
        msg[RPCRYPT_KEY_SIZE..].copy_from_slice(&counter.to_be_bytes());

        let mut mac = HmacSha256::new_from_slice(self.hmac_key())
            .expect("HMAC-SHA256 accepts 16-byte key");
        mac.update(&msg);
        let digest = mac.finalize().into_bytes();

        let mut iv = [0u8; RPCRYPT_KEY_SIZE];
        iv.copy_from_slice(&digest[..RPCRYPT_KEY_SIZE]);
        iv
    }

    /// Encrypts `buf` in place using AES-128-CFB128 with `key = bright` and `iv = generate_iv(counter)`.
    pub fn encrypt_in_place(&self, counter: u64, buf: &mut [u8]) {
        let iv = self.generate_iv(counter);
        aes128_cfb128_encrypt(&self.bright, &iv, buf);
    }

    /// Decrypts `buf` in place using AES-128-CFB128 with `key = bright` and `iv = generate_iv(counter)`.
    pub fn decrypt_in_place(&self, counter: u64, buf: &mut [u8]) {
        let iv = self.generate_iv(counter);
        aes128_cfb128_decrypt(&self.bright, &iv, buf);
    }

    /// Returns the encrypted copy of `input` at `counter`.
    pub fn encrypt(&self, counter: u64, input: &[u8]) -> Vec<u8> {
        let mut out = input.to_vec();
        self.encrypt_in_place(counter, &mut out);
        out
    }

    /// Returns the decrypted copy of `input` at `counter`.
    pub fn decrypt(&self, counter: u64, input: &[u8]) -> Vec<u8> {
        let mut out = input.to_vec();
        self.decrypt_in_place(counter, &mut out);
        out
    }
}

/// Derives `(bright, ambassador)` from `(nonce, morning)` for legacy PS4 (<10.0).
pub fn bright_ambassador_ps4_pre10(
    nonce: &[u8; RPCRYPT_KEY_SIZE],
    morning: &[u8; RPCRYPT_KEY_SIZE],
) -> ([u8; RPCRYPT_KEY_SIZE], [u8; RPCRYPT_KEY_SIZE]) {
    let mut ambassador = [0u8; RPCRYPT_KEY_SIZE];
    let mut bright = [0u8; RPCRYPT_KEY_SIZE];

    for i in 0..RPCRYPT_KEY_SIZE {
        ambassador[i] = nonce[i]
            .wrapping_sub(i as u8)
            .wrapping_sub(0x27)
            ^ tables::ps4::ECHO_A[i];
    }

    for i in 0..RPCRYPT_KEY_SIZE {
        bright[i] = morning[i]
            .wrapping_sub(i as u8)
            .wrapping_add(0x34)
            ^ tables::ps4::ECHO_B[i]
            ^ nonce[i];
    }

    (bright, ambassador)
}

/// Derives `(bright, ambassador)` from `(nonce, morning)` for PS4 (>=10.0).
pub fn bright_ambassador_ps4(
    nonce: &[u8; RPCRYPT_KEY_SIZE],
    morning: &[u8; RPCRYPT_KEY_SIZE],
) -> ([u8; RPCRYPT_KEY_SIZE], [u8; RPCRYPT_KEY_SIZE]) {
    let row_a = usize::from(nonce[0] >> 3) * KEYS_AB_ROW_STRIDE;
    let key_a = &tables::ps4::KEYS_A[row_a..row_a + RPCRYPT_KEY_SIZE];
    let mut ambassador = [0u8; RPCRYPT_KEY_SIZE];
    for i in 0..RPCRYPT_KEY_SIZE {
        ambassador[i] = nonce[i].wrapping_add(0x36).wrapping_add(i as u8) ^ key_a[i];
    }

    let row_b = usize::from(nonce[7] >> 3) * KEYS_AB_ROW_STRIDE;
    let key_b = &tables::ps4::KEYS_B[row_b..row_b + RPCRYPT_KEY_SIZE];
    let mut bright = [0u8; RPCRYPT_KEY_SIZE];
    for i in 0..RPCRYPT_KEY_SIZE {
        bright[i] = (key_b[i] ^ morning[i])
            .wrapping_add(0x21)
            .wrapping_add(i as u8)
            ^ nonce[i];
    }

    (bright, ambassador)
}

/// Derives `(bright, ambassador)` from `(nonce, morning)` for PS5.
pub fn bright_ambassador_ps5(
    nonce: &[u8; RPCRYPT_KEY_SIZE],
    morning: &[u8; RPCRYPT_KEY_SIZE],
) -> ([u8; RPCRYPT_KEY_SIZE], [u8; RPCRYPT_KEY_SIZE]) {
    let row_a = usize::from(nonce[0] >> 3) * KEYS_AB_ROW_STRIDE;
    let key_a = &tables::ps5::KEYS_A[row_a..row_a + RPCRYPT_KEY_SIZE];
    let mut ambassador = [0u8; RPCRYPT_KEY_SIZE];
    for i in 0..RPCRYPT_KEY_SIZE {
        ambassador[i] = nonce[i].wrapping_sub(0x2d).wrapping_sub(i as u8) ^ key_a[i];
    }

    let row_b = usize::from(nonce[7] >> 3) * KEYS_AB_ROW_STRIDE;
    let key_b = &tables::ps5::KEYS_B[row_b..row_b + RPCRYPT_KEY_SIZE];
    let mut bright = [0u8; RPCRYPT_KEY_SIZE];
    for i in 0..RPCRYPT_KEY_SIZE {
        bright[i] = morning[i]
            .wrapping_add(0x18)
            .wrapping_add(i as u8)
            ^ nonce[i]
            ^ key_b[i];
    }

    (bright, ambassador)
}

/// Dispatches `(bright, ambassador)` derivation according to `target`.
pub fn bright_ambassador(
    target: Target,
    nonce: &[u8; RPCRYPT_KEY_SIZE],
    morning: &[u8; RPCRYPT_KEY_SIZE],
) -> Result<([u8; RPCRYPT_KEY_SIZE], [u8; RPCRYPT_KEY_SIZE]), ProtoError> {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => Ok(bright_ambassador_ps4_pre10(nonce, morning)),
        Target::Ps4_10 => Ok(bright_ambassador_ps4(nonce, morning)),
        Target::Ps5Unknown | Target::Ps5_1 => Ok(bright_ambassador_ps5(nonce, morning)),
        Target::Ps4Unknown => Err(ProtoError::UnsupportedTarget(target)),
    }
}

/// Computes `aeropause` from `ambassador` for legacy PS4 (<10.0) registration.
pub fn aeropause_ps4_pre10(ambassador: &[u8; RPCRYPT_KEY_SIZE]) -> [u8; RPCRYPT_KEY_SIZE] {
    let mut out = [0u8; RPCRYPT_KEY_SIZE];
    for i in 0..RPCRYPT_KEY_SIZE {
        out[i] = ambassador[i]
            .wrapping_sub(i as u8)
            .wrapping_sub(0x29)
            ^ tables::ps4::ECHO_B[i];
    }
    out
}

/// Computes `aeropause` from `ambassador` for PS4 (>=10.0) or PS5 local registration.
pub fn aeropause(
    target: Target,
    key_1_off: usize,
    ambassador: &[u8; RPCRYPT_KEY_SIZE],
) -> Result<[u8; RPCRYPT_KEY_SIZE], ProtoError> {
    if target < Target::Ps4_10 {
        return Err(ProtoError::UnsupportedTarget(target));
    }
    if key_1_off >= RPCRYPT_KEY_OFFSET_COUNT {
        return Err(ProtoError::InvalidKeyOffset(key_1_off));
    }

    let (keys_1, offset): (&[u8; 512], u8) = if target.is_ps5() {
        (&tables::ps5::KEYS_1, 0u8.wrapping_sub(0x2d))
    } else {
        (&tables::ps4::KEYS_1, 0x29)
    };

    let mut out = [0u8; RPCRYPT_KEY_SIZE];
    for (i, slot) in out.iter_mut().enumerate() {
        let k = keys_1[i * RPCRYPT_KEY_OFFSET_COUNT + key_1_off];
        *slot = (ambassador[i] ^ k).wrapping_add(offset).wrapping_add(i as u8);
    }
    Ok(out)
}

/// Computes `aeropause` from `ambassador` for PS4 (>=10.0) or PS5 PSN remote registration.
pub fn aeropause_psn(
    target: Target,
    key_1_off: usize,
    ambassador: &[u8; RPCRYPT_KEY_SIZE],
) -> Result<[u8; RPCRYPT_KEY_SIZE], ProtoError> {
    if target < Target::Ps4_10 {
        return Err(ProtoError::UnsupportedTarget(target));
    }
    if key_1_off >= RPCRYPT_KEY_OFFSET_COUNT {
        return Err(ProtoError::InvalidKeyOffset(key_1_off));
    }

    let (keys_1, offset): (&[u8; 512], u8) = if target.is_ps5() {
        (&tables::ps5::KEYS_1, 0x2b)
    } else {
        (&tables::ps4::KEYS_1, 0u8.wrapping_sub(0x29))
    };

    let mut out = [0u8; RPCRYPT_KEY_SIZE];
    for (i, slot) in out.iter_mut().enumerate() {
        let k = keys_1[i * RPCRYPT_KEY_OFFSET_COUNT + key_1_off];
        *slot = ambassador[i].wrapping_sub(i as u8).wrapping_add(offset) ^ k;
    }
    Ok(out)
}

/// Recovers `ambassador` from `aeropause` (inverse of [`aeropause_psn`]).
pub fn ambassador_from_aeropause(
    target: Target,
    key_1_off: usize,
    aeropause_bytes: &[u8; RPCRYPT_KEY_SIZE],
) -> Result<[u8; RPCRYPT_KEY_SIZE], ProtoError> {
    if target < Target::Ps4_10 {
        return Err(ProtoError::UnsupportedTarget(target));
    }
    if key_1_off >= RPCRYPT_KEY_OFFSET_COUNT {
        return Err(ProtoError::InvalidKeyOffset(key_1_off));
    }

    let (keys_1, offset): (&[u8; 512], u8) = if target.is_ps5() {
        (&tables::ps5::KEYS_1, 0x2b)
    } else {
        (&tables::ps4::KEYS_1, 0u8.wrapping_sub(0x29))
    };

    let mut out = [0u8; RPCRYPT_KEY_SIZE];
    for (i, slot) in out.iter_mut().enumerate() {
        let k = keys_1[i * RPCRYPT_KEY_OFFSET_COUNT + key_1_off];
        *slot = (aeropause_bytes[i] ^ k)
            .wrapping_add(i as u8)
            .wrapping_sub(offset);
    }
    Ok(out)
}

/// NIST SP 800-38A AES-128-CFB128 encryption (in place), matching OpenSSL `EVP_aes_128_cfb128`.
fn aes128_cfb128_encrypt(key: &[u8; 16], iv: &[u8; 16], buf: &mut [u8]) {
    let cipher = Aes128::new(key.into());
    let mut feedback = *iv;

    for chunk in buf.chunks_mut(16) {
        let mut ks = aes::Block::from(feedback);
        cipher.encrypt_block(&mut ks);
        for (i, byte) in chunk.iter_mut().enumerate() {
            let c = *byte ^ ks[i];
            *byte = c;
            feedback[i] = c;
        }
    }
}

/// NIST SP 800-38A AES-128-CFB128 decryption (in place), matching OpenSSL `EVP_aes_128_cfb128`.
fn aes128_cfb128_decrypt(key: &[u8; 16], iv: &[u8; 16], buf: &mut [u8]) {
    let cipher = Aes128::new(key.into());
    let mut feedback = *iv;

    for chunk in buf.chunks_mut(16) {
        let mut ks = aes::Block::from(feedback);
        cipher.encrypt_block(&mut ks);
        for (i, byte) in chunk.iter_mut().enumerate() {
            let c = *byte;
            *byte = c ^ ks[i];
            feedback[i] = c;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aeropause_psn_roundtrip_ps4_and_ps5() {
        let amb = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        for target in [Target::Ps4_10, Target::Ps5_1] {
            for off in 0..RPCRYPT_KEY_OFFSET_COUNT {
                let ap = aeropause_psn(target, off, &amb).unwrap();
                let back = ambassador_from_aeropause(target, off, &ap).unwrap();
                assert_eq!(back, amb);
            }
        }
    }

    #[test]
    fn cfb128_encrypt_decrypt_roundtrip_various_lengths() {
        let crypt = RpCrypt::init_auth(
            Target::Ps5_1,
            &[0x11; 16],
            &[0x22; 16],
        )
        .unwrap();
        for len in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 255] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
            let ct = crypt.encrypt(42, &plain);
            let pt = crypt.decrypt(42, &ct);
            assert_eq!(pt, plain);
            if len > 0 {
                assert_ne!(ct, plain);
            }
        }
    }
}
