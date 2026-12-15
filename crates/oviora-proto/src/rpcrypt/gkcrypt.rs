//! Stream cipher (AES-128 little-endian CTR) and GMAC authentication helpers (`gkcrypt`).
//!
//! Pure synchronous implementation without background threads or mutexes, bit-compatible with
//! `gkcrypt.c` (OpenSSL `EVP_aes_128_ecb` key stream + 16-byte-IV `EVP_aes_128_gcm` 4-byte GMAC).

use aes::Aes128;
use cipher::{BlockCipherEncrypt, KeyInit};
use ghash::GHash;
use ghash::universal_hash::UniversalHash;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::types::{ProtoError, seq_num_32_gt, seq_num_32_lt};

/// Block and key size in bytes for `GkCrypt`.
pub const GKCRYPT_BLOCK_SIZE: usize = 0x10;

/// Handshake key size in bytes.
pub const HANDSHAKE_KEY_SIZE: usize = 0x10;

/// ECDH shared secret size in bytes.
pub const ECDH_SECRET_SIZE: usize = 32;

/// Truncated GMAC tag length in bytes.
pub const GKCRYPT_GMAC_SIZE: usize = 4;

/// Key-position interval at which the GMAC key rotates.
pub const GMAC_KEY_REFRESH_KEY_POS: u64 = 45_000;

/// IV counter stride per GMAC key rotation.
pub const GMAC_KEY_REFRESH_IV_OFFSET: u64 = 44_910;

type HmacSha256 = Hmac<Sha256>;

/// Stateless/stateful AES-128-CTR + GMAC context for a Takion stream channel.
///
/// All derived key material is scrubbed on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct GkCrypt {
    #[zeroize(skip)]
    index: u8,
    iv: [u8; GKCRYPT_BLOCK_SIZE],
    key_base: [u8; GKCRYPT_BLOCK_SIZE],
    key_gmac_base: [u8; GKCRYPT_BLOCK_SIZE],
    key_gmac_current: [u8; GKCRYPT_BLOCK_SIZE],
    #[zeroize(skip)]
    key_gmac_index_current: u64,
}

impl core::fmt::Debug for GkCrypt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GkCrypt")
            .field("index", &self.index)
            .field("key_gmac_index_current", &self.key_gmac_index_current)
            .finish_non_exhaustive()
    }
}

impl GkCrypt {
    /// Derives base key, base IV, and initial GMAC key from `index`, `handshake_key`, and `ecdh_secret`.
    pub fn new(
        index: u8,
        handshake_key: &[u8; HANDSHAKE_KEY_SIZE],
        ecdh_secret: &[u8; ECDH_SECRET_SIZE],
    ) -> Self {
        let mut data = [0u8; 3 + HANDSHAKE_KEY_SIZE + 2];
        data[0] = 1;
        data[1] = index;
        data[2] = 0;
        data[3..3 + HANDSHAKE_KEY_SIZE].copy_from_slice(handshake_key);
        data[3 + HANDSHAKE_KEY_SIZE] = 1;
        data[3 + HANDSHAKE_KEY_SIZE + 1] = 0;

        let mut mac =
            HmacSha256::new_from_slice(ecdh_secret).expect("HMAC-SHA256 accepts 32-byte key");
        mac.update(&data);
        let hmac_out = mac.finalize().into_bytes();

        let mut key_base = [0u8; GKCRYPT_BLOCK_SIZE];
        let mut iv = [0u8; GKCRYPT_BLOCK_SIZE];
        key_base.copy_from_slice(&hmac_out[..GKCRYPT_BLOCK_SIZE]);
        iv.copy_from_slice(&hmac_out[GKCRYPT_BLOCK_SIZE..]);

        let key_gmac_base = gen_gmac_key(0, &key_base, &iv);
        Self {
            index,
            iv,
            key_base,
            key_gmac_base,
            key_gmac_current: key_gmac_base,
            key_gmac_index_current: 0,
        }
    }

    #[inline]
    pub const fn index(&self) -> u8 {
        self.index
    }

    #[inline]
    pub const fn iv(&self) -> &[u8; GKCRYPT_BLOCK_SIZE] {
        &self.iv
    }

    #[inline]
    pub const fn key_base(&self) -> &[u8; GKCRYPT_BLOCK_SIZE] {
        &self.key_base
    }

    #[inline]
    pub const fn key_gmac_base(&self) -> &[u8; GKCRYPT_BLOCK_SIZE] {
        &self.key_gmac_base
    }

