//! Bit-exact GF(2^8) Cauchy Forward Error Correction (`fec.c` + Jerasure `cauchy_original_coding_matrix`).
//!
//! Matches `CHIAKI_FEC_WORDSIZE = 8` over `GF(2^8)` with Jerasure / GF-Complete's default
//! primitive polynomial `0x11d` (`x^8 + x^4 + x^3 + x^2 + 1`).

use crate::types::ProtoError;

/// Galois field word size in bits (`CHIAKI_FEC_WORDSIZE`).
pub const FEC_WORDSIZE: usize = 8;

/// Maximum total units `k + m` supported in `GF(2^8)`.
pub const FEC_MAX_TOTAL_UNITS: usize = 1 << FEC_WORDSIZE;

/// Primitive polynomial for `GF(2^8)` used by Jerasure / GF-Complete (`x^8 + x^4 + x^3 + x^2 + 1`).
const GF_PRIM_POLY: u16 = 0x11d;

/// Reference byte-wise multiplication in `GF(2^8)` modulo `0x11d`.
const fn gf_mul_slow(mut a: u8, mut b: u8) -> u8 {
    let mut acc: u8 = 0;
    let mut bit = 0;
    while bit < 8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= (GF_PRIM_POLY & 0xff) as u8;
        }
        b >>= 1;
        bit += 1;
    }
    acc
}

/// Compile-time log/exp tables for `GF(2^8)` with generator `2` and polynomial `0x11d`.
const fn build_exp_log() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u8 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x;
        exp[i + 255] = x;
        log[x as usize] = i as u8;
        x = gf_mul_slow(x, 2);
        i += 1;
    }
    // exp[510..512] stays unused; fill defensively.
    exp[510] = exp[0];
    exp[511] = exp[1];
    (exp, log)
}

const EXP_LOG: ([u8; 512], [u8; 256]) = build_exp_log();
const GF_EXP: [u8; 512] = EXP_LOG.0;
const GF_LOG: [u8; 256] = EXP_LOG.1;

/// Compile-time multiplicative inverse table (`GF_INV[0] = 0`).
const fn build_inv_table() -> [u8; 256] {
    let mut inv = [0u8; 256];
    let mut a = 1usize;
    while a < 256 {
        let l = GF_LOG[a] as usize;
        inv[a] = GF_EXP[255 - l];
        a += 1;
    }
    inv
}

const GF_INV: [u8; 256] = build_inv_table();

/// Compile-time 256x256 multiplication table for branchless region scaling.
const fn build_mul_table() -> [[u8; 256]; 256] {
    let mut table = [[0u8; 256]; 256];
    let mut a = 1usize;
    while a < 256 {
        let la = GF_LOG[a] as usize;
        let mut b = 1usize;
        while b < 256 {
            table[a][b] = GF_EXP[la + GF_LOG[b] as usize];
            b += 1;
        }
        a += 1;
    }
    table
}

static GF_MUL: [[u8; 256]; 256] = build_mul_table();

/// Multiplies two elements in `GF(2^8)` modulo `0x11d`.
#[inline]
pub fn gf_mul(a: u8, b: u8) -> u8 {
    GF_MUL[a as usize][b as usize]
}

/// Multiplicative inverse in `GF(2^8)` (`0` maps to `0`).
#[inline]
pub const fn gf_inv(a: u8) -> u8 {
    GF_INV[a as usize]
}

/// Divides `a / b` in `GF(2^8)`. Returns `None` if `b == 0`.
#[inline]
pub fn gf_div(a: u8, b: u8) -> Option<u8> {
    if b == 0 {
        return None;
    }
    if a == 0 {
        return Some(0);
    }
    Some(GF_MUL[a as usize][GF_INV[b as usize] as usize])
}

