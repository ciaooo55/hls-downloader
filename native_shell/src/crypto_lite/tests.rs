#[test]
fn every_final_padding_byte_is_validated() {
    let key = [0; 16];
    let ciphertext = [0; 16];
    let cipher = Aes128::new(&key.into());
    let mut block = ciphertext.into();
    cipher.decrypt_block(&mut block);
    let decrypted: [u8; 16] = block.into();
    for pad in 1..=16 {
        let mut iv = decrypted;
        for byte in &mut iv[16 - pad..] {
            *byte ^= pad as u8;
        }
        assert_eq!(
            super::decrypt_aes128_cbc_pkcs7(&key, &iv, &ciphertext)
                .unwrap()
                .len(),
            16 - pad
        );
        for index in 16 - pad..15 {
            iv[index] ^= 1;
            assert!(super::decrypt_aes128_cbc_pkcs7(&key, &iv, &ciphertext).is_err());
            iv[index] ^= 1;
        }
    }
}

use super::*;

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "hex input must be even");
    (0..text.len() / 2)
        .map(|index| {
            let byte = &text[index * 2..index * 2 + 2];
            u8::from_str_radix(byte, 16).unwrap_or_else(|_| panic!("bad hex {byte}"))
        })
        .collect()
}

#[test]
fn aes128_cbc_rejects_bad_shapes_before_touching_the_cipher() {
    assert!(decrypt_aes128_cbc_pkcs7(&[0u8; 15], &[0u8; 16], &[0u8; 16]).is_err());
    assert!(decrypt_aes128_cbc_pkcs7(&[0u8; 16], &[0u8; 15], &[0u8; 16]).is_err());
    assert!(decrypt_aes128_cbc_pkcs7(&[0u8; 16], &[0u8; 16], &[]).is_err());
    assert!(decrypt_aes128_cbc_pkcs7(&[0u8; 16], &[0u8; 16], &[0u8; 17]).is_err());
}

#[test]
fn streaming_cbc_preserves_bytes_across_every_block_boundary() {
    // Independently produced with .NET AES/CBC/PKCS7, key 00..0f, IV 10..1f.
    let ciphertext = unhex(concat!(
        "954f64f2e4e86e9eee82d20216684899a93b9ddb22e8ab104c61e728831d6d5a",
        "1f51afc19343249ef3b4495be12dc4f3e0b296f5c91be273a66c1216a66da5fd",
        "24dbfbf2953d5862f57436198ada0a43e14e1630c58f3e0af2b02aff4bbfc25c"
    ));
    let key: Vec<u8> = (0..16).collect();
    let iv: Vec<u8> = (16..32).collect();
    let expected: Vec<u8> = (0..80).collect();
    for chunk_size in 1..=33 {
        let mut writer = Aes128CbcWriter::new(Vec::new(), &key, &iv).unwrap();
        for chunk in ciphertext.chunks(chunk_size) {
            writer.write_all(chunk).unwrap();
            writer.write_all(&[]).unwrap();
        }
        assert_eq!(
            writer.finish().unwrap(),
            expected,
            "chunk size {chunk_size}"
        );
    }
    for invalid in [&ciphertext[..95], &ciphertext[..80]] {
        let mut writer = Aes128CbcWriter::new(Vec::new(), &key, &iv).unwrap();
        writer.write_all(invalid).unwrap();
        assert!(writer.finish().is_err());
    }
}

#[test]
fn aes128_cbc_rejects_invalid_pkcs7_padding() {
    // FIPS-197 Appendix B ciphertext decrypts to ...e0370734, whose last byte
    // 0x34 is not a legal PKCS7 pad length, so the wrapper must refuse it
    // instead of handing HLS a silently mis-framed segment.
    let error = decrypt_aes128_cbc_pkcs7(
        &unhex("2b7e151628aed2a6abf7158809cf4f3c"),
        &[0u8; 16],
        &unhex("3925841d02dc09fbdc118597196a0b32"),
    )
    .expect_err("invalid padding must be rejected");
    assert!(error.contains("padding"), "{error}");
}

