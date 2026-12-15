//! Central-directory preview only; never decompresses or executes an entry.
//! Layout: PKWARE APPNOTE 6.3.10, sections 4.3.12–4.3.16 and 4.5.3.
use crate::{TaskSpec, ZipEntryPreview, ZipPreview};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use zip::read::{ArchiveOffset, Config};
use zip::unstable::format::blocks::{
    Zip32CentralDirectoryEnd, Zip64CentralDirectoryEndLocator, ZipCentralEntryBlock,
};
use zip::unstable::read::ZipIterable;
use zip::unstable::LittleEndianReadExt;
use zip::HasZipMetadata;

const TAIL: u64 = 65535 + 22 + 20;
const MAX_METADATA: u64 = 4 * 1024 * 1024;
const MAX_ENTRIES: u64 = 10_000;
const CORRUPT: &str = "ZIP 目录损坏、加密或格式不受支持";

struct Source {
    file: Option<File>,
    spec: Option<TaskSpec>,
    total: u64,
    tail: Vec<u8>,
    read: u64,
    modified: Option<std::time::SystemTime>,
}

impl Source {
    fn open(path: &str, spec: Option<TaskSpec>) -> Result<Self, String> {
        if let Some(mut spec) = spec {
            let response = crate::http_engine::read_metadata(
                &spec,
                Some(&format!("bytes=-{TAIL}")),
                TAIL,
                None,
            )?;
            let (start, end, total) = response.range.ok_or(CORRUPT)?;
            let total = total.ok_or(CORRUPT)?;
            if end.checked_add(1) != Some(total)
                || start != total.saturating_sub(TAIL)
                || response.body.len() as u64 != total - start
            {
                return Err(CORRUPT.into());
            }
            spec.etag = response.etag;
            spec.last_modified = response.last_modified;

            let read = response.body.len() as u64;
            Ok(Self {
                file: None,
                spec: Some(spec),
                total,
                tail: response.body,
                read,
                modified: None,
            })
        } else {
            let mut file = File::open(path).map_err(|_| "无法打开本地 ZIP")?;
            let metadata = file.metadata().map_err(|_| CORRUPT)?;
            let total = metadata.len();
            let modified = metadata.modified().ok();
            let length = total.min(TAIL);
            file.seek(SeekFrom::Start(total - length))
                .map_err(|_| CORRUPT)?;
            let mut tail = vec![0; length as usize];
            file.read_exact(&mut tail).map_err(|_| CORRUPT)?;
            Ok(Self {
                file: Some(file),
                spec: None,
                total,
                tail,
                read: length,
                modified,
            })
        }
    }