    /// Generates raw key-stream blocks into `out` starting at 16-byte-aligned `key_pos`.
    pub fn gen_key_stream(&self, key_pos: u64, out: &mut [u8]) -> Result<(), ProtoError> {
        if !key_pos.is_multiple_of(GKCRYPT_BLOCK_SIZE as u64)
            || !out.len().is_multiple_of(GKCRYPT_BLOCK_SIZE)
        {
            return Err(ProtoError::InvalidData);
        }

        let cipher = Aes128::new((&self.key_base).into());
        let mut counter_offset = key_pos / (GKCRYPT_BLOCK_SIZE as u64);

        for chunk in out.as_chunks_mut::<GKCRYPT_BLOCK_SIZE>().0 {
            let ctr = counter_add(&self.iv, counter_offset);
            counter_offset = counter_offset.wrapping_add(1);
            let mut block = aes::Block::from(ctr);
            cipher.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
        Ok(())
    }

    /// XORs `buf` in place with the key stream at arbitrary byte offset `key_pos`.
    pub fn decrypt_in_place(&self, key_pos: u64, buf: &mut [u8]) {
        if buf.is_empty() {
            return;
        }
        let padding_pre = (key_pos % (GKCRYPT_BLOCK_SIZE as u64)) as usize;
        let cipher = Aes128::new((&self.key_base).into());
        let mut block_index = key_pos / (GKCRYPT_BLOCK_SIZE as u64);

        let mut offset = 0usize;
        if padding_pre != 0 {
            let ctr = counter_add(&self.iv, block_index);
            block_index = block_index.wrapping_add(1);
            let mut block = aes::Block::from(ctr);
            cipher.encrypt_block(&mut block);
            let take = (GKCRYPT_BLOCK_SIZE - padding_pre).min(buf.len());
            for i in 0..take {
                buf[i] ^= block[padding_pre + i];
            }
            offset = take;
        }

        while offset < buf.len() {
            let ctr = counter_add(&self.iv, block_index);
            block_index = block_index.wrapping_add(1);
            let mut block = aes::Block::from(ctr);
            cipher.encrypt_block(&mut block);
            let take = GKCRYPT_BLOCK_SIZE.min(buf.len() - offset);
            for i in 0..take {
                buf[offset + i] ^= block[i];
            }
            offset += take;
        }
    }

    /// Encrypts `buf` in place (identical to [`Self::decrypt_in_place`] in CTR mode).
    #[inline]
    pub fn encrypt_in_place(&self, key_pos: u64, buf: &mut [u8]) {
        self.decrypt_in_place(key_pos, buf);
    }

    /// Computes the 4-byte GMAC for `buf` at `key_pos`, updating the cached GMAC key when `key_pos` advances.
    pub fn gmac(&mut self, key_pos: u64, buf: &[u8]) -> [u8; GKCRYPT_GMAC_SIZE] {
        let key_index = key_pos.saturating_sub(1) / GMAC_KEY_REFRESH_KEY_POS;
        let mut tmp_key = [0u8; GKCRYPT_BLOCK_SIZE];
        let gmac_key = if key_index > self.key_gmac_index_current {
            self.key_gmac_current = gen_gmac_key(key_index, &self.key_gmac_base, &self.iv);
            self.key_gmac_index_current = key_index;
            &self.key_gmac_current
        } else if key_index < self.key_gmac_index_current {
            if key_index > 0 {
                tmp_key = gen_gmac_key(key_index, &self.key_gmac_base, &self.iv);
                &tmp_key
            } else {
                &self.key_gmac_base
            }
        } else {
            &self.key_gmac_current
        };

        let iv = counter_add(&self.iv, key_pos / (GKCRYPT_BLOCK_SIZE as u64));
        let tag = aes128_gmac_iv16(gmac_key, &iv, buf);
        tmp_key.zeroize();
        tag
    }

    /// Computes the 4-byte GMAC without mutating internal cached key state.
    pub fn gmac_stateless(&self, key_pos: u64, buf: &[u8]) -> [u8; GKCRYPT_GMAC_SIZE] {
        let key_index = key_pos.saturating_sub(1) / GMAC_KEY_REFRESH_KEY_POS;
        let mut tmp_key = [0u8; GKCRYPT_BLOCK_SIZE];
        let gmac_key = if key_index == self.key_gmac_index_current {
            &self.key_gmac_current
        } else if key_index == 0 {
            &self.key_gmac_base
        } else {
            tmp_key = gen_gmac_key(key_index, &self.key_gmac_base, &self.iv);
            &tmp_key
        };

        let iv = counter_add(&self.iv, key_pos / (GKCRYPT_BLOCK_SIZE as u64));
        let tag = aes128_gmac_iv16(gmac_key, &iv, buf);
        tmp_key.zeroize();
        tag
    }
}

/// Derives a GMAC subkey from `key_base` and `iv` at rotation `index`.
pub fn gen_gmac_key(
    index: u64,
    key_base: &[u8; GKCRYPT_BLOCK_SIZE],
    iv: &[u8; GKCRYPT_BLOCK_SIZE],
) -> [u8; GKCRYPT_BLOCK_SIZE] {
    let mut data = [0u8; 0x20];
    data[..GKCRYPT_BLOCK_SIZE].copy_from_slice(key_base);
    let iv_shifted = counter_add(iv, index.wrapping_mul(GMAC_KEY_REFRESH_IV_OFFSET));
    data[GKCRYPT_BLOCK_SIZE..].copy_from_slice(&iv_shifted);

    let md = Sha256::digest(data);
    let mut out = [0u8; GKCRYPT_BLOCK_SIZE];
    for i in 0..GKCRYPT_BLOCK_SIZE {
        out[i] = md[i] ^ md[i + GKCRYPT_BLOCK_SIZE];
    }
    out
}

/// Little-endian 128-bit addition `base + v` (matches `counter_add` in `gkcrypt.c`).
pub fn counter_add(base: &[u8; GKCRYPT_BLOCK_SIZE], v: u64) -> [u8; GKCRYPT_BLOCK_SIZE] {
    let mut out = *base;
    let mut carry = v;
    for slot in &mut out {
        if carry == 0 {
            break;
        }
        let sum = u128::from(*slot) + u128::from(carry);
        *slot = (sum & 0xff) as u8;
        carry = (sum >> 8) as u64;
    }
    out
}

/// NIST SP 800-38D AES-128-GCM GMAC with a 16-byte IV and 4-byte truncated tag.
///
/// Matches OpenSSL `EVP_aes_128_gcm` with `EVP_CTRL_GCM_SET_IVLEN = 16`, AAD = `aad`,
/// empty plaintext, and `EVP_CTRL_GCM_GET_TAG = 4`.
fn aes128_gmac_iv16(key: &[u8; 16], iv: &[u8; 16], aad: &[u8]) -> [u8; GKCRYPT_GMAC_SIZE] {
    let cipher = Aes128::new(key.into());

    // Hash subkey H = AES_K(0^128).
    let mut h_block = aes::Block::from([0u8; 16]);
    cipher.encrypt_block(&mut h_block);

    // Since len(IV) = 128 bits != 96 bits:
    // J0 = GHASH_H(IV || 0^64 || [128]_64).
    let mut ghash_j0 = GHash::new(&h_block);
    let mut iv_len_block = [0u8; 16];
    iv_len_block[8..16].copy_from_slice(&(128u64).to_be_bytes());
    ghash_j0.update(&[aes::Block::from(*iv), aes::Block::from(iv_len_block)]);
    let j0 = ghash_j0.finalize();

    // S = GHASH_H(AAD || zero_pad || [len(AAD)*8]_64 || [0]_64).
    let mut ghash_s = GHash::new(&h_block);
    ghash_s.update_padded(aad);
    let mut len_block = [0u8; 16];
    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    len_block[0..8].copy_from_slice(&aad_bits.to_be_bytes());
    ghash_s.update(&[aes::Block::from(len_block)]);
    let s = ghash_s.finalize();

    // T = AES_K(J0) XOR S, truncated to 4 bytes.
    let mut e_j0 = j0;
    cipher.encrypt_block(&mut e_j0);

    let mut tag = [0u8; GKCRYPT_GMAC_SIZE];
    for i in 0..GKCRYPT_GMAC_SIZE {
        tag[i] = e_j0[i] ^ s[i];
    }
    tag
}

/// Extends 32-bit wire key positions to monotonic 64-bit positions across wrap-around.
///
/// Matches `ChiakiKeyState` (`gkcrypt.c`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyState {
    prev: u64,
}