// The upper bound of the pad check is the boundary that matters: a plaintext
// whose length is an exact multiple of 16 gets a *full* pad block, so `pad == 16`
// must be accepted.  Writing `pad >= 16` instead of `pad > 16` would reject every
// such HLS segment.  FIPS-197 Appendix B block decrypts to
// 3243f6a8885a308d313198a2e0370734, so XOR that with the all-0x10 pad block to
// get the IV that makes this ciphertext decrypt to a full pad block.
#[test]
fn aes128_cbc_accepts_a_full_block_of_pkcs7_padding() {
    let key = unhex("2b7e151628aed2a6abf7158809cf4f3c");
    let iv = unhex("2253e6b8984a209d212188b2f0271724");
    let plain = decrypt_aes128_cbc_pkcs7(&key, &iv, &unhex("3925841d02dc09fbdc118597196a0b32"))
        .expect("a full pad block must be accepted");
    assert!(
        plain.is_empty(),
        "pad == 16 must strip the whole block: {plain:?}"
    );
}

#[test]
fn sha256_empty_matches_known_vector() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn sha256_hasher_matches_one_shot() {
    let mut hasher = Sha256::new();
    hasher.update(b"abc");
    hasher.update(b"def");
    assert_eq!(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
        sha256_hex(b"abcdef")
    );
}

// BT piece 校验（SHA-1）
// 与任务校验和（SHA-256）都依赖它。下面用 Python hashlib 生成的已知答案向量，
// 覆盖 55/56/57/63/64/65/119/120 这些块边界长度。
fn pattern(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| ((index * 31 + 7) % 256) as u8)
        .collect()
}

const SHA256_ONE_SHOT: &[(usize, &str)] = &[
    (
        0,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    ),
    (
        1,
        "ca358758f6d27e6cf45272937977a748fd88391db679ceda7dc7bf1f005ee879",
    ),
    (
        2,
        "140d811b81973993df99b8b1742b383ab83f6f52bf7af850812e7bba02ff11da",
    ),
    (
        3,
        "647674a296197442f518bcca323ec605dd8d098b2d4f22ee1fdcdd2bb753a189",
    ),
    (
        31,
        "5e5f9fa56d6337115e86a2508477e87c7d5296d0b0743ecfde2d0caeed2db37d",
    ),
    (
        32,
        "8e889f10b21cdd1b3ad72f740317a827d76e1b5b3f721e33c566f06d1deff8ea",
    ),
    (
        55,
        "8aa994584139d128848eeebc4e815639ba5ab6e6e39574195a63ac4f14f7c43b",
    ),
    (
        56,
        "ad574708f75c044c9b85de64cb568ee7711ff4f36448c6242f053ba8f6cc2b63",
    ),
    (
        57,
        "5b46e502092be01b1100193e089fdda95638c12e19a1d24f308eb2c3d3ae849d",
    ),
    (
        63,
        "280ed3e8ff1df845b2e7dfe6ac6cee817bef20e783cc65abc41b818b4d2fe076",
    ),
    (
        64,
        "c6ab9724ade5b6a7a1edfffb12f3aa9181351355af8fd08c919952ad211339dd",
    ),
    (
        65,
        "788367c73c7ddf4c53f65e68cc0d943e6227ab55b0e78ba63ace822b1c6301c0",
    ),
    (
        111,
        "dd1413178fb627f9abbc041ffe39c44aa7aaa0e2e6d2ca5c4528ac7073a2da45",
    ),
    (
        119,
        "3d610547d68216dedf7435a4fb6260353911f6b3fd3f18805ddb8be285d726fe",
    ),
    (
        120,
        "1f80156a804cb7862ad113e8200e9d74499723e7c7854d5f48776d3148e09656",
    ),
    (
        127,
        "192409cd280e14b743642ad1343fbd3e82d9305de72c078117745a679210cc3d",
    ),
    (
        128,
        "cc548ca2dec1f6fe4f58b2e27aa9c7521607df1130d140b55a4dad0665302356",
    ),
    (
        129,
        "81e89a7b2911aaa7795f9e3d4910cb47d6cd2b00d83b8399481527261a1a7519",
    ),
    (
        191,
        "2a30958d124d569d0a4832c608c772181557edbae684ff368be6592d3bf500c7",
    ),
    (
        192,
        "6e3a9b4ecba7af3a46e4f5c90fe02c99b5715144444b38049a42ac8313b30346",
    ),
    (
        200,
        "44cae5223d431caed4a9e32271d6abf17c3f2f4abac45fcdb48a99fcc6072a09",
    ),
];