    fn bytes(&mut self, offset: u64, length: u64) -> Result<Vec<u8>, String> {
        let end = offset.checked_add(length).ok_or(CORRUPT)?;
        if end > self.total {
            return Err(CORRUPT.into());
        }
        if length == 0 {
            return Ok(Vec::new());
        }
        let tail_start = self.total - self.tail.len() as u64;
        if offset >= tail_start {
            return Ok(
                self.tail[(offset - tail_start) as usize..(end - tail_start) as usize].to_vec(),
            );
        }
        if length > MAX_METADATA || self.read.saturating_add(length) > MAX_METADATA {
            return Err("ZIP 元数据超过 4 MiB 上限".into());
        }
        let bytes = if let Some(file) = &mut self.file {
            file.seek(SeekFrom::Start(offset)).map_err(|_| CORRUPT)?;
            let mut data = vec![0; length as usize];
            file.read_exact(&mut data).map_err(|_| CORRUPT)?;
            data
        } else {
            let spec = self.spec.as_ref().ok_or(CORRUPT)?;
            if (spec.etag.is_empty() || spec.etag.starts_with("W/"))
                && spec.last_modified.is_empty()
            {
                return Err("远程 ZIP 没有可靠的资源标识，请完整下载后预览".into());
            }
            let response = crate::http_engine::read_metadata(
                spec,
                Some(&format!("bytes={offset}-{}", end - 1)),
                length,
                None,
            )?;
            if response.range != Some((offset, end - 1, Some(self.total)))
                || response.body.len() as u64 != length
            {
                return Err("远程 ZIP 范围或资源长度已变化".into());
            }
            response.body
        };
        self.read += length;
        Ok(bytes)
    }
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, String> {
    Ok(u16::from_le_bytes(
        b.get(at..at + 2)
            .ok_or(CORRUPT)?
            .try_into()
            .map_err(|_| CORRUPT)?,
    ))
}
fn u32_at(b: &[u8], at: usize) -> Result<u32, String> {
    Ok(u32::from_le_bytes(
        b.get(at..at + 4)
            .ok_or(CORRUPT)?
            .try_into()
            .map_err(|_| CORRUPT)?,
    ))
}
fn u64_at(b: &[u8], at: usize) -> Result<u64, String> {
    Ok(u64::from_le_bytes(
        b.get(at..at + 8)
            .ok_or(CORRUPT)?
            .try_into()
            .map_err(|_| CORRUPT)?,
    ))
}

pub(crate) fn preview(path: &str, spec: Option<TaskSpec>) -> Result<ZipPreview, String> {
    preview_source(Source::open(path, spec)?)
}

fn preview_source(mut source: Source) -> Result<ZipPreview, String> {
    let tail = &source.tail;
    let (eocd, footer) = (0..tail.len().saturating_sub(21))
        .rev()
        .filter(|&at| tail.get(at..at + 4) == Some(b"PK\x05\x06"))
        .find_map(|at| {
            let mut record = &tail[at..];
            let footer = Zip32CentralDirectoryEnd::parse(&mut record).ok()?;
            record.is_empty().then_some((at, footer))
        })
        .ok_or(CORRUPT)?;
    let eocd_offset = source.total - tail.len() as u64 + eocd as u64;
    let disk_number = footer.disk_number;
    let cd_start_disk = footer.disk_with_central_directory;
    if (disk_number != 0 && disk_number != 0xffff)
        || (cd_start_disk != 0 && cd_start_disk != 0xffff)
    {
        return Err("不支持分卷 ZIP 预览".into());
    }
    let mut count = u64::from(footer.number_of_files);
    if u64::from(footer.number_of_files_on_this_disk) != count {
        return Err(CORRUPT.into());
    }
    let mut size = u64::from(footer.central_directory_size);
    let mut offset = u64::from(footer.central_directory_offset);
    let zip64 = disk_number == 0xffff
        || cd_start_disk == 0xffff
        || footer.may_be_zip64()
        || eocd >= 20 && tail.get(eocd - 20..eocd - 16) == Some(b"PK\x06\x07");
    let mut directory_end = eocd_offset;
    if zip64 {
        let locator = source.bytes(eocd_offset.checked_sub(20).ok_or(CORRUPT)?, 20)?;
        let locator = Zip64CentralDirectoryEndLocator::parse(&mut locator.as_slice())
            .map_err(|_| "不支持分卷或损坏的 ZIP64")?;
        if locator.disk_with_central_directory != 0 || locator.number_of_disks != 1 {
            return Err("不支持分卷或损坏的 ZIP64".into());
        }
        let record_offset = locator.end_of_central_directory_offset;
        let record = source.bytes(record_offset, 56)?;
        if record.get(..4) != Some(b"PK\x06\x06")
            || u64_at(&record, 4)? < 44
            || record_offset
                .checked_add(12)
                .and_then(|n| n.checked_add(u64_at(&record, 4).ok()?))
                != eocd_offset.checked_sub(20)
            || u32_at(&record, 16)? != 0
            || u32_at(&record, 20)? != 0
            || u64_at(&record, 24)? != u64_at(&record, 32)?
        {
            return Err(CORRUPT.into());
        }
        count = u64_at(&record, 32)?;
        size = u64_at(&record, 40)?;
        offset = u64_at(&record, 48)?;
        directory_end = record_offset;
    }
    if count > MAX_ENTRIES {
        return Err("ZIP 条目超过 10000 项预览上限".into());
    }
    if size > MAX_METADATA {
        return Err("ZIP 目录超过 4 MiB 预览上限".into());
    }
    if offset.checked_add(size).is_none_or(|n| n > directory_end) || (count == 0 && size != 0) {
        return Err(CORRUPT.into());
    }
    let directory = source.bytes(offset, size)?;
    let entries = parse_directory(&directory, count)?;
    if let Some(file) = &source.file {
        let current = file.metadata().map_err(|_| CORRUPT)?;
        if current.len() != source.total
            || source
                .modified
                .is_some_and(|stamp| current.modified().ok() != Some(stamp))
        {
            return Err("预览期间 ZIP 文件已变化".into());
        }
    }
    if serde_json::to_vec(&entries).map_err(|_| CORRUPT)?.len() > 3 * 1024 * 1024 {
        return Err("ZIP 目录展示数据超过 3 MiB 上限".into());
    }
    Ok(ZipPreview {
        entries,
        archive_bytes: source.total,
        metadata_bytes_read: source.read,
        zip64,
    })
}

fn parse_directory(bytes: &[u8], count: u64) -> Result<Vec<ZipEntryPreview>, String> {
    // Present only the fetched directory to the library: it must never seek into entry payloads.
    let count = u16::try_from(count).map_err(|_| CORRUPT)?;
    let mut metadata = bytes.to_vec();
    Zip32CentralDirectoryEnd {
        disk_number: 0,
        disk_with_central_directory: 0,
        number_of_files_on_this_disk: count,
        number_of_files: count,
        central_directory_size: bytes.len() as u32,
        central_directory_offset: 0,
        zip_file_comment: Box::default(),
    }
    .write(&mut metadata)
    .map_err(|_| CORRUPT)?;
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut archive = ZipIterable::try_new(Cursor::new(metadata), config).map_err(|_| CORRUPT)?;
    if archive.len() != usize::from(count) {
        return Err(CORRUPT.into());
    }

    let mut remaining = bytes;
    let mut entries = Vec::with_capacity(usize::from(count));
    for entry in archive.files().map_err(|_| CORRUPT)? {
        let header = ZipCentralEntryBlock::parse(&mut remaining).map_err(|_| CORRUPT)?;
        let name_len = usize::from(header.file_name_length);
        let extra_end = name_len + usize::from(header.extra_field_length);
        let (fields, rest) = remaining
            .split_at_checked(extra_end + usize::from(header.file_comment_length))
            .ok_or(CORRUPT)?;
        remaining = rest;
        if header.flags & (1 << 13) != 0 {
            return Err("不支持加密 ZIP 目录".into());
        }
        let extras = &fields[name_len..extra_end];
        validate_entry_disk(header, extras)?;
        let entry = entry.map_err(|_| CORRUPT)?;
        let raw_name = &fields[..name_len];
        if [
            header.uncompressed_size,
            header.compressed_size,
            header.offset,
        ]
        .contains(&u32::MAX)
            && !entry.get_metadata().large_file
        {
            return Err(CORRUPT.into());
        }
        let path = if header.flags & (1 << 11) != 0 {
            std::str::from_utf8(raw_name)
                .map_err(|_| CORRUPT)?
                .to_owned()
        } else if let Some(name) = unicode_path(raw_name, extras)? {
            name.to_owned()
        } else {
            decode_cp437(raw_name)
        };
        entries.push(ZipEntryPreview {
            path,
            compressed_bytes: entry.compressed_size(),
            uncompressed_bytes: entry.size(),
            method: header.compression_method,
            encrypted: entry.flags().is_encrypted(),
        });
    }
    // The optional central-directory digital signature is metadata, not an entry.
    if !remaining.is_empty()
        && !(remaining.starts_with(b"PK\x05\x05")
            && 6 + usize::from(u16_at(remaining, 4)?) == remaining.len())
    {
        return Err(CORRUPT.into());
    }
    Ok(entries)
}

// zip does not expose the per-entry disk number from the ZIP64 extra field.
fn validate_entry_disk(header: ZipCentralEntryBlock, mut extras: &[u8]) -> Result<(), String> {
    match header.disk_number {
        0 => return Ok(()),
        u16::MAX => {}
        _ => return Err("不支持分卷 ZIP".into()),
    }
    let offset = 8 * [
        header.uncompressed_size,
        header.compressed_size,
        header.offset,
    ]
    .into_iter()
    .filter(|&value| value == u32::MAX)
    .count();
    while !extras.is_empty() {
        let tag = extras.read_u16_le().map_err(|_| CORRUPT)?;
        let size = extras.read_u16_le().map_err(|_| CORRUPT)?;
        let (data, rest) = extras.split_at_checked(usize::from(size)).ok_or(CORRUPT)?;
        if tag == 1 {
            return match u32_at(data, offset)? {
                0 => Ok(()),
                _ => Err("不支持分卷 ZIP".into()),
            };
        }
        extras = rest;
    }
    Err(CORRUPT.into())
}

// zip discards the Unicode Path version before applying the extra field.
fn unicode_path<'a>(raw_name: &[u8], mut extras: &'a [u8]) -> Result<Option<&'a str>, String> {
    let mut name = None;
    while !extras.is_empty() {
        let tag = extras.read_u16_le().map_err(|_| CORRUPT)?;
        let size = extras.read_u16_le().map_err(|_| CORRUPT)?;
        let (data, rest) = extras.split_at_checked(usize::from(size)).ok_or(CORRUPT)?;
        if tag == 0x7075
            && data.len() >= 5
            && data[0] == 1
            && u32_at(data, 1)? == crc32fast::hash(raw_name)
        {
            name = Some(std::str::from_utf8(&data[5..]).map_err(|_| CORRUPT)?);
        }
        extras = rest;
    }
    Ok(name)
}