impl KeyState {
    pub const fn new() -> Self {
        Self { prev: 0 }
    }

    pub const fn prev(&self) -> u64 {
        self.prev
    }

    /// Resolves a 32-bit `low` key position relative to the last committed 64-bit position.
    ///
    /// Pass `commit = false` until the packet's GMAC is verified, then call [`Self::commit`].
    pub fn request_pos(&mut self, low: u32, commit: bool) -> u64 {
        let prev_low = self.prev as u32;
        let mut high = (self.prev >> 32) as u32;
        if seq_num_32_gt(low, prev_low) && low < prev_low {
            high = high.wrapping_add(1);
        } else if seq_num_32_lt(low, prev_low) && low > prev_low && high > 0 {
            high -= 1;
        }
        let res = (u64::from(high) << 32) | u64::from(low);
        if commit {
            self.prev = res;
        }
        res
    }

    /// Commits a verified 64-bit key position.
    pub fn commit(&mut self, prev: u64) {
        self.prev = prev;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_add_carries_little_endian() {
        let base = [0xff, 0xff, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let out = counter_add(&base, 1);
        assert_eq!(out[0..4], [0x00, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn key_state_wraparound() {
        let mut ks = KeyState::new();
        assert_eq!(ks.request_pos(0xffff_fff0, true), 0xffff_fff0);
        // Wraps forward across 2^32 boundary.
        let next = ks.request_pos(0x0000_0020, false);
        assert_eq!(next, 0x0000_0001_0000_0020);
        ks.commit(next);
        // Out-of-order packet just before the boundary resolves back to high=0.
        assert_eq!(ks.request_pos(0xffff_fff8, false), 0xffff_fff8);
    }

    #[test]
    fn gkcrypt_encrypt_decrypt_unaligned() {
        let gk = GkCrypt::new(0, &[0xaa; 16], &[0x55; 32]);
        let plain = b"hello remote play stream encryption!";
        let mut buf = plain.to_vec();
        gk.encrypt_in_place(13, &mut buf);
        assert_ne!(&buf[..], plain);
        gk.decrypt_in_place(13, &mut buf);
        assert_eq!(&buf[..], plain);
    }
}
