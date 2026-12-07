//! GPT (GUID Partition Table) image I/O.
//!
//! Implements the on-disk GPT layout for 512-byte sectors:
//!
//! ```text
//! LBA 0        protective MBR
//! LBA 1        primary GPT header ("EFI PART")
//! LBA 2..33    partition entries (128 × 128 bytes)
//! ...          usable partitions
//! LBA n-33..n-1 backup entries
//! LBA n        backup GPT header
//! ```
//!
//! Both headers carry a CRC32 (IEEE 802.3, same polynomial as zlib)
//! over the header with the CRC field zeroed; the entries array has
//! its own CRC32 stored in each header. Reads validate signatures
//! and CRCs and fall back to the backup header when the primary is
//! damaged.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Sector size this module operates on.
pub const SECTOR_SIZE: usize = 512;

const SIG: &[u8; 8] = b"EFI PART";
const HEADER_SIZE: usize = 92;
const ENTRY_SIZE: usize = 128;
const MAX_ENTRIES: usize = 128;
const ENTRIES_SECTORS: u64 = (MAX_ENTRIES * ENTRY_SIZE / SECTOR_SIZE) as u64; // 32

// Header field offsets (within the 92-byte header).
const H_REVISION: usize = 8;
const H_HEADER_SIZE: usize = 12;
const H_HEADER_CRC: usize = 16;
const H_CURRENT_LBA: usize = 24;
const H_BACKUP_LBA: usize = 32;
const H_FIRST_USABLE: usize = 40;
const H_LAST_USABLE: usize = 48;
const H_DISK_GUID: usize = 56;
const H_ENTRIES_LBA: usize = 72;
const H_ENTRIES_COUNT: usize = 80;
const H_ENTRY_SIZE: usize = 84;
const H_ENTRIES_CRC: usize = 88;

// Entry field offsets (within a 128-byte entry).
const E_TYPE_GUID: usize = 0;
const E_UNIQUE_GUID: usize = 16;
const E_FIRST_LBA: usize = 32;
const E_LAST_LBA: usize = 40;
const E_ATTRS: usize = 48;
const E_NAME: usize = 56; // 72 bytes UTF-16LE

/// Errors reading or writing GPT images.
#[derive(Debug)]
pub enum GptError {
    /// Filesystem I/O failed.
    Io(std::io::Error),
    /// Neither primary nor backup header is valid.
    BadSignature,
    /// Header CRC mismatch — table is corrupt.
    BadHeaderCrc,
    /// Entries-array CRC mismatch.
    BadEntriesCrc,
    /// Unsupported entry size (only 128-byte entries are handled).
    BadEntrySize(u32),
    /// Image is too small to hold GPT structures.
    TooSmall,
    /// More partitions than the entries array holds.
    TooManyEntries(usize),
}

impl std::fmt::Display for GptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::BadSignature => write!(f, "no valid GPT header found"),
            Self::BadHeaderCrc => write!(f, "GPT header CRC mismatch"),
            Self::BadEntriesCrc => write!(f, "GPT entries CRC mismatch"),
            Self::BadEntrySize(n) => write!(f, "unsupported GPT entry size {n}"),
            Self::TooSmall => write!(f, "image too small for GPT"),
            Self::TooManyEntries(n) => write!(f, "{n} partitions exceed GPT capacity"),
        }
    }
}
impl std::error::Error for GptError {}
impl From<std::io::Error> for GptError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// One GPT partition entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptEntry {
    /// Partition type GUID (wire format).
    pub type_guid: [u8; 16],
    /// Unique partition GUID (wire format).
    pub unique_guid: [u8; 16],
    /// First usable LBA (inclusive).
    pub first_lba: u64,
    /// Last usable LBA (inclusive).
    pub last_lba: u64,
    /// Attribute bits.
    pub attrs: u64,
    /// Partition name (UTF-16LE on disk, decoded to UTF-8).
    pub name: String,
}

impl GptEntry {
    /// Whether this slot is unused (null type GUID).
    pub fn is_empty(&self) -> bool {
        self.type_guid == [0u8; 16]
    }
}

/// An in-memory GPT: disk GUID plus the entries array.
#[derive(Debug, Clone)]
pub struct GptTable {
    /// Disk GUID (wire format).
    pub disk_guid: [u8; 16],
    /// Partition entries (empty slots omitted).
    pub entries: Vec<GptEntry>,
}