fn decode_cp437(name: &[u8]) -> String {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■ ";
    let high: Vec<char> = HIGH.chars().collect();
    name.iter()
        .map(|&b| {
            if b < 128 {
                b as char
            } else {
                high[(b - 128) as usize]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip64_disk_sentinels_require_single_volume_locator_and_record() {
        let mut bytes = vec![0u8; 56 + 20 + 22];
        bytes[..4].copy_from_slice(b"PK\x06\x06");
        bytes[4..12].copy_from_slice(&44u64.to_le_bytes());
        bytes[56..60].copy_from_slice(b"PK\x06\x07");
        bytes[72..76].copy_from_slice(&1u32.to_le_bytes());
        bytes[76..80].copy_from_slice(b"PK\x05\x06");
        bytes[80..84].fill(0xff);
        let source = |tail: Vec<u8>| Source {
            file: None,
            spec: None,
            total: tail.len() as u64,
            tail,
            read: 0,
            modified: None,
        };
        assert!(preview_source(source(bytes.clone())).unwrap().zip64);
        bytes[72] = 2;
        assert!(preview_source(source(bytes)).is_err());
    }

    #[test]
    fn empty_remote_directory_does_not_issue_a_range_request() {
        let mut source = Source {
            file: None,
            spec: Some(TaskSpec::default()),
            total: TAIL + 22,
            tail: vec![0; TAIL as usize],
            read: TAIL,
            modified: None,
        };
        assert!(source.bytes(0, 0).unwrap().is_empty());
        assert_eq!(source.read, TAIL);
        assert!(source.bytes(source.total + 1, 0).is_err());
    }

    #[test]
    fn directory_preserves_utf8_encryption_and_zip64_sizes() {
        let name = "目录/文件.txt".as_bytes();
        let mut directory = vec![0; 46];
        directory[..4].copy_from_slice(b"PK\x01\x02");
        directory[8..10].copy_from_slice(&(0x801u16).to_le_bytes());
        directory[10..12].copy_from_slice(&8u16.to_le_bytes());
        directory[20..28].fill(0xff);
        directory[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        directory[30..32].copy_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(name);
        directory.extend_from_slice(&1u16.to_le_bytes());
        directory.extend_from_slice(&16u16.to_le_bytes());
        directory.extend_from_slice(&9_000_000_000u64.to_le_bytes());
        directory.extend_from_slice(&4_000_000_000u64.to_le_bytes());
        let entries = parse_directory(&directory, 1).unwrap();
        assert_eq!(entries[0].path, "目录/文件.txt");
        assert!(entries[0].encrypted);
        assert_eq!(entries[0].uncompressed_bytes, 9_000_000_000);
        assert_eq!(entries[0].compressed_bytes, 4_000_000_000);
        for end in 0..directory.len() {
            assert!(
                parse_directory(&directory[..end], 1).is_err(),
                "truncated at {end}"
            );
        }
        for offset in [28, 30, 32] {
            let mut corrupt = directory.clone();
            corrupt[offset..offset + 2].fill(0xff);
            assert!(parse_directory(&corrupt, 1).is_err());
        }
    }

    #[test]
    fn directory_preserves_duplicate_names_cp437_and_digital_signature() {
        let name = b"\xc3\xa9.txt";
        let mut entry = vec![0; 46];
        entry[..4].copy_from_slice(b"PK\x01\x02");
        entry[10..12].copy_from_slice(&99u16.to_le_bytes());
        entry[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        entry.extend_from_slice(name);
        let mut directory = entry.repeat(2);
        directory.extend_from_slice(b"PK\x05\x05\x01\x00\x00");
        let entries = parse_directory(&directory, 2).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|entry| entry.path == "├⌐.txt" && entry.method == 99));
    }

    #[test]
    fn directory_ignores_unknown_unicode_path_version() {
        let raw = b"\x82.txt";
        let unicode = "目录.txt".as_bytes();
        let mut entry = vec![0; 46];
        entry[..4].copy_from_slice(b"PK\x01\x02");
        entry[28..30].copy_from_slice(&(raw.len() as u16).to_le_bytes());
        entry[30..32].copy_from_slice(&(9 + unicode.len() as u16).to_le_bytes());
        entry.extend_from_slice(raw);
        entry.extend_from_slice(&0x7075u16.to_le_bytes());
        entry.extend_from_slice(&(5 + unicode.len() as u16).to_le_bytes());
        let version = entry.len();
        entry.push(2);
        entry.extend_from_slice(&crc32fast::hash(raw).to_le_bytes());
        entry.extend_from_slice(unicode);
        assert_eq!(parse_directory(&entry, 1).unwrap()[0].path, "é.txt");

        entry[version] = 1;
        assert_eq!(parse_directory(&entry, 1).unwrap()[0].path, "目录.txt");
    }
}
