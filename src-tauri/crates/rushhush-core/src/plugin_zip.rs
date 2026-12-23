//! Minimal, defensive ZIP reader for `.rhplugin` packages (plus a tiny
//! deterministic writer used by tests and local tooling).
//!
//! Only what the frozen contract allows is supported: a single-disk PKWARE
//! archive without encryption, entries stored with `Stored(0)` or
//! `Deflate(8)`. ZIP64 is rejected (the package limits — 128 MiB / 4096
//! entries — never need it). The central directory is parsed **before** any
//! entry content is read so the safety rules of spec §2.2/§2.3 can be applied
//! without touching the disk.

use std::io::Read;

/// Raw central-directory view of one archive entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    /// Entry name exactly as stored (validated as UTF-8 by the caller).
    pub name_raw: Vec<u8>,
    pub version_made_by: u16,
    pub flags: u16,
    pub method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub external_attr: u32,
    pub local_header_offset: u64,
}

impl ZipEntry {
    /// `true` for directory entries (name ends with `/`).
    pub fn is_dir(&self) -> bool {
        self.name_raw.last() == Some(&b'/')
    }

    /// `true` when the high 16 bits of `external_attr` encode `S_IFLNK`.
    pub fn is_symlink(&self) -> bool {
        ((self.external_attr >> 16) & 0o170000) == 0o120000
    }

