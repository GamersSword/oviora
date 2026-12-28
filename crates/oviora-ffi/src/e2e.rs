//! C ABI of oviora-crypto: a one-to-one replacement for chiaki_e2e_* (chiaki/e2e.h). Same parameters, same buffer
//! sizes, and return values equal to the `ChiakiErrorCode` numbers the C module returned.
//!
//! Differences that only make things safer: a NULL pointer gives an error instead of a crash (a NULL data
//! pointer with length 0 is an empty buffer), `out` may be the same buffer as `plain`/`ct` (in place), and on
//! failure `out` is zeroed rather than left with unauthenticated or partial data.

use crate::guard;
use oviora_crypto::{self as crypto, Error, KEY_SIZE, NONCE_SIZE, TAG_SIZE, zeroize};
use std::ptr;
use std::slice;

pub const OVIORA_E2E_OK: i32 = 0;
pub const OVIORA_E2E_ERR_UNKNOWN: i32 = Error::Unknown.code();
pub const OVIORA_E2E_ERR_INVALID_DATA: i32 = Error::InvalidData.code();

/// Reads a fixed-size array the caller passed
///
/// # Safety
/// `p` is NULL or points to `N` readable bytes.
unsafe fn read<const N: usize>(p: *const u8) -> Option<[u8; N]> {
    if p.is_null() {
        return None;
    }
    let mut a = [0u8; N];
    // SAFETY: the caller guarantees N readable bytes; `a` is a fresh local, so the ranges cannot overlap
    unsafe { ptr::copy_nonoverlapping(p, a.as_mut_ptr(), N) };
    Some(a)
}

/// Copies a caller buffer (NULL with length 0 is empty)
///
/// # Safety
/// `p` is NULL or points to `len` readable bytes.
unsafe fn read_vec(p: *const u8, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `len` readable bytes
    Some(unsafe { slice::from_raw_parts(p, len) }.to_vec())
}

/// Writes a fixed-size array to the caller
///
/// # Safety
/// `p` points to `N` writable bytes that no live Rust reference covers.
unsafe fn write<const N: usize>(p: *mut u8, a: &[u8; N]) {
    // SAFETY: see the function contract
    unsafe { ptr::copy_nonoverlapping(a.as_ptr(), p, N) };
}

fn code(r: Result<(), Error>) -> i32 {
    match r {
        Ok(()) => OVIORA_E2E_OK,
        Err(e) => e.code(),
    }
}

/// A new identity key pair (mirrors chiaki_e2e_keygen)
///
/// # Safety
/// `priv_` and `pub_` each point to 32 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_e2e_keygen(priv_: *mut u8, pub_: *mut u8) -> i32 {
    guard(OVIORA_E2E_ERR_UNKNOWN, || {
        if priv_.is_null() || pub_.is_null() {
            return OVIORA_E2E_ERR_UNKNOWN;
        }
        code(crypto::keygen().map(|(private, public)| {
            // SAFETY: both point to 32 writable bytes (contract)
            unsafe {
                write(priv_, &private);
                write(pub_, &public);
            }
        }))
    })
}

/// The public key of a private key (mirrors chiaki_e2e_public)
///
/// # Safety
/// `priv_` points to 32 readable bytes, `pub_` to 32 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_e2e_public(priv_: *const u8, pub_: *mut u8) -> i32 {
    guard(OVIORA_E2E_ERR_UNKNOWN, || {
        // SAFETY: contract
        let Some(private) = (unsafe { read::<KEY_SIZE>(priv_) }).map(zeroize::Zeroizing::new)
        else {
            return OVIORA_E2E_ERR_UNKNOWN;
        };
        if pub_.is_null() {
            return OVIORA_E2E_ERR_UNKNOWN;
        }
        // SAFETY: contract
        unsafe { write(pub_, &crypto::public_key(&private)) };
        OVIORA_E2E_OK
    })
}

