//! Presentation start of a media segment on the 90 kHz MPEG-TS clock.
//!
//! HLS WebVTT maps cue times to that clock through `X-TIMESTAMP-MAP`, while
//! the remuxed output starts at zero. The first media segment's start is the
//! zero point the sidecar subtitles have to be shifted to.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

const TS_PACKET: usize = 188;
/// How much of a segment is scanned for its first timestamps.
const SCAN_LIMIT: u64 = 8 * 1024 * 1024;
const MPEGTS_CLOCK: u128 = 90_000;
const MPEGTS_MODULO: u64 = 1u64 << 33;

/// The earliest presentation time in `segment` (MPEG-TS PES or fragmented
/// MP4 with its `init` map), as 33-bit 90 kHz ticks.
pub(crate) fn media_start_ticks(segment: &Path, init: Option<&Path>) -> Option<u64> {
    let data = read_prefix(segment)?;
    if data.len() >= TS_PACKET && data[0] == 0x47 {
        return ts_start(&data);
    }
    let timescales = match init {
        Some(init) => track_timescales(&read_prefix(init)?),
        None => HashMap::new(),
    };
    // A self-initializing segment carries its own moov.
    let timescales = if timescales.is_empty() {
        track_timescales(&data)
    } else {
        timescales
    };
    fmp4_start(&data, &timescales)
}

fn read_prefix(path: &Path) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(SCAN_LIMIT)
        .read_to_end(&mut data)
        .ok()?;
    Some(data)
}

/// Minimum PTS over the audio/video PES packets of a TS segment. Values are
/// compared relative to the first one so a 33-bit wrap inside the segment does
/// not pick the wrong minimum.
fn ts_start(data: &[u8]) -> Option<u64> {
    ts_clock_range(data).map(|(start, _)| start)
}

/// First PTS and the span of the PES timestamps in this sample, in 90 kHz ticks.
pub(super) fn ts_clock_range(data: &[u8]) -> Option<(u64, u64)> {
    let mut first: Option<u64> = None;
    let mut earliest: i64 = 0;
    let mut latest: i64 = 0;
    for packet in data.as_chunks::<TS_PACKET>().0 {
        if packet[0] != 0x47 || packet[1] & 0x40 == 0 {
            continue;
        }
        let adaptation = (packet[3] >> 4) & 0x3;
        let mut offset = 4usize;
        if adaptation & 0x2 != 0 {
            offset += 1 + usize::from(packet[4]);
        }
        if adaptation & 0x1 == 0 || offset + 14 > TS_PACKET {
            continue;
        }
        let pes = &packet[offset..];
        if pes[..3] != [0, 0, 1] || !(0xC0..=0xEF).contains(&pes[3]) || pes[7] & 0x80 == 0 {
            continue;
        }
        let Some(pts) = pes_timestamp(&pes[9..14]) else {
            continue;
        };
        match first {
            None => first = Some(pts),
            Some(base) => {
                let delta = wrapped_delta(pts, base);
                earliest = earliest.min(delta);
                latest = latest.max(delta);
            }
        }
    }
    let base = first?;
    Some((
        (base as i64 + earliest).rem_euclid(MPEGTS_MODULO as i64) as u64,
        (latest - earliest) as u64,
    ))
}

fn pes_timestamp(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 5 || bytes[0] & 0x01 == 0 || bytes[2] & 0x01 == 0 || bytes[4] & 0x01 == 0 {
        return None;
    }
    Some(
        (u64::from(bytes[0] >> 1) & 0x07) << 30
            | u64::from(bytes[1]) << 22
            | (u64::from(bytes[2]) >> 1) << 15
            | u64::from(bytes[3]) << 7
            | u64::from(bytes[4]) >> 1,
    )
}

/// `value - base` on the 33-bit clock, in the range of half a wrap.
fn wrapped_delta(value: u64, base: u64) -> i64 {
    let modulo = MPEGTS_MODULO as i64;
    let delta = (value as i64 - base as i64).rem_euclid(modulo);
    if delta > modulo / 2 {
        delta - modulo
    } else {
        delta
    }
}