/// Generates Jerasure's `cauchy_original_coding_matrix(k, m, 8)`.
///
/// Entry `(i, j)` for `0 <= i < m`, `0 <= j < k` is `1 / (i ^ (m + j))` in `GF(2^8)`.
/// Stored in row-major order with length `m * k`.
pub fn cauchy_original_coding_matrix(k: usize, m: usize) -> Result<Vec<u8>, ProtoError> {
    if k == 0 || m == 0 || k.saturating_add(m) > FEC_MAX_TOTAL_UNITS {
        return Err(ProtoError::InvalidData);
    }
    let mut matrix = Vec::with_capacity(m * k);
    for i in 0..m {
        for j in 0..k {
            let denom = (i ^ (m + j)) as u8;
            let val = gf_inv(denom);
            matrix.push(val);
        }
    }
    Ok(matrix)
}

/// Inverts a square `rows x rows` matrix over `GF(2^8)` using Gaussian elimination,
/// matching `jerasure_invert_matrix`.
pub fn invert_matrix(mat: &[u8], rows: usize) -> Result<Vec<u8>, ProtoError> {
    if rows == 0 || mat.len() != rows * rows {
        return Err(ProtoError::InvalidData);
    }

    let mut work = mat.to_vec();
    let mut inv = vec![0u8; rows * rows];
    for i in 0..rows {
        inv[i * rows + i] = 1;
    }

    // Upper-triangular elimination.
    for i in 0..rows {
        let row_start = i * rows;

        if work[row_start + i] == 0 {
            let mut pivot = i + 1;
            while pivot < rows && work[pivot * rows + i] == 0 {
                pivot += 1;
            }
            if pivot == rows {
                return Err(ProtoError::FecFailed);
            }
            let rs2 = pivot * rows;
            for c in 0..rows {
                work.swap(row_start + c, rs2 + c);
                inv.swap(row_start + c, rs2 + c);
            }
        }

        let diag = work[row_start + i];
        if diag != 1 {
            let inv_diag = gf_inv(diag);
            let mul_row = &GF_MUL[inv_diag as usize];
            for c in 0..rows {
                work[row_start + c] = mul_row[work[row_start + c] as usize];
                inv[row_start + c] = mul_row[inv[row_start + c] as usize];
            }
        }

        for j in (i + 1)..rows {
            let rs2 = j * rows;
            let factor = work[rs2 + i];
            if factor == 0 {
                continue;
            }
            if factor == 1 {
                for c in 0..rows {
                    work[rs2 + c] ^= work[row_start + c];
                    inv[rs2 + c] ^= inv[row_start + c];
                }
            } else {
                let mul_row = &GF_MUL[factor as usize];
                for c in 0..rows {
                    work[rs2 + c] ^= mul_row[work[row_start + c] as usize];
                    inv[rs2 + c] ^= mul_row[inv[row_start + c] as usize];
                }
            }
        }
    }

    // Back-substitution to identity.
    for i in (0..rows).rev() {
        let row_start = i * rows;
        for j in 0..i {
            let rs2 = j * rows;
            let factor = work[rs2 + i];
            if factor == 0 {
                continue;
            }
            work[rs2 + i] = 0;
            if factor == 1 {
                for c in 0..rows {
                    inv[rs2 + c] ^= inv[row_start + c];
                }
            } else {
                let mul_row = &GF_MUL[factor as usize];
                for c in 0..rows {
                    inv[rs2 + c] ^= mul_row[inv[row_start + c] as usize];
                }
            }
        }
    }

    Ok(inv)
}

/// Computes `dst = sum_i (row[i] * src[i])` over `GF(2^8)`.
fn dotprod_into(dst: &mut [u8], row: &[u8], sources: &[&[u8]]) {
    dst.fill(0);
    for (&coeff, &src) in row.iter().zip(sources.iter()) {
        match coeff {
            0 => {}
            1 => {
                for (d, &s) in dst.iter_mut().zip(src.iter()) {
                    *d ^= s;
                }
            }
            c => {
                let mul_row = &GF_MUL[c as usize];
                for (d, &s) in dst.iter_mut().zip(src.iter()) {
                    *d ^= mul_row[s as usize];
                }
            }
        }
    }
}