/// Encrypts for one recipient device (mirrors chiaki_e2e_encrypt). `out` receives plain_len + 16 bytes
/// (ciphertext, then tag); `eph_pub` (32) and `nonce` (12) are written and travel with the message.
///
/// # Safety
/// Key pointers point to 32 readable bytes; `aad`/`plain` to `aad_len`/`plain_len` readable bytes (or NULL when
/// the length is 0); `out` to plain_len + 16 writable bytes (it may equal `plain`); `eph_pub`/`nonce` to 32/12
/// writable bytes not overlapping `out`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_e2e_encrypt(
    sender_priv: *const u8,
    recipient_pub: *const u8,
    aad: *const u8,
    aad_len: usize,
    plain: *const u8,
    plain_len: usize,
    eph_pub: *mut u8,
    nonce: *mut u8,
    out: *mut u8,
) -> i32 {
    guard(OVIORA_E2E_ERR_UNKNOWN, || {
        // SAFETY (all reads): contract
        let sender_priv = unsafe { read::<KEY_SIZE>(sender_priv) }.map(zeroize::Zeroizing::new);
        let recipient_pub = unsafe { read::<KEY_SIZE>(recipient_pub) };
        let aad = unsafe { read_vec(aad, aad_len) };
        let (Some(sender_priv), Some(recipient_pub), Some(aad)) = (sender_priv, recipient_pub, aad)
        else {
            return OVIORA_E2E_ERR_UNKNOWN;
        };
        let Some(out_len) = plain_len.checked_add(TAG_SIZE) else {
            return OVIORA_E2E_ERR_UNKNOWN;
        };
        if out.is_null()
            || eph_pub.is_null()
            || nonce.is_null()
            || (plain.is_null() && plain_len != 0)
        {
            return OVIORA_E2E_ERR_UNKNOWN;
        }
        if plain_len != 0 {
            // memmove: `out` may be `plain`
            // SAFETY: contract (plain_len readable at `plain`, at least that many writable at `out`)
            unsafe { ptr::copy(plain, out, plain_len) };
        }
        // SAFETY: `out` holds out_len writable bytes and nothing else refers to them now
        let buf = unsafe { slice::from_raw_parts_mut(out, out_len) };
        let (body, tag_out) = buf.split_at_mut(plain_len);
        match crypto::encrypt_detached(&sender_priv, &recipient_pub, &aad, body) {
            Ok(h) => {
                tag_out.copy_from_slice(&h.tag);
                // SAFETY: contract (32 and 12 writable bytes outside `out`)
                unsafe {
                    write(eph_pub, &h.eph_pub);
                    write(nonce, &h.nonce);
                }
                OVIORA_E2E_OK
            }
            Err(e) => {
                buf.fill(0);
                e.code()
            }
        }
    })
}

/// Opens a message for this device (mirrors chiaki_e2e_decrypt). `ct_len` includes the 16 byte tag; `out`
/// receives ct_len - 16 bytes. Returns 17 (CHIAKI_ERR_INVALID_MAC) when it was not made by `sender_pub` for us or
/// was changed, 11 (CHIAKI_ERR_INVALID_DATA) when ct_len < 16.
///
/// # Safety
/// Key pointers point to 32 readable bytes, `nonce` to 12; `aad`/`ct` to `aad_len`/`ct_len` readable bytes (or
/// NULL when the length is 0); `out` to ct_len - 16 writable bytes (it may equal `ct`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_e2e_decrypt(
    recipient_priv: *const u8,
    sender_pub: *const u8,
    eph_pub: *const u8,
    nonce: *const u8,
    aad: *const u8,
    aad_len: usize,
    ct: *const u8,
    ct_len: usize,
    out: *mut u8,
) -> i32 {
    guard(OVIORA_E2E_ERR_UNKNOWN, || {
        if ct_len < TAG_SIZE {
            return OVIORA_E2E_ERR_INVALID_DATA;
        }
        let plain_len = ct_len - TAG_SIZE;
        // SAFETY (all reads): contract
        let recipient_priv =
            unsafe { read::<KEY_SIZE>(recipient_priv) }.map(zeroize::Zeroizing::new);
        let sender_pub = unsafe { read::<KEY_SIZE>(sender_pub) };
        let eph_pub = unsafe { read::<KEY_SIZE>(eph_pub) };
        let nonce = unsafe { read::<NONCE_SIZE>(nonce) };
        let aad = unsafe { read_vec(aad, aad_len) };
        let (Some(recipient_priv), Some(sender_pub), Some(eph_pub), Some(nonce), Some(aad)) =
            (recipient_priv, sender_pub, eph_pub, nonce, aad)
        else {
            return OVIORA_E2E_ERR_UNKNOWN;
        };
        if ct.is_null() || (out.is_null() && plain_len != 0) {
            return OVIORA_E2E_ERR_UNKNOWN;
        }
        // The tag first: `out` may be `ct`
        // SAFETY: ct_len readable bytes at `ct`, the tag is the last 16
        let Some(tag) = (unsafe { read::<TAG_SIZE>(ct.add(plain_len)) }) else {
            return OVIORA_E2E_ERR_UNKNOWN;
        };
        let mut empty = [];
        let buf: &mut [u8] = if plain_len == 0 {
            &mut empty
        } else {
            // SAFETY: memmove of plain_len bytes (may overlap), then `out` is ours alone for plain_len bytes
            unsafe {
                ptr::copy(ct, out, plain_len);
                slice::from_raw_parts_mut(out, plain_len)
            }
        };
        code(crypto::decrypt_detached(
            &recipient_priv,
            &sender_pub,
            &eph_pub,
            &nonce,
            &aad,
            buf,
            &tag,
        ))
    })
}

/// The safety code of two public keys, order-independent (mirrors chiaki_e2e_fingerprint): 32 bytes into `out`.
/// Does nothing when a pointer is NULL.
///
/// # Safety
/// `a_pub`/`b_pub` point to 32 readable bytes, `out` to 32 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_e2e_fingerprint(a_pub: *const u8, b_pub: *const u8, out: *mut u8) {
    guard((), || {
        // SAFETY: contract
        let (Some(a), Some(b)) = (unsafe { read::<KEY_SIZE>(a_pub) }, unsafe {
            read::<KEY_SIZE>(b_pub)
        }) else {
            return;
        };
        if !out.is_null() {
            // SAFETY: contract
            unsafe { write(out, &crypto::fingerprint(&a, &b)) };
        }
    })
}

