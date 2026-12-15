//! Versioned named-pipe transport for the single resident v7 Core.
//!
//! Native Messaging and native UI must not open SQLite independently in the
//! final product. They connect to this service using a bounded little-endian
//! length frame carrying versioned JSON.

use crate::{V7_PROTOCOL_NAME, V7_PROTOCOL_VERSION};
pub use hls_protocol::ipc::*;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::time::Duration;

mod client;
#[cfg(windows)]
mod pipe;
mod server;

pub use client::*;
#[cfg(windows)]
use pipe::*;
pub use server::*;

const V7_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(15);

pub fn v7_pipe_name() -> String {
    std::env::var("HLS_V7_PIPE").unwrap_or_else(|_| V7_PIPE_NAME.to_string())
}

/// Loopback TCP is the test/Linux transport. The Windows product talks on the
/// named pipe unless the v7 loopback environment opts back in.
pub fn tcp_loopback_enabled() -> bool {
    if cfg!(not(windows)) {
        return true;
    }
    std::env::var_os("HLS_V7_CORE_TCP").is_some() || std::env::var_os("HLS_V7_CORE_BIND").is_some()
}

pub fn read_message<T: for<'de> Deserialize<'de>>(
    reader: &mut impl Read,
) -> Result<Option<T>, String> {
    let mut header = [0u8; 4];
    let mut read = 0;
    while read < header.len() {
        let count = reader
            .read(&mut header[read..])
            .map_err(|error| format!("Core pipe read header: {error}"))?;
        if count == 0 {
            return if read == 0 {
                Ok(None)
            } else {
                Err("Core pipe closed in frame header".into())
            };
        }
        read += count;
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > V7_PIPE_MAX_FRAME {
        return Err("Core pipe frame too large".into());
    }
    let mut payload = vec![0u8; length];
    reader
        .read_exact(&mut payload)
        .map_err(|error| format!("Core pipe read payload: {error}"))?;
    let mut frame = header.to_vec();
    frame.extend_from_slice(&payload);
    decode_message(&frame).map(Some)
}

pub fn write_message<T: Serialize>(writer: &mut impl Write, message: &T) -> Result<(), String> {
    writer
        .write_all(&encode_message(message)?)
        .and_then(|_| writer.flush())
        .map_err(|error| format!("Core pipe write: {error}"))
}

#[cfg(windows)]
fn checked_wide(value: &str) -> Result<Vec<u16>, &'static str> {
    if value.is_empty() || value.contains('\0') {
        return Err("pipe name is empty or contains interior NUL");
    }
    use std::os::windows::ffi::OsStrExt;
    Ok(std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect())
}

pub fn hello_request() -> CorePipeRequest {
    CorePipeRequest::Hello {
        protocol: V7_PROTOCOL_NAME.into(),
        version: V7_PROTOCOL_VERSION,
    }
}

pub const V7_TCP_PORT: u16 = 18765;

#[cfg(test)]
mod tests;
