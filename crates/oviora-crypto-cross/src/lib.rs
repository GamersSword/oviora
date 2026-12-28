//! Test-only: safe wrappers around the C reference (third_party's e2e.c and csrc/ref.c, both on OpenSSL), so the
//! tests in tests/ can run it side by side with oviora-crypto. Empty when build.rs found no OpenSSL.

#[cfg(oviora_c_ref)]
pub mod c {
    mod sys {
        unsafe extern "C" {
            pub fn chiaki_e2e_keygen(priv_: *mut u8, pub_: *mut u8) -> i32;
            pub fn chiaki_e2e_public(priv_: *const u8, pub_: *mut u8) -> i32;
            pub fn chiaki_e2e_encrypt(
                sender_priv: *const u8,
                recipient_pub: *const u8,
                aad: *const u8,
                aad_len: usize,
                plain: *const u8,
                plain_len: usize,
                eph_pub: *mut u8,
                nonce: *mut u8,
                out: *mut u8,
            ) -> i32;
            pub fn chiaki_e2e_decrypt(
                recipient_priv: *const u8,
                sender_pub: *const u8,
                eph_pub: *const u8,
                nonce: *const u8,
                aad: *const u8,
                aad_len: usize,
                ct: *const u8,
                ct_len: usize,
                out: *mut u8,
            ) -> i32;
            pub fn chiaki_e2e_fingerprint(a_pub: *const u8, b_pub: *const u8, out: *mut u8);
            pub fn ref_x25519(priv_: *const u8, pub_: *const u8, out: *mut u8) -> i32;
            pub fn ref_ed25519_keypair(seed: *const u8, pub_: *mut u8) -> i32;
            pub fn ref_ed25519_sign(
                seed: *const u8,
                msg: *const u8,
                msg_len: usize,
                sig: *mut u8,
            ) -> i32;
            pub fn ref_ed25519_verify(
                pub_: *const u8,
                msg: *const u8,
                msg_len: usize,
                sig: *const u8,
            ) -> i32;
        }
    }

    // SAFETY (every wrapper below): fixed-size arrays and slices give the C side exactly the buffer sizes
    // chiaki/e2e.h and ref.c require.

    pub fn keygen() -> (i32, [u8; 32], [u8; 32]) {
        let (mut k, mut p) = ([0u8; 32], [0u8; 32]);
        let rc = unsafe { sys::chiaki_e2e_keygen(k.as_mut_ptr(), p.as_mut_ptr()) };
        (rc, k, p)
    }

    pub fn public(k: &[u8; 32]) -> (i32, [u8; 32]) {
        let mut p = [0u8; 32];
        let rc = unsafe { sys::chiaki_e2e_public(k.as_ptr(), p.as_mut_ptr()) };
        (rc, p)
    }

    /// (code, eph_pub, nonce, ct || tag)
    pub fn encrypt(
        sender_priv: &[u8; 32],
        recipient_pub: &[u8; 32],
        aad: &[u8],
        plain: &[u8],
    ) -> (i32, [u8; 32], [u8; 12], Vec<u8>) {
        let (mut eph, mut nonce, mut out) = ([0u8; 32], [0u8; 12], vec![0u8; plain.len() + 16]);
        let rc = unsafe {
            sys::chiaki_e2e_encrypt(
                sender_priv.as_ptr(),
                recipient_pub.as_ptr(),
                aad.as_ptr(),
                aad.len(),
                plain.as_ptr(),
                plain.len(),
                eph.as_mut_ptr(),
                nonce.as_mut_ptr(),
                out.as_mut_ptr(),
            )
        };
        (rc, eph, nonce, out)
    }

    pub fn decrypt(
        recipient_priv: &[u8; 32],
        sender_pub: &[u8; 32],
        eph_pub: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        ct: &[u8],
    ) -> (i32, Vec<u8>) {
        let mut out = vec![0u8; ct.len().saturating_sub(16).max(1)];
        let rc = unsafe {
            sys::chiaki_e2e_decrypt(
                recipient_priv.as_ptr(),
                sender_pub.as_ptr(),
                eph_pub.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                aad.len(),
                ct.as_ptr(),
                ct.len(),
                out.as_mut_ptr(),
            )
        };
        out.truncate(ct.len().saturating_sub(16));
        (rc, out)
    }

    pub fn fingerprint(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
        let mut out = [0u8; 32];
        unsafe { sys::chiaki_e2e_fingerprint(a.as_ptr(), b.as_ptr(), out.as_mut_ptr()) };
        out
    }

    /// OpenSSL X25519; None when OpenSSL refuses
    pub fn x25519(k: &[u8; 32], u: &[u8; 32]) -> Option<[u8; 32]> {
        let mut out = [0u8; 32];
        (unsafe { sys::ref_x25519(k.as_ptr(), u.as_ptr(), out.as_mut_ptr()) } == 1).then_some(out)
    }

    pub fn ed25519_public(seed: &[u8; 32]) -> [u8; 32] {
        let mut p = [0u8; 32];
        assert_eq!(
            unsafe { sys::ref_ed25519_keypair(seed.as_ptr(), p.as_mut_ptr()) },
            1
        );
        p
    }

    pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
        let mut s = [0u8; 64];
        assert_eq!(
            unsafe {
                sys::ref_ed25519_sign(seed.as_ptr(), msg.as_ptr(), msg.len(), s.as_mut_ptr())
            },
            1
        );
        s
    }

    pub fn ed25519_verify(public: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
        unsafe {
            sys::ref_ed25519_verify(public.as_ptr(), msg.as_ptr(), msg.len(), sig.as_ptr()) == 1
        }
    }
}