// ---------------------------------------------------------------------------
// CRC32 (IEEE 802.3 / zlib polynomial)
// ---------------------------------------------------------------------------

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32 (IEEE) of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = CRC_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

// ---------------------------------------------------------------------------
// GUID codec
// ---------------------------------------------------------------------------

/// Parse a GUID string `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX` (any case)
/// into wire-format bytes. Returns `None` on malformed input.
pub fn guid_from_str(s: &str) -> Option<[u8; 16]> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    // Wire format stores the first three fields little-endian.
    out[0..4].reverse();
    out[4..6].reverse();
    out[6..8].reverse();
    Some(out)
}

/// Format wire-format GUID bytes as a canonical string.
pub fn guid_to_string(g: &[u8; 16]) -> String {
    let mut b = *g;
    b[0..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Generate a random GUID from `/dev/urandom`; falls back to a
/// time/pid-derived value when urandom is unavailable.
pub fn random_guid() -> [u8; 16] {
    let mut g = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut g).is_ok() {
            return g;
        }
    }
    // Fallback: hash time + pid + a counter.
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    std::time::SystemTime::now().hash(&mut h);
    std::process::id().hash(&mut h);
    g[..8].copy_from_slice(&h.finish().to_le_bytes());
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0),
    );
    g[8..].copy_from_slice(&h.finish().to_le_bytes());
    g
}

// ---------------------------------------------------------------------------
// Header / entry codecs
// ---------------------------------------------------------------------------

struct HeaderParams<'a> {
    current_lba: u64,
    backup_lba: u64,
    first_usable: u64,
    last_usable: u64,
    disk_guid: &'a [u8; 16],
    entries_lba: u64,
    entries_count: u32,
    entry_size: u32,
    entries_crc: u32,
}

fn encode_header(p: &HeaderParams<'_>) -> [u8; SECTOR_SIZE] {
    let HeaderParams {
        current_lba,
        backup_lba,
        first_usable,
        last_usable,
        disk_guid,
        entries_lba,
        entries_count,
        entry_size,
        entries_crc,
    } = *p;
    let mut h = [0u8; SECTOR_SIZE];
    h[..8].copy_from_slice(SIG);
    h[H_REVISION..H_REVISION + 4].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[H_HEADER_SIZE..H_HEADER_SIZE + 4].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
    // Header CRC covers the first HEADER_SIZE bytes with CRC field zeroed.
    h[H_CURRENT_LBA..H_CURRENT_LBA + 8].copy_from_slice(&current_lba.to_le_bytes());
    h[H_BACKUP_LBA..H_BACKUP_LBA + 8].copy_from_slice(&backup_lba.to_le_bytes());
    h[H_FIRST_USABLE..H_FIRST_USABLE + 8].copy_from_slice(&first_usable.to_le_bytes());
    h[H_LAST_USABLE..H_LAST_USABLE + 8].copy_from_slice(&last_usable.to_le_bytes());
    h[H_DISK_GUID..H_DISK_GUID + 16].copy_from_slice(disk_guid);
    h[H_ENTRIES_LBA..H_ENTRIES_LBA + 8].copy_from_slice(&entries_lba.to_le_bytes());
    h[H_ENTRIES_COUNT..H_ENTRIES_COUNT + 4].copy_from_slice(&entries_count.to_le_bytes());
    h[H_ENTRY_SIZE..H_ENTRY_SIZE + 4].copy_from_slice(&entry_size.to_le_bytes());
    h[H_ENTRIES_CRC..H_ENTRIES_CRC + 4].copy_from_slice(&entries_crc.to_le_bytes());
    let crc = crc32(&h[..HEADER_SIZE]);
    h[H_HEADER_CRC..H_HEADER_CRC + 4].copy_from_slice(&crc.to_le_bytes());
    h
}

struct Header {
    disk_guid: [u8; 16],
    entries_lba: u64,
    entries_count: u32,
    entry_size: u32,
    entries_crc: u32,
}

