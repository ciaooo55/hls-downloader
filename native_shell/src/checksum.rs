//! Whole-file digest check before a download is published.

use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    Md5,
    Sha1,
    Sha256,
}

impl Algorithm {
    pub fn label(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationResult {
    pub algorithm: String,
    pub expected: String,
    pub actual: String,
    pub verified: bool,
}

pub fn parse_checksum(value: &str) -> Option<(Algorithm, String)> {
    let text = value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase();
    if text.is_empty() {
        return None;
    }
    let (algo, rest) = if let Some(rest) = text.strip_prefix("sha256:") {
        (Algorithm::Sha256, rest)
    } else if let Some(rest) = text.strip_prefix("sha-256:") {
        (Algorithm::Sha256, rest)
    } else if let Some(rest) = text.strip_prefix("sha1:") {
        (Algorithm::Sha1, rest)
    } else if let Some(rest) = text.strip_prefix("sha-1:") {
        (Algorithm::Sha1, rest)
    } else if let Some(rest) = text.strip_prefix("md5:") {
        (Algorithm::Md5, rest)
    } else if text.len() == 64 && is_hex(&text) {
        (Algorithm::Sha256, text.as_str())
    } else if text.len() == 40 && is_hex(&text) {
        (Algorithm::Sha1, text.as_str())
    } else if text.len() == 32 && is_hex(&text) {
        (Algorithm::Md5, text.as_str())
    } else {
        return None;
    };
    let digest = rest.replace([':', ' '], "");
    let expected_len = match algo {
        Algorithm::Md5 => 32,
        Algorithm::Sha1 => 40,
        Algorithm::Sha256 => 64,
    };
    if digest.len() != expected_len || !is_hex(&digest) {
        return None;
    }
    Some((algo, digest))
}

pub fn hash_file(path: &Path, algorithm: Algorithm) -> Result<String, String> {
    let mut file = File::open(path).map_err(|error| format!("open for checksum: {error}"))?;
    let mut buffer = [0u8; 64 * 1024];
    match algorithm {
        Algorithm::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let count = file
                    .read(&mut buffer)
                    .map_err(|error| format!("read for checksum: {error}"))?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
            }
            Ok(hex::encode(hasher.finalize()))
        }
        Algorithm::Sha1 => {
            let mut hasher = Sha1::new();
            loop {
                let count = file
                    .read(&mut buffer)
                    .map_err(|error| format!("read for checksum: {error}"))?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
            }
            Ok(hex::encode(hasher.finalize()))
        }
        Algorithm::Md5 => {
            let mut hasher = md5::Context::new();
            loop {
                let count = file
                    .read(&mut buffer)
                    .map_err(|error| format!("read for checksum: {error}"))?;
                if count == 0 {
                    break;
                }
                hasher.consume(&buffer[..count]);
            }
            Ok(format!("{:x}", hasher.finalize()))
        }
    }
}

pub fn verify_file(path: &Path, expected: &str) -> Result<(), String> {
    let Some(result) = verify_file_result(path, expected)? else {
        return Ok(());
    };
    if result.verified {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch: expected {}, got {}",
            result.expected, result.actual
        ))
    }
}

pub fn verify_file_result(
    path: &Path,
    expected: &str,
) -> Result<Option<VerificationResult>, String> {
    let normalized = expected.trim().trim_matches('"').trim_matches('\'').trim();
    if normalized.is_empty() {
        return Ok(None);
    }
    let (algorithm, want) = parse_checksum(expected)
        .ok_or_else(|| "checksum format is malformed or unsupported".to_string())?;
    let actual = hash_file(path, algorithm)?;
    Ok(Some(VerificationResult {
        algorithm: algorithm.label().into(),
        verified: actual == want,
        expected: want,
        actual,
    }))
}

fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_prefixed_and_bare_digests() {
        assert_eq!(
            parse_checksum(
                "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            )
            .unwrap()
            .0,
            Algorithm::Sha256
        );
        assert_eq!(
            parse_checksum("d41d8cd98f00b204e9800998ecf8427e")
                .unwrap()
                .0,
            Algorithm::Md5
        );
    }

    #[test]
    fn rejects_prefixed_digests_with_wrong_lengths() {
        assert!(parse_checksum("md5:abcd").is_none());
        assert!(parse_checksum("sha1:abcd").is_none());
        assert!(parse_checksum("sha256:abcd").is_none());
    }

    #[test]
    fn verifies_empty_sha256_file() {
        let dir = std::env::temp_dir().join("v6-checksum-empty");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("empty.bin");
        std::fs::write(&path, b"").unwrap();
        verify_file(
            &path,
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_checksum_remains_optional() {
        let dir = std::env::temp_dir().join("v7-checksum-optional");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("a.bin");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(verify_file_result(&path, "   ").unwrap(), None);
        assert_eq!(verify_file_result(&path, "\"\"").unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn malformed_non_empty_checksum_fails_closed() {
        let dir = std::env::temp_dir().join("v7-checksum-malformed");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("a.bin");
        std::fs::write(&path, b"abc").unwrap();
        for checksum in ["garbage", "sha512:abcd", "sha256:not-hex"] {
            let error = verify_file_result(&path, checksum).unwrap_err();
            assert!(error.contains("malformed or unsupported"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sha1_file_hash_streams_across_read_boundaries() {
        let dir = std::env::temp_dir().join("v7-checksum-sha1-stream");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("large.bin");
        let data = (0..(64 * 1024 + 257))
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(&path, &data).unwrap();
        assert_eq!(
            hash_file(&path, Algorithm::Sha1).unwrap(),
            hex::encode(Sha1::digest(&data))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn md5_empty_matches_known_vector() {
        let dir = std::env::temp_dir().join("v6-checksum-md5");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("empty.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"").unwrap();
        assert_eq!(
            hash_file(&path, Algorithm::Md5).unwrap(),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mismatch_fails_closed() {
        let dir = std::env::temp_dir().join("v6-checksum-bad");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("a.bin");
        std::fs::write(&path, b"abc").unwrap();
        let error = verify_file(&path, "md5:d41d8cd98f00b204e9800998ecf8427e").unwrap_err();
        assert!(error.contains("mismatch"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