/// Ed25519 signature check (what OvioraServer::verifySignatureWith does with OpenSSL): 1 when `sig` is a valid
/// signature of `msg` by `pub_`, else 0. `pub_len` must be 32 and `sig_len` 64, anything else is 0.
///
/// # Safety
/// Each pointer is NULL or points to its length in readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_ed25519_verify(
    pub_: *const u8,
    pub_len: usize,
    msg: *const u8,
    msg_len: usize,
    sig: *const u8,
    sig_len: usize,
) -> i32 {
    guard(0, || {
        // SAFETY: contract. NULL with length 0 is an empty slice; NULL otherwise is refused.
        let part = |p: *const u8, len: usize| -> Option<&[u8]> {
            if len == 0 {
                Some(&[])
            } else if p.is_null() {
                None
            } else {
                Some(unsafe { slice::from_raw_parts(p, len) })
            }
        };
        match (part(pub_, pub_len), part(msg, msg_len), part(sig, sig_len)) {
            (Some(k), Some(m), Some(s)) => i32::from(crypto::ed25519_verify(k, m, s)),
            _ => 0,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_through_c_abi() {
        let (mut s, mut s_pub, mut r, mut r_pub) = ([0u8; 32], [0u8; 32], [0u8; 32], [0u8; 32]);
        unsafe {
            assert_eq!(oviora_e2e_keygen(s.as_mut_ptr(), s_pub.as_mut_ptr()), 0);
            assert_eq!(oviora_e2e_keygen(r.as_mut_ptr(), r_pub.as_mut_ptr()), 0);
            let mut p = [0u8; 32];
            assert_eq!(oviora_e2e_public(s.as_ptr(), p.as_mut_ptr()), 0);
            assert_eq!(p, s_pub);

            let aad = b"a|b|1";
            let plain = b"hello there";
            let (mut eph, mut nonce, mut ct) = ([0u8; 32], [0u8; 12], [0u8; 27]);
            let rc = oviora_e2e_encrypt(
                s.as_ptr(),
                r_pub.as_ptr(),
                aad.as_ptr(),
                aad.len(),
                plain.as_ptr(),
                plain.len(),
                eph.as_mut_ptr(),
                nonce.as_mut_ptr(),
                ct.as_mut_ptr(),
            );
            assert_eq!(rc, 0);
            let mut out = [0u8; 11];
            let rc = oviora_e2e_decrypt(
                r.as_ptr(),
                s_pub.as_ptr(),
                eph.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                aad.len(),
                ct.as_ptr(),
                ct.len(),
                out.as_mut_ptr(),
            );
            assert_eq!(rc, 0);
            assert_eq!(&out, plain);

            // In place
            let mut inplace = ct;
            let rc = oviora_e2e_decrypt(
                r.as_ptr(),
                s_pub.as_ptr(),
                eph.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                aad.len(),
                inplace.as_ptr(),
                inplace.len(),
                inplace.as_mut_ptr(),
            );
            assert_eq!(rc, 0);
            assert_eq!(&inplace[..11], plain);

            ct[0] ^= 1;
            let rc = oviora_e2e_decrypt(
                r.as_ptr(),
                s_pub.as_ptr(),
                eph.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                aad.len(),
                ct.as_ptr(),
                ct.len(),
                out.as_mut_ptr(),
            );
            assert_eq!(rc, 17);
            assert_eq!(out, [0u8; 11]);
            let rc = oviora_e2e_decrypt(
                r.as_ptr(),
                s_pub.as_ptr(),
                eph.as_ptr(),
                nonce.as_ptr(),
                ptr::null(),
                0,
                ct.as_ptr(),
                15,
                out.as_mut_ptr(),
            );
            assert_eq!(rc, 11);

            // Empty message, NULL buffers
            let mut tag_only = [0u8; 16];
            let rc = oviora_e2e_encrypt(
                s.as_ptr(),
                r_pub.as_ptr(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                eph.as_mut_ptr(),
                nonce.as_mut_ptr(),
                tag_only.as_mut_ptr(),
            );
            assert_eq!(rc, 0);
            let rc = oviora_e2e_decrypt(
                r.as_ptr(),
                s_pub.as_ptr(),
                eph.as_ptr(),
                nonce.as_ptr(),
                ptr::null(),
                0,
                tag_only.as_ptr(),
                16,
                ptr::null_mut(),
            );
            assert_eq!(rc, 0);

            let (mut f1, mut f2) = ([0u8; 32], [0u8; 32]);
            oviora_e2e_fingerprint(s_pub.as_ptr(), r_pub.as_ptr(), f1.as_mut_ptr());
            oviora_e2e_fingerprint(r_pub.as_ptr(), s_pub.as_ptr(), f2.as_mut_ptr());
            assert_eq!(f1, f2);

            assert_eq!(oviora_e2e_keygen(ptr::null_mut(), s_pub.as_mut_ptr()), 1);
            assert_eq!(
                oviora_ed25519_verify(ptr::null(), 0, ptr::null(), 0, ptr::null(), 0),
                0
            );
        }
    }
}