#[test]
fn sha256_matches_known_answers_across_block_boundaries() {
    for (length, expected) in SHA256_ONE_SHOT {
        assert_eq!(sha256_hex(&pattern(*length)), *expected, "length {length}");
    }
}

const STREAMING_CASES: &[(usize, usize, &str)] = &[
    (
        0,
        1,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    ),
    (
        1,
        1,
        "ca358758f6d27e6cf45272937977a748fd88391db679ceda7dc7bf1f005ee879",
    ),
    (
        55,
        1,
        "8aa994584139d128848eeebc4e815639ba5ab6e6e39574195a63ac4f14f7c43b",
    ),
    (
        55,
        7,
        "8aa994584139d128848eeebc4e815639ba5ab6e6e39574195a63ac4f14f7c43b",
    ),
    (
        56,
        1,
        "ad574708f75c044c9b85de64cb568ee7711ff4f36448c6242f053ba8f6cc2b63",
    ),
    (
        56,
        7,
        "ad574708f75c044c9b85de64cb568ee7711ff4f36448c6242f053ba8f6cc2b63",
    ),
    (
        57,
        1,
        "5b46e502092be01b1100193e089fdda95638c12e19a1d24f308eb2c3d3ae849d",
    ),
    (
        57,
        7,
        "5b46e502092be01b1100193e089fdda95638c12e19a1d24f308eb2c3d3ae849d",
    ),
    (
        63,
        1,
        "280ed3e8ff1df845b2e7dfe6ac6cee817bef20e783cc65abc41b818b4d2fe076",
    ),
    (
        63,
        63,
        "280ed3e8ff1df845b2e7dfe6ac6cee817bef20e783cc65abc41b818b4d2fe076",
    ),
    (
        64,
        1,
        "c6ab9724ade5b6a7a1edfffb12f3aa9181351355af8fd08c919952ad211339dd",
    ),
    (
        64,
        63,
        "c6ab9724ade5b6a7a1edfffb12f3aa9181351355af8fd08c919952ad211339dd",
    ),
    (
        64,
        64,
        "c6ab9724ade5b6a7a1edfffb12f3aa9181351355af8fd08c919952ad211339dd",
    ),
    (
        65,
        1,
        "788367c73c7ddf4c53f65e68cc0d943e6227ab55b0e78ba63ace822b1c6301c0",
    ),
    (
        65,
        64,
        "788367c73c7ddf4c53f65e68cc0d943e6227ab55b0e78ba63ace822b1c6301c0",
    ),
    (
        65,
        65,
        "788367c73c7ddf4c53f65e68cc0d943e6227ab55b0e78ba63ace822b1c6301c0",
    ),
    (
        119,
        1,
        "3d610547d68216dedf7435a4fb6260353911f6b3fd3f18805ddb8be285d726fe",
    ),
    (
        119,
        64,
        "3d610547d68216dedf7435a4fb6260353911f6b3fd3f18805ddb8be285d726fe",
    ),
    (
        119,
        65,
        "3d610547d68216dedf7435a4fb6260353911f6b3fd3f18805ddb8be285d726fe",
    ),
    (
        120,
        1,
        "1f80156a804cb7862ad113e8200e9d74499723e7c7854d5f48776d3148e09656",
    ),
    (
        120,
        64,
        "1f80156a804cb7862ad113e8200e9d74499723e7c7854d5f48776d3148e09656",
    ),
    (
        129,
        1,
        "81e89a7b2911aaa7795f9e3d4910cb47d6cd2b00d83b8399481527261a1a7519",
    ),
    (
        129,
        65,
        "81e89a7b2911aaa7795f9e3d4910cb47d6cd2b00d83b8399481527261a1a7519",
    ),
    (
        200,
        1,
        "44cae5223d431caed4a9e32271d6abf17c3f2f4abac45fcdb48a99fcc6072a09",
    ),
    (
        200,
        64,
        "44cae5223d431caed4a9e32271d6abf17c3f2f4abac45fcdb48a99fcc6072a09",
    ),
];

#[test]
fn sha256_hasher_matches_known_answers_for_every_chunk_boundary() {
    for (length, chunk, expected) in STREAMING_CASES {
        let data = pattern(*length);
        let mut hasher = Sha256::new();
        for piece in data.chunks(*chunk) {
            hasher.update(piece);
        }
        let digest = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(digest, *expected, "length {length} chunk {chunk}");
    }
}