/// Encodes `m` parity units from `k` source units using `cauchy_original_coding_matrix(k, m, 8)`.
///
/// Each source unit and coding unit must have length at least `unit_size`.
pub fn fec_encode_units(
    data: &[&[u8]],
    coding: &mut [&mut [u8]],
    unit_size: usize,
) -> Result<(), ProtoError> {
    let k = data.len();
    let m = coding.len();
    let matrix = cauchy_original_coding_matrix(k, m)?;
    if data.iter().any(|u| u.len() < unit_size) || coding.iter().any(|u| u.len() < unit_size) {
        return Err(ProtoError::BufferTooSmall);
    }
    if unit_size == 0 {
        return Ok(());
    }

    let src_slices: Vec<&[u8]> = data.iter().map(|u| &u[..unit_size]).collect();
    for (i, dst) in coding.iter_mut().enumerate() {
        let row = &matrix[i * k..(i + 1) * k];
        dotprod_into(&mut dst[..unit_size], row, &src_slices);
    }
    Ok(())
}

/// Encodes `m` parity units in-place (`chiaki_fec_encode`).
///
/// Source unit `i` is read at `i * stride`, but like the C code the parity units are written
/// back-to-back at `k * unit_size + i * unit_size` (not at their strided slots). With
/// `stride == unit_size` both layouts agree.
pub fn fec_encode(
    frame_buf: &mut [u8],
    unit_size: usize,
    stride: usize,
    k: usize,
    m: usize,
) -> Result<(), ProtoError> {
    if stride < unit_size {
        return Err(ProtoError::InvalidData);
    }
    let matrix = cauchy_original_coding_matrix(k, m)?;
    if unit_size == 0 {
        return Ok(());
    }

    let data_end = (k - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(unit_size))
        .ok_or(ProtoError::BufferOverflow)?;
    let coding_end = (k + m)
        .checked_mul(unit_size)
        .ok_or(ProtoError::BufferOverflow)?;
    if frame_buf.len() < data_end.max(coding_end) {
        return Err(ProtoError::BufferTooSmall);
    }

    // C computes all parity units into separate buffers before copying them in.
    let mut coding = vec![0u8; m * unit_size];
    {
        let src_slices: Vec<&[u8]> = (0..k)
            .map(|j| &frame_buf[j * stride..j * stride + unit_size])
            .collect();
        for (i, dst) in coding.chunks_mut(unit_size).enumerate() {
            dotprod_into(dst, &matrix[i * k..(i + 1) * k], &src_slices);
        }
    }
    frame_buf[k * unit_size..(k + m) * unit_size].copy_from_slice(&coding);
    Ok(())
}