    pub fn is_encrypted(&self) -> bool {
        self.flags & 0x1 != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipError {
    /// Structurally broken / unsupported archive.
    Invalid(String),
    /// Entry content exceeded its declared size while reading.
    TooLarge(String),
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

const EOCD_SIG: u32 = 0x0605_4b50;
const CDH_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;

/// Parses the central directory of `data`. `max_entries` bounds the work done
/// on hostile input (callers map overflow to `PLUGIN_PACKAGE_TOO_LARGE`).
pub fn read_central_directory(data: &[u8], max_entries: usize) -> Result<Vec<ZipEntry>, ZipError> {
    let invalid = |m: &str| ZipError::Invalid(m.to_string());
    if data.len() < 22 {
        return Err(invalid("file too short to be a ZIP archive"));
    }
    // Locate the End Of Central Directory record (comment <= 65535 bytes).
    let min_start = data.len().saturating_sub(22 + 0xFFFF);
    let mut eocd = None;
    let mut pos = data.len() - 22;
    loop {
        if u32_at(data, pos) == Some(EOCD_SIG) {
            let comment_len = u16_at(data, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == data.len() {
                eocd = Some(pos);
                break;
            }
        }
        if pos == min_start {
            break;
        }
        pos -= 1;
    }
    let eocd = eocd.ok_or_else(|| invalid("end of central directory not found"))?;
    if eocd >= 20 && u32_at(data, eocd - 20) == Some(ZIP64_LOCATOR_SIG) {
        return Err(invalid("ZIP64 archives are not supported"));
    }
    let disk = u16_at(data, eocd + 4).unwrap_or(1);
    let cd_disk = u16_at(data, eocd + 6).unwrap_or(1);
    let entries_disk = u16_at(data, eocd + 8).unwrap_or(0);
    let entries_total = u16_at(data, eocd + 10).unwrap_or(0);
    let cd_size = u32_at(data, eocd + 12).unwrap_or(0);
    let cd_offset = u32_at(data, eocd + 16).unwrap_or(0);
    if disk != 0 || cd_disk != 0 || entries_disk != entries_total {
        return Err(invalid("multi-disk archives are not supported"));
    }
    if entries_total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err(invalid("ZIP64 archives are not supported"));
    }
    if entries_total as usize > max_entries {
        return Err(ZipError::TooLarge(format!(
            "{entries_total} entries exceed the limit of {max_entries}"
        )));
    }
    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .ok_or_else(|| invalid("central directory overflow"))?;
    if cd_end > eocd {
        return Err(invalid("central directory out of bounds"));
    }

    let mut entries = Vec::with_capacity(entries_total as usize);
    let mut p = cd_start;
    for _ in 0..entries_total {
        if u32_at(data, p) != Some(CDH_SIG) {
            return Err(invalid("bad central directory header"));
        }
        let hdr = data
            .get(p..p + 46)
            .ok_or_else(|| invalid("truncated central directory header"))?;
        let version_made_by = u16_at(hdr, 4).unwrap_or(0);
        let flags = u16_at(hdr, 8).unwrap_or(0);
        let method = u16_at(hdr, 10).unwrap_or(0);
        let crc32 = u32_at(hdr, 16).unwrap_or(0);
        let csize = u32_at(hdr, 20).unwrap_or(0);
        let usize_ = u32_at(hdr, 24).unwrap_or(0);
        let name_len = u16_at(hdr, 28).unwrap_or(0) as usize;
        let extra_len = u16_at(hdr, 30).unwrap_or(0) as usize;
        let comment_len = u16_at(hdr, 32).unwrap_or(0) as usize;
        let start_disk = u16_at(hdr, 34).unwrap_or(0);
        let external_attr = u32_at(hdr, 38).unwrap_or(0);
        let lho = u32_at(hdr, 42).unwrap_or(0);
        if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || lho == 0xFFFF_FFFF || start_disk == 0xFFFF {
            return Err(invalid("ZIP64 entries are not supported"));
        }
        if start_disk != 0 {
            return Err(invalid("multi-disk archives are not supported"));
        }
        let name_start = p + 46;
        let name_raw = data
            .get(name_start..name_start + name_len)
            .ok_or_else(|| invalid("truncated entry name"))?
            .to_vec();
        p = name_start + name_len + extra_len + comment_len;
        if p > cd_end {
            return Err(invalid("central directory entry overruns directory"));
        }
        entries.push(ZipEntry {
            name_raw,
            version_made_by,
            flags,
            method,
            crc32,
            compressed_size: csize as u64,
            uncompressed_size: usize_ as u64,
            external_attr,
            local_header_offset: lho as u64,
        });
    }
    Ok(entries)
}

/// Returns the compressed payload slice of `entry` after validating its local
/// file header (signature, flags, method, name equality, bounds).
pub fn entry_payload<'a>(data: &'a [u8], entry: &ZipEntry) -> Result<&'a [u8], ZipError> {
    let invalid = |m: &str| ZipError::Invalid(m.to_string());
    let off = entry.local_header_offset as usize;
    if u32_at(data, off) != Some(LFH_SIG) {
        return Err(invalid("bad local file header"));
    }
    let lfh_flags = u16_at(data, off + 6).ok_or_else(|| invalid("truncated local header"))?;
    let lfh_method = u16_at(data, off + 8).ok_or_else(|| invalid("truncated local header"))?;
    if (lfh_flags & 0x1) != 0 {
        return Err(invalid("encrypted local entry"));
    }
    if lfh_method != entry.method {
        return Err(invalid("local header compression method differs from central directory"));
    }
    let name_len = u16_at(data, off + 26).ok_or_else(|| invalid("truncated local header"))? as usize;
    let extra_len = u16_at(data, off + 28).ok_or_else(|| invalid("truncated local header"))? as usize;
    let name = data
        .get(off + 30..off + 30 + name_len)
        .ok_or_else(|| invalid("truncated local header name"))?;
    if name != entry.name_raw.as_slice() {
        return Err(invalid("local header name differs from central directory"));
    }
    let start = off + 30 + name_len + extra_len;
    let end = start
        .checked_add(entry.compressed_size as usize)
        .ok_or_else(|| invalid("entry size overflow"))?;
    data.get(start..end)
        .ok_or_else(|| invalid("entry data out of bounds"))
}

/// Streams the decompressed content of `entry` to `sink` in chunks, aborting
/// with [`ZipError::TooLarge`] as soon as more than `limit` bytes are produced.
/// Also checks CRC-32 and central-directory `uncompressed_size` on completion.
/// Returns the number of bytes produced.
pub fn stream_entry(
    data: &[u8],
    entry: &ZipEntry,
    limit: u64,
    mut sink: impl FnMut(&[u8]) -> Result<(), ZipError>,
) -> Result<u64, ZipError> {
    let payload = entry_payload(data, entry)?;
    let mut reader: Box<dyn Read + '_> = match entry.method {
        0 => Box::new(payload),
        8 => Box::new(flate2::read::DeflateDecoder::new(payload)),
        m => return Err(ZipError::Invalid(format!("unsupported compression method {m}"))),
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut crc = flate2::Crc::new();
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| ZipError::Invalid(format!("decompression failed: {e}")))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > limit {
            return Err(ZipError::TooLarge(format!(
                "entry produced more than {limit} bytes"
            )));
        }
        if total > entry.uncompressed_size {
            return Err(ZipError::Invalid(format!(
                "entry decompressed past central-directory size {}",
                entry.uncompressed_size
            )));
        }
        crc.update(&buf[..n]);
        sink(&buf[..n])?;
    }
    if total != entry.uncompressed_size {
        return Err(ZipError::Invalid(format!(
            "entry decompressed to {total} bytes, expected {}",
            entry.uncompressed_size
        )));
    }
    if crc.sum() != entry.crc32 {
        return Err(ZipError::Invalid(format!(
            "entry CRC-32 mismatch (got {:08x}, expected {:08x})",
            crc.sum(),
            entry.crc32
        )));
    }
    Ok(total)
}