fn decode_header(sector: &[u8]) -> Result<Header, GptError> {
    if sector[..8] != *SIG {
        return Err(GptError::BadSignature);
    }
    let header_size =
        u32::from_le_bytes(sector[H_HEADER_SIZE..H_HEADER_SIZE + 4].try_into().unwrap()) as usize;
    if !(HEADER_SIZE..=SECTOR_SIZE).contains(&header_size) {
        return Err(GptError::BadHeaderCrc);
    }
    let stored_crc = u32::from_le_bytes(sector[H_HEADER_CRC..H_HEADER_CRC + 4].try_into().unwrap());
    // CRC covers header_size bytes with the CRC field zeroed.
    let mut check = sector[..header_size].to_vec();
    check[H_HEADER_CRC..H_HEADER_CRC + 4].copy_from_slice(&[0; 4]);
    if crc32(&check) != stored_crc {
        return Err(GptError::BadHeaderCrc);
    }
    let mut disk_guid = [0u8; 16];
    disk_guid.copy_from_slice(&sector[H_DISK_GUID..H_DISK_GUID + 16]);
    Ok(Header {
        disk_guid,
        entries_lba: u64::from_le_bytes(
            sector[H_ENTRIES_LBA..H_ENTRIES_LBA + 8].try_into().unwrap(),
        ),
        entries_count: u32::from_le_bytes(
            sector[H_ENTRIES_COUNT..H_ENTRIES_COUNT + 4]
                .try_into()
                .unwrap(),
        ),
        entry_size: u32::from_le_bytes(sector[H_ENTRY_SIZE..H_ENTRY_SIZE + 4].try_into().unwrap()),
        entries_crc: u32::from_le_bytes(
            sector[H_ENTRIES_CRC..H_ENTRIES_CRC + 4].try_into().unwrap(),
        ),
    })
}

fn encode_entry(e: &GptEntry) -> [u8; ENTRY_SIZE] {
    let mut b = [0u8; ENTRY_SIZE];
    b[E_TYPE_GUID..E_TYPE_GUID + 16].copy_from_slice(&e.type_guid);
    b[E_UNIQUE_GUID..E_UNIQUE_GUID + 16].copy_from_slice(&e.unique_guid);
    b[E_FIRST_LBA..E_FIRST_LBA + 8].copy_from_slice(&e.first_lba.to_le_bytes());
    b[E_LAST_LBA..E_LAST_LBA + 8].copy_from_slice(&e.last_lba.to_le_bytes());
    b[E_ATTRS..E_ATTRS + 8].copy_from_slice(&e.attrs.to_le_bytes());
    // UTF-16LE name, NUL-terminated within 72 bytes.
    for (i, u) in e.name.encode_utf16().take(72).enumerate() {
        let off = E_NAME + i * 2;
        b[off..off + 2].copy_from_slice(&u.to_le_bytes());
    }
    b
}

