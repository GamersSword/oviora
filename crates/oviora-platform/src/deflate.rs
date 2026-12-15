//! Raw RFC 1951 DEFLATE decompression (`inflateRaw` equivalent for zip entries)
//! backed by `miniz_oxide`.

/// Decompresses a raw DEFLATE stream (RFC 1951) to **exact** `expected_size` bytes, matching
/// `inflateRaw(in, size)` in `OvioraServer.cpp` (`r == Z_STREAM_END && got == size`).
pub fn inflate_raw(input: &[u8], expected_size: usize) -> Option<Vec<u8>> {
    let out = miniz_oxide::inflate::decompress_to_vec_with_limit(input, expected_size).ok()?;
    if out.len() == expected_size {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::inflate_raw;

    #[test]
    fn inflate_raw_empty_and_bounds() {
        // Fixed-Huffman empty raw deflate block: bfinal=1, btype=01, EOB (256 = 0000000).
        let empty_deflate = [0x03u8, 0x00];
        assert_eq!(inflate_raw(&empty_deflate, 0), Some(Vec::new()));
        assert_eq!(inflate_raw(&empty_deflate, 1), None);

        // Stored block containing "oviora" (6 bytes).
        let stored = [0x01, 0x06, 0x00, 0xf9, 0xff, b'o', b'v', b'i', b'o', b'r', b'a'];
        assert_eq!(inflate_raw(&stored, 6), Some(b"oviora".to_vec()));
        assert_eq!(inflate_raw(&stored, 5), None);
        assert_eq!(inflate_raw(&stored, 7), None);

        // Truncated/corrupt input fails cleanly.
        assert_eq!(inflate_raw(&[0xff, 0xff], 10), None);
    }
}
