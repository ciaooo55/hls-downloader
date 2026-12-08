//! Streaming HLS CBC output and digest formatting using RustCrypto implementations.

use aes::{
    cipher::{BlockCipherDecrypt, KeyInit},
    Aes128,
};
use sha2::{Digest, Sha256};
use std::io::{self, Write};

/// Holds the last ciphertext block until finish validates its PKCS7 padding.
/// Callers must not publish the output before finish succeeds.
pub(crate) struct Aes128CbcWriter<W> {
    writer: W,
    cipher: Aes128,
    previous: [u8; 16],
    pending: [u8; 16],
    filled: usize,
}

impl<W: Write> Aes128CbcWriter<W> {
    pub(crate) fn new(writer: W, key: &[u8], iv: &[u8]) -> io::Result<Self> {
        let (Ok(key), Ok(previous)) = (<[u8; 16]>::try_from(key), <[u8; 16]>::try_from(iv)) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AES-128 key/IV must be 16 bytes",
            ));
        };
        Ok(Self {
            writer,
            cipher: Aes128::new(&key.into()),
            previous,
            pending: [0; 16],
            filled: 0,
        })
    }

    fn decrypt_pending(&self) -> [u8; 16] {
        let mut encrypted = self.pending.into();
        self.cipher.decrypt_block(&mut encrypted);
        let mut block: [u8; 16] = encrypted.into();
        for (byte, previous) in block.iter_mut().zip(self.previous) {
            *byte ^= previous;
        }
        block
    }

    pub(crate) fn finish(mut self) -> io::Result<W> {
        if self.filled != 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AES-128 ciphertext must be a multiple of 16 bytes",
            ));
        }
        let block = self.decrypt_pending();
        let pad = block[15] as usize;
        // Read every byte of the final block regardless of the first mismatch.
        let mut mismatch = 0u8;
        for (index, byte) in block.iter().rev().enumerate() {
            let mask = 0u8.wrapping_sub(u8::from(index < pad));
            mismatch |= (byte ^ block[15]) & mask;
        }
        if !(1..=16).contains(&pad) || mismatch != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PKCS7 padding",
            ));
        }
        self.writer.write_all(&block[..16 - pad])?;
        Ok(self.writer)
    }
}

impl<W: Write> Write for Aes128CbcWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if self.filled == 16 {
            let block = self.decrypt_pending();
            self.writer.write_all(&block)?;
            self.previous = self.pending;
            self.filled = 0;
        }
        let count = bytes.len().min(16 - self.filled);
        self.pending[self.filled..self.filled + count].copy_from_slice(&bytes[..count]);
        self.filled += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[cfg(test)]
pub fn decrypt_aes128_cbc_pkcs7(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    let mut writer =
        Aes128CbcWriter::new(Vec::new(), key, iv).map_err(|error| error.to_string())?;
    writer.write_all(data).map_err(|error| error.to_string())?;
    writer.finish().map_err(|error| error.to_string())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests;