fn decode_entry(b: &[u8]) -> GptEntry {
    let mut type_guid = [0u8; 16];
    let mut unique_guid = [0u8; 16];
    type_guid.copy_from_slice(&b[E_TYPE_GUID..E_TYPE_GUID + 16]);
    unique_guid.copy_from_slice(&b[E_UNIQUE_GUID..E_UNIQUE_GUID + 16]);
    // Decode UTF-16LE name up to the first NUL.
    let mut units = Vec::new();
    for chunk in b[E_NAME..E_NAME + 72].as_chunks::<2>().0 {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let name = String::from_utf16_lossy(&units);
    GptEntry {
        type_guid,
        unique_guid,
        first_lba: u64::from_le_bytes(b[E_FIRST_LBA..E_FIRST_LBA + 8].try_into().unwrap()),
        last_lba: u64::from_le_bytes(b[E_LAST_LBA..E_LAST_LBA + 8].try_into().unwrap()),
        attrs: u64::from_le_bytes(b[E_ATTRS..E_ATTRS + 8].try_into().unwrap()),
        name,
    }
}

fn read_sector_at(f: &mut std::fs::File, lba: u64) -> Result<[u8; SECTOR_SIZE], GptError> {
    let mut buf = [0u8; SECTOR_SIZE];
    f.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_header_at(f: &mut std::fs::File, lba: u64) -> Result<Header, GptError> {
    decode_header(&read_sector_at(f, lba)?)
}

fn read_entries(f: &mut std::fs::File, h: &Header) -> Result<Vec<GptEntry>, GptError> {
    if h.entry_size != ENTRY_SIZE as u32 {
        return Err(GptError::BadEntrySize(h.entry_size));
    }
    if h.entries_count as usize > MAX_ENTRIES * 4 {
        return Err(GptError::TooManyEntries(h.entries_count as usize));
    }
    let bytes = h.entries_count as usize * ENTRY_SIZE;
    let sectors = bytes.div_ceil(SECTOR_SIZE);
    let mut data = vec![0u8; sectors * SECTOR_SIZE];
    f.seek(SeekFrom::Start(h.entries_lba * SECTOR_SIZE as u64))?;
    f.read_exact(&mut data)?;
    data.truncate(bytes);
    if crc32(&data) != h.entries_crc {
        return Err(GptError::BadEntriesCrc);
    }
    Ok(data
        .as_chunks::<ENTRY_SIZE>()
        .0
        .iter()
        .map(|b| decode_entry(b))
        .filter(|e| !e.is_empty())
        .collect())
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Whether `path` contains a valid GPT header (primary or backup).
pub fn is_gpt(path: &Path) -> bool {
    detect(path).is_ok()
}

/// Detect the GPT layout: returns the primary header's LBA and the
/// disk's last LBA, preferring the primary header.
fn detect(path: &Path) -> Result<(Header, u64), GptError> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    if size < 2 * SECTOR_SIZE as u64 {
        return Err(GptError::TooSmall);
    }
    let last_lba = size / SECTOR_SIZE as u64 - 1;
    // Try primary header first.
    match read_header_at(&mut f, 1) {
        Ok(h) => return Ok((h, last_lba)),
        Err(GptError::BadSignature) | Err(GptError::BadHeaderCrc) => {}
        Err(e) => return Err(e),
    }
    // Fall back to the backup header.
    match read_header_at(&mut f, last_lba) {
        Ok(h) => Ok((h, last_lba)),
        Err(e) => Err(e),
    }
}

/// Read the GPT of `path` into a [`GptTable`].
pub fn read(path: &Path) -> Result<GptTable, GptError> {
    let mut f = std::fs::File::open(path)?;
    let (header, _last) = detect(path)?;
    // The header we validated may be the backup; its entries_lba
    // already points at the correct (mirrored) entries array.
    let entries = read_entries(&mut f, &header)?;
    Ok(GptTable {
        disk_guid: header.disk_guid,
        entries,
    })
}

/// Write `table` as a complete GPT (primary + backup) to `path`,
/// replacing any existing partition table. `path` must be at least
/// 34 sectors; usable space is everything between the primary and
/// backup metadata areas.
pub fn write(path: &Path, table: &GptTable) -> Result<(), GptError> {
    if table.entries.len() > MAX_ENTRIES {
        return Err(GptError::TooManyEntries(table.entries.len()));
    }
    let size = std::fs::metadata(path)?.len();
    let total_sectors = size / SECTOR_SIZE as u64;
    if total_sectors < 1 + 1 + ENTRIES_SECTORS + ENTRIES_SECTORS + 1 {
        return Err(GptError::TooSmall);
    }
    let last_lba = total_sectors - 1;
    let primary_entries_lba = 2u64;
    let backup_entries_lba = last_lba - ENTRIES_SECTORS;
    let first_usable = 1 + 1 + ENTRIES_SECTORS;
    let last_usable = backup_entries_lba - 1;
    if first_usable > last_usable {
        return Err(GptError::TooSmall);
    }

    // Serialize the full entries array (empty slots stay zeroed).
    let mut entries_data = vec![0u8; MAX_ENTRIES * ENTRY_SIZE];
    for (i, e) in table.entries.iter().enumerate() {
        entries_data[i * ENTRY_SIZE..(i + 1) * ENTRY_SIZE].copy_from_slice(&encode_entry(e));
    }
    let entries_crc = crc32(&entries_data);

    let disk_guid = if table.disk_guid == [0u8; 16] {
        random_guid()
    } else {
        table.disk_guid
    };

    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;

    // Primary header + entries.
    let primary = encode_header(&HeaderParams {
        current_lba: 1,
        backup_lba: last_lba,
        first_usable,
        last_usable,
        disk_guid: &disk_guid,
        entries_lba: primary_entries_lba,
        entries_count: MAX_ENTRIES as u32,
        entry_size: ENTRY_SIZE as u32,
        entries_crc,
    });
    f.seek(SeekFrom::Start(SECTOR_SIZE as u64))?;
    f.write_all(&primary)?;
    f.seek(SeekFrom::Start(primary_entries_lba * SECTOR_SIZE as u64))?;
    f.write_all(&entries_data)?;

    // Backup entries + header.
    f.seek(SeekFrom::Start(backup_entries_lba * SECTOR_SIZE as u64))?;
    f.write_all(&entries_data)?;
    let backup = encode_header(&HeaderParams {
        current_lba: last_lba,
        backup_lba: 1,
        first_usable,
        last_usable,
        disk_guid: &disk_guid,
        entries_lba: backup_entries_lba,
        entries_count: MAX_ENTRIES as u32,
        entry_size: ENTRY_SIZE as u32,
        entries_crc,
    });
    f.seek(SeekFrom::Start(last_lba * SECTOR_SIZE as u64))?;
    f.write_all(&backup)?;
    f.flush()?;

    // Write the protective MBR entry so legacy tools see the disk
    // as GPT-protected. Preserve existing boot code.
    write_protective_mbr(&mut f, total_sectors)?;
    Ok(())
}

fn write_protective_mbr(f: &mut std::fs::File, total_sectors: u64) -> Result<(), GptError> {
    let mut sector = [0u8; SECTOR_SIZE];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut sector)?;
    // Zero the four partition entries, keep boot code.
    sector[446..510].fill(0);
    // Single protective entry: type 0xEE covering all usable sectors.
    let start = 1u32;
    let count = (total_sectors.saturating_sub(1)).min(u32::MAX as u64) as u32;
    let e = &mut sector[446..462];
    e[4] = 0xEE;
    e[8..12].copy_from_slice(&start.to_le_bytes());
    e[12..16].copy_from_slice(&count.to_le_bytes());
    sector[510] = 0x55;
    sector[511] = 0xAA;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&sector)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guid(s: &str) -> [u8; 16] {
        guid_from_str(s).unwrap()
    }

    #[test]
    fn aaa_crc32_known_vector() {
        // CRC-32("123456789") = 0xCBF43926
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn aaa_guid_roundtrip() {
        let s = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
        let g = guid(s);
        assert_eq!(guid_to_string(&g), s);
        assert_eq!(guid_from_str(&s.to_lowercase()).unwrap(), g);
        assert!(guid_from_str("not-a-guid").is_none());
    }

    #[test]
    fn aaa_write_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        // 100 MiB image: 204800 sectors.
        std::fs::File::create(&path)
            .unwrap()
            .set_len(100 * 1024 * 1024)
            .unwrap();

        let table = GptTable {
            disk_guid: random_guid(),
            entries: vec![
                GptEntry {
                    type_guid: guid("C12A7328-F81F-11D2-BA4B-00A0C93EC93B"),
                    unique_guid: random_guid(),
                    first_lba: 2048,
                    last_lba: 1050623,
                    attrs: 0,
                    name: "EFI".into(),
                },
                GptEntry {
                    type_guid: guid("4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709"),
                    unique_guid: random_guid(),
                    first_lba: 1050624,
                    last_lba: 1900000,
                    attrs: 0,
                    name: "root".into(),
                },
            ],
        };
        write(&path, &table).unwrap();
        assert!(is_gpt(&path));

        let back = read(&path).unwrap();
        assert_eq!(back.disk_guid, table.disk_guid);
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.entries[0].name, "EFI");
        assert_eq!(back.entries[0].first_lba, 2048);
        assert_eq!(back.entries[1].name, "root");
        assert_eq!(
            guid_to_string(&back.entries[0].type_guid),
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        );
    }

    #[test]
    fn aaa_backup_header_used_when_primary_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(64 * 1024 * 1024)
            .unwrap();
        let table = GptTable {
            disk_guid: [1u8; 16],
            entries: vec![GptEntry {
                type_guid: guid("0FC63DAF-8483-4772-8E79-3D69D8477DE4"),
                unique_guid: random_guid(),
                first_lba: 34,
                last_lba: 1000,
                attrs: 0,
                name: "data".into(),
            }],
        };
        write(&path, &table).unwrap();
        // Corrupt the primary header signature.
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(512)).unwrap();
        f.write_all(b"BADBADBA").unwrap();
        drop(f);
        let back = read(&path).unwrap();
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.entries[0].name, "data");
    }
}