/// Recovers erased data and coding units in-place inside a strided frame buffer,
/// matching `chiaki_fec_decode` + `jerasure_matrix_decode(k, m, 8, matrix, 0, ...)`.
///
/// Units `0..k` are source data units and units `k..(k + m)` are FEC parity units,
/// with unit `i` stored at `frame_buf[i * stride .. i * stride + unit_size]`.
/// Duplicate indices in `erasures` are deduplicated just as in `jerasure_erasures_to_erased`.
pub fn fec_decode(
    frame_buf: &mut [u8],
    unit_size: usize,
    stride: usize,
    k: usize,
    m: usize,
    erasures: &[usize],
) -> Result<(), ProtoError> {
    if stride < unit_size {
        return Err(ProtoError::InvalidData);
    }
    let matrix = cauchy_original_coding_matrix(k, m)?;

    let total = k + m;
    if unit_size > 0 {
        let min_len = (total - 1)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(unit_size))
            .ok_or(ProtoError::BufferOverflow)?;
        if frame_buf.len() < min_len {
            return Err(ProtoError::BufferTooSmall);
        }
    }

    // Match jerasure_erasures_to_erased: deduplicate and reject if fewer than k non-erased remain.
    let mut erased = vec![false; total];
    let mut non_erased = total;
    for &idx in erasures {
        if idx >= total {
            return Err(ProtoError::InvalidData);
        }
        if !erased[idx] {
            erased[idx] = true;
            non_erased -= 1;
            if non_erased < k {
                return Err(ProtoError::FecFailed);
            }
        }
    }

    if non_erased == total || unit_size == 0 {
        return Ok(());
    }

    let erased_data_count = erased[..k].iter().filter(|&&e| e).count();
    let mut scratch = vec![0u8; unit_size];

    if erased_data_count > 0 {
        // Select the first k intact units (matching jerasure_make_decoding_matrix).
        let mut dm_ids = Vec::with_capacity(k);
        for (i, &is_erased) in erased.iter().enumerate() {
            if !is_erased {
                dm_ids.push(i);
                if dm_ids.len() == k {
                    break;
                }
            }
        }

        let mut submat = vec![0u8; k * k];
        for (row_idx, &src_id) in dm_ids.iter().enumerate() {
            let dst_row = &mut submat[row_idx * k..(row_idx + 1) * k];
            if src_id < k {
                dst_row[src_id] = 1;
            } else {
                let coding_row = src_id - k;
                dst_row.copy_from_slice(&matrix[coding_row * k..(coding_row + 1) * k]);
            }
        }

        let decoding_matrix = invert_matrix(&submat, k)?;

        for i in 0..k {
            if !erased[i] {
                continue;
            }
            let src_slices: Vec<&[u8]> = dm_ids
                .iter()
                .map(|&id| &frame_buf[id * stride..id * stride + unit_size])
                .collect();
            let row = &decoding_matrix[i * k..(i + 1) * k];
            dotprod_into(&mut scratch, row, &src_slices);
            frame_buf[i * stride..i * stride + unit_size].copy_from_slice(&scratch);
        }
    }

    // Re-encode any erased coding units (matching jerasure_matrix_decode lines 264-268).
    let has_erased_coding = erased[k..].iter().any(|&e| e);
    if has_erased_coding {
        let split_at = k * stride;
        let (data_region, coding_region) = frame_buf.split_at_mut(split_at);
        let src_slices: Vec<&[u8]> = (0..k)
            .map(|j| &data_region[j * stride..j * stride + unit_size])
            .collect();
        for i in 0..m {
            if erased[k + i] {
                let dst = &mut coding_region[i * stride..i * stride + unit_size];
                let row = &matrix[i * k..(i + 1) * k];
                dotprod_into(dst, row, &src_slices);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gf256_tables_match_slow_multiplication() {
        for a in 0u16..=255 {
            for b in 0u16..=255 {
                let expected = gf_mul_slow(a as u8, b as u8);
                assert_eq!(gf_mul(a as u8, b as u8), expected, "a={a}, b={b}");
            }
            if a > 0 {
                let inv = gf_inv(a as u8);
                assert_eq!(gf_mul(a as u8, inv), 1, "inv failed for a={a}");
            } else {
                assert_eq!(gf_inv(0), 0);
            }
        }
    }

    #[test]
    fn cauchy_encode_and_recover_roundtrip() {
        let k = 6;
        let m = 3;
        let unit_size = 37;
        let stride = 48;
        let mut original = vec![0u8; (k + m) * stride];
        for i in 0..k {
            for b in 0..unit_size {
                original[i * stride + b] = ((i * 53 + b * 17 + 7) & 0xff) as u8;
            }
        }
        // Parity into the strided slots the decoder expects.
        let data: Vec<Vec<u8>> = (0..k)
            .map(|i| original[i * stride..i * stride + unit_size].to_vec())
            .collect();
        let data_refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
        let mut coding = vec![vec![0u8; unit_size]; m];
        let mut coding_refs: Vec<&mut [u8]> = coding.iter_mut().map(Vec::as_mut_slice).collect();
        fec_encode_units(&data_refs, &mut coding_refs, unit_size).unwrap();
        for (i, c) in coding.iter().enumerate() {
            original[(k + i) * stride..(k + i) * stride + unit_size].copy_from_slice(c);
        }

        // Erase 2 data units and 1 parity unit.
        let mut damaged = original.clone();
        for &e in &[1usize, 4, 7] {
            damaged[e * stride..e * stride + unit_size].fill(0xaa);
        }
        fec_decode(&mut damaged, unit_size, stride, k, m, &[1, 4, 7]).unwrap();
        assert_eq!(damaged, original);

        // Erasing m + 1 units must fail.
        let mut too_many = original.clone();
        assert_eq!(
            fec_decode(&mut too_many, unit_size, stride, k, m, &[0, 2, 4, 6]),
            Err(ProtoError::FecFailed)
        );
    }
}
