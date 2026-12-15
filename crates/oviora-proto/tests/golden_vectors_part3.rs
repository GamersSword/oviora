//! Bit-for-bit verification of `oviora-proto` part 3 (FEC, reorder queue, send buffer, congestion
//! control, feedback, Takion, bitstream, frame processor, video/audio receivers, stream connection)
//! against golden vectors generated from the unmodified C sources (`third_party/chiaki-ng/lib`,
//! jerasure + gf-complete) by `E:\claude\Project-Oviora\06-test\rust\proto-harness\p3`.
//!
//! Binary data is base64; large outputs are compared through FNV-1a 64 hashes. Inputs that the C
//! harness derived from a seed are regenerated here with the same SplitMix64 generator.

mod p3common;

use oviora_proto::fec::{cauchy_original_coding_matrix, fec_decode, fec_encode};
use p3common::*;
use serde_json::Value;

#[test]
fn golden_fec_vectors() {
    let v: Value = serde_json::from_str(include_str!("vectors/fec_vectors.json")).unwrap();

    // Every Cauchy matrix with k + m <= 128, hashed in order.
    let mut h = FNV_INIT;
    let mut count = 0u64;
    for k in 1..128usize {
        for m in 1..=(128 - k) {
            let mat = cauchy_original_coding_matrix(k, m).unwrap();
            h = fnv64_update(h, &mat);
            count += 1;
        }
    }
    assert_eq!(count, v["matrix_count"].as_u64().unwrap());
    assert_eq!(format!("{h:016x}"), v["matrix_all_hash"].as_str().unwrap());

    let matrices = v["matrices"].as_array().unwrap();
    for m in matrices {
        let a = m.as_array().unwrap();
        let (k, mm) = (
            a[0].as_u64().unwrap() as usize,
            a[1].as_u64().unwrap() as usize,
        );
        assert_eq!(
            cauchy_original_coding_matrix(k, mm).unwrap(),
            b64(&a[2]),
            "matrix {k}x{mm}"
        );
    }

    let decode = v["decode"].as_array().unwrap();
    let mut ok_cases = 0;
    let mut fail_cases = 0;
    for (idx, case) in decode.iter().enumerate() {
        let a = case.as_array().unwrap();
        let k = a[0].as_u64().unwrap() as usize;
        let m = a[1].as_u64().unwrap() as usize;
        let unit = a[2].as_u64().unwrap() as usize;
        let stride = a[3].as_u64().unwrap() as usize;
        let seed = u64::from_str_radix(a[4].as_str().unwrap(), 16).unwrap();
        let erasures: Vec<usize> = a[5]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_u64().unwrap() as usize)
            .collect();
        let expect_ok = a[6].as_u64().unwrap() == 1;

        let mut rng = Rng::new(seed);
        let total = (k + m) * stride;
        let mut buf = vec![0u8; total];
        rng.fill(&mut buf);
        let mut compact = vec![0u8; (k + m) * unit];
        for i in 0..k {
            compact[i * unit..(i + 1) * unit].copy_from_slice(&buf[i * stride..i * stride + unit]);
        }
        fec_encode(&mut compact, unit, unit, k, m).unwrap();
        for i in 0..m {
            buf[(k + i) * stride..(k + i) * stride + unit]
                .copy_from_slice(&compact[(k + i) * unit..(k + i + 1) * unit]);
        }
        for &e in &erasures {
            rng.fill(&mut buf[e * stride..e * stride + unit]);
        }
        let res = fec_decode(&mut buf, unit, stride, k, m, &erasures);
        assert_eq!(
            res.is_ok(),
            expect_ok,
            "decode case {idx} (k={k} m={m} erasures={erasures:?})"
        );
        check_bytes_or_hash(&a[7], &buf, &format!("decode case {idx}"));
        if expect_ok {
            ok_cases += 1;
        } else {
            fail_cases += 1;
        }
    }
    assert!(
        ok_cases > 1000 && fail_cases > 50,
        "{ok_cases} recovered, {fail_cases} failed"
    );

    let encode = v["encode"].as_array().unwrap();
    for (idx, case) in encode.iter().enumerate() {
        let a = case.as_array().unwrap();
        let k = a[0].as_u64().unwrap() as usize;
        let m = a[1].as_u64().unwrap() as usize;
        let unit = a[2].as_u64().unwrap() as usize;
        let stride = a[3].as_u64().unwrap() as usize;
        let seed = u64::from_str_radix(a[4].as_str().unwrap(), 16).unwrap();
        let total = a[5].as_u64().unwrap() as usize;
        let mut rng = Rng::new(seed);
        let mut buf = vec![0u8; total];
        rng.fill(&mut buf);
        let res = fec_encode(&mut buf, unit, stride, k, m);
        assert_eq!(
            res.is_ok(),
            a[6].as_u64().unwrap() == 1,
            "encode case {idx}"
        );
        check_bytes_or_hash(&a[7], &buf, &format!("encode case {idx}"));
    }
}

#[test]
fn golden_bitstream_vectors() {
    use oviora_proto::bitstream::{Bitstream, BitstreamSlice};
    use oviora_proto::types::Codec;

    let v: Value = serde_json::from_str(include_str!("vectors/bitstream_vectors.json")).unwrap();
    let mut slices = 0;
    for (idx, case) in v["cases"].as_array().unwrap().iter().enumerate() {
        let a = case.as_array().unwrap();
        let codec = if u64_of(&a[0]) == 1 {
            Codec::H265
        } else {
            Codec::H264
        };
        let mut bs = Bitstream::new(codec);
        let ok = bs.header(&b64(&a[1]));
        assert_eq!(ok, u64_of(&a[2]) == 1, "header {idx}");
        assert_eq!(
            u64::from(bs.sps_log2_value()),
            u64_of(&a[3]),
            "header {idx} log2"
        );
        for (si, s) in a[4].as_array().unwrap().iter().enumerate() {
            let s = s.as_array().unwrap();
            let data = b64(&s[0]);
            let mut slice = BitstreamSlice {
                reference_frame: 0x1234,
                ..Default::default()
            };
            let ok = bs.slice(&data, &mut slice);
            assert_eq!(ok, u64_of(&s[1]) == 1, "header {idx} slice {si}");
            assert_eq!(
                slice.slice_type as u64,
                u64_of(&s[2]),
                "header {idx} slice {si} type"
            );
            assert_eq!(
                u64::from(slice.reference_frame),
                u64_of(&s[3]),
                "header {idx} slice {si} ref"
            );
            if s.len() > 4 {
                let mut buf = data.clone();
                let r = bs.slice_set_reference_frame(&mut buf, u64_of(&s[4]) as u32);
                assert_eq!(r, u64_of(&s[5]) == 1, "header {idx} slice {si} set ref");
                assert_eq!(buf, b64(&s[6]), "header {idx} slice {si} rewritten");
            }
            slices += 1;
        }
    }
    assert!(slices > 500);
}