/// The ISO BMFF boxes directly inside `data`, as (type, body).
fn boxes(data: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes(rest[..4].try_into().ok()?) as u64;
        let kind: &[u8; 4] = rest[4..8].try_into().ok()?;
        let (header, size) = match size32 {
            1 if rest.len() >= 16 => (16usize, u64::from_be_bytes(rest[8..16].try_into().ok()?)),
            0 => (8usize, rest.len() as u64),
            size => (8usize, size),
        };
        let size = usize::try_from(size).ok()?;
        if size < header || size > rest.len() {
            return None;
        }
        let body = &rest[header..size];
        rest = &rest[size..];
        Some((kind, body))
    })
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data)
        .find(|(name, _)| *name == kind)
        .map(|(_, body)| body)
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be_u64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// `track_ID -> timescale` from `moov/trak/{tkhd,mdia/mdhd}`.
fn track_timescales(data: &[u8]) -> HashMap<u32, u32> {
    let mut scales = HashMap::new();
    let Some(moov) = child(data, b"moov") else {
        return scales;
    };
    for (_, trak) in boxes(moov).filter(|(name, _)| *name == b"trak") {
        let id = child(trak, b"tkhd").and_then(|tkhd| {
            let at = if tkhd.first() == Some(&1) { 20 } else { 12 };
            be_u32(tkhd, at)
        });
        let scale = child(trak, b"mdia")
            .and_then(|mdia| child(mdia, b"mdhd"))
            .and_then(|mdhd| {
                let at = if mdhd.first() == Some(&1) { 20 } else { 12 };
                be_u32(mdhd, at)
            });
        if let (Some(id), Some(scale)) = (id, scale.filter(|scale| *scale > 0)) {
            scales.insert(id, scale);
        }
    }
    scales
}

/// Earliest `tfdt` base media decode time of the first `moof`, in 90 kHz ticks.
fn fmp4_start(data: &[u8], timescales: &HashMap<u32, u32>) -> Option<u64> {
    let moof = child(data, b"moof")?;
    boxes(moof)
        .filter(|(name, _)| *name == b"traf")
        .filter_map(|(_, traf)| {
            let track = child(traf, b"tfhd").and_then(|tfhd| be_u32(tfhd, 4))?;
            let scale = *timescales.get(&track)?;
            let tfdt = child(traf, b"tfdt")?;
            let time = if tfdt.first() == Some(&1) {
                be_u64(tfdt, 4)?
            } else {
                u64::from(be_u32(tfdt, 4)?)
            };
            let ticks = u128::from(time) * MPEGTS_CLOCK / u128::from(scale);
            Some((ticks % u128::from(MPEGTS_MODULO)) as u64)
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pes_packet(stream_id: u8, pts: u64) -> Vec<u8> {
        let mut packet = vec![0x47, 0x40, 0x00, 0x10];
        packet.extend([0, 0, 1, stream_id, 0, 0, 0x80, 0x80, 5]);
        packet.extend([
            0x21 | (((pts >> 30) as u8 & 0x07) << 1),
            (pts >> 22) as u8,
            (((pts >> 15) as u8) << 1) | 1,
            (pts >> 7) as u8,
            ((pts as u8) << 1) | 1,
        ]);
        packet.resize(TS_PACKET, 0xFF);
        packet
    }

    #[test]
    fn ts_start_is_the_earliest_pes_timestamp_across_a_wrap() {
        let mut data = pes_packet(0xE0, 900_000);
        data.extend(pes_packet(0xC0, 896_400));
        data.extend(pes_packet(0xE0, 903_600));
        assert_eq!(ts_start(&data), Some(896_400));
        let mut wrapped = pes_packet(0xE0, MPEGTS_MODULO - 1_000);
        wrapped.extend(pes_packet(0xE0, 2_000));
        assert_eq!(ts_start(&wrapped), Some(MPEGTS_MODULO - 1_000));
    }

    #[test]
    fn fmp4_start_scales_tfdt_by_the_track_timescale() {
        fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend(kind);
            out.extend(body);
            out
        }
        let mut tkhd = vec![0u8; 24];
        tkhd[12..16].copy_from_slice(&1u32.to_be_bytes());
        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        let trak = mp4_box(
            b"trak",
            &[
                mp4_box(b"tkhd", &tkhd),
                mp4_box(b"mdia", &mp4_box(b"mdhd", &mdhd)),
            ]
            .concat(),
        );
        let init = mp4_box(b"moov", &trak);
        let mut tfhd = vec![0u8; 8];
        tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
        let mut tfdt = vec![1u8, 0, 0, 0];
        tfdt.extend(480_000u64.to_be_bytes());
        let segment = mp4_box(
            b"moof",
            &mp4_box(
                b"traf",
                &[mp4_box(b"tfhd", &tfhd), mp4_box(b"tfdt", &tfdt)].concat(),
            ),
        );
        assert_eq!(
            fmp4_start(&segment, &track_timescales(&init)),
            Some(900_000)
        );
    }
}