/// Reads the whole decompressed entry, bounded by `limit`.
pub fn read_entry(data: &[u8], entry: &ZipEntry, limit: u64) -> Result<Vec<u8>, ZipError> {
    let mut out = Vec::new();
    stream_entry(data, entry, limit, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

/// Deterministic `Stored` ZIP writer mirroring the reference
/// `build_package()` of `scripts/validate_plugin_specs.py`: entries sorted by
/// name, DOS time 1980-01-01 00:00:00, `create_system = 3`,
/// `external_attr = 0o100644 << 16`. Names are written verbatim (tests use it
/// to build adversarial archives).
pub fn write_stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    write_zip_with_attrs(
        &files
            .iter()
            .map(|(n, d)| (n.as_bytes().to_vec(), d.to_vec(), 0o100644u32 << 16, 0u16))
            .collect::<Vec<_>>(),
    )
}

/// Lower-level writer: `(name, data, external_attr, method)`; method 8 entries
/// are deflate-compressed.
pub fn write_zip_with_attrs(files: &[(Vec<u8>, Vec<u8>, u32, u16)]) -> Vec<u8> {
    use std::io::Write;
    let mut sorted: Vec<&(Vec<u8>, Vec<u8>, u32, u16)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    let mut central = Vec::new();
    let dos_time: u16 = 0;
    let dos_date: u16 = (1 << 5) | 1; // 1980-01-01
    for (name, data, attr, method) in sorted {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let payload = if *method == 8 {
            let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
            enc.write_all(data).expect("deflate");
            enc.finish().expect("deflate")
        } else {
            data.clone()
        };
        let flags: u16 = if std::str::from_utf8(name).map(|s| !s.is_ascii()).unwrap_or(false) {
            0x800
        } else {
            0
        };
        let offset = out.len() as u32;
        out.extend_from_slice(&LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&payload);

        central.extend_from_slice(&CDH_SIG.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        central.extend_from_slice(&attr.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let cd_offset = out.len() as u32;
    let count = (central.len() > 0)
        .then(|| files.len() as u16)
        .unwrap_or(0);
    out.extend_from_slice(&central);
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_stored_and_deflate_entries() {
        let big = vec![b'a'; 10_000];
        let zip = write_zip_with_attrs(&[
            (b"b.txt".to_vec(), b"hello".to_vec(), 0o100644 << 16, 0),
            (b"a/big.bin".to_vec(), big.clone(), 0o100644 << 16, 8),
        ]);
        let entries = read_central_directory(&zip, 16).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name_raw, b"a/big.bin");
        assert_eq!(entries[0].method, 8);
        assert!(entries[0].compressed_size < 10_000);
        assert_eq!(read_entry(&zip, &entries[0], 10_000).unwrap(), big);
        assert_eq!(read_entry(&zip, &entries[1], 5).unwrap(), b"hello");
        assert!(matches!(
            read_entry(&zip, &entries[0], 9_999),
            Err(ZipError::TooLarge(_))
        ));
    }

    #[test]
    fn rejects_garbage_and_entry_overflow() {
        assert!(matches!(read_central_directory(b"PK nope", 10), Err(ZipError::Invalid(_))));
        let zip = write_stored_zip(&[("a", b"1"), ("b", b"2")]);
        assert!(matches!(read_central_directory(&zip, 1), Err(ZipError::TooLarge(_))));
        let mut truncated = zip.clone();
        truncated.truncate(zip.len() - 5);
        assert!(read_central_directory(&truncated, 10).is_err());
    }

    #[test]
    fn detects_symlink_attribute() {
        let zip = write_zip_with_attrs(&[(b"link".to_vec(), b"/etc/passwd".to_vec(), 0o120777 << 16, 0)]);
        let entries = read_central_directory(&zip, 4).unwrap();
        assert!(entries[0].is_symlink());
    }
}
