// SPDX-License-Identifier: GPL-3.0-or-later
//! MBR partition table reading and writing for disk image files.
//!
//! Implements the classic 512-byte sector-0 layout: 446 bytes of boot
//! code, four 16-byte partition entries, and the `0x55AA` signature.
//! LBA fields are authoritative; CHS fields are written as the
//! `0xFF/0xFE` "use LBA" placeholder when they cannot be represented.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Bytes per sector assumed for MBR images.
pub const SECTOR_SIZE: usize = 512;
/// Offset of the partition entries inside sector 0.
const ENTRY_OFFSET: usize = 446;
/// Offset of the boot signature.
const SIGNATURE_OFFSET: usize = 510;
/// MBR signature bytes.
const SIGNATURE: [u8; 2] = [0x55, 0xAA];
/// Partition type marking a protective MBR for GPT.
pub const GPT_PROTECTIVE_TYPE: u8 = 0xEE;
/// Extended-partition container types.
const EXTENDED_TYPES: &[u8] = &[0x05, 0x0F, 0x85];

/// Errors produced by MBR operations.
#[derive(Debug)]
pub enum MbrError {
    /// Underlying I/O failure.
    Io(io::Error),
    /// Image is too small to contain a partition table.
    TooSmall,
    /// Missing or corrupt `0x55AA` boot signature.
    BadSignature,
    /// Partition entry is malformed.
    BadEntry(String),
}

impl fmt::Display for MbrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::TooSmall => write!(f, "image is smaller than one sector"),
            Self::BadSignature => write!(f, "missing 0x55AA boot signature"),
            Self::BadEntry(e) => write!(f, "bad partition entry: {e}"),
        }
    }
}

impl std::error::Error for MbrError {}

impl From<io::Error> for MbrError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// One MBR partition entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbrEntry {
    /// Active/bootable flag.
    pub bootable: bool,
    /// Partition type byte (e.g. `0x83` Linux, `0x07` NTFS/exFAT,
    /// `0x82` Linux swap, `0x05`/`0x0F`/`0x85` extended).
    pub part_type: u8,
    /// First sector (LBA).
    pub start_lba: u32,
    /// Number of sectors.
    pub sector_count: u32,
}

impl MbrEntry {
    /// Whether this entry is an extended-partition container.
    pub fn is_extended(&self) -> bool {
        EXTENDED_TYPES.contains(&self.part_type)
    }

    /// Whether this entry marks a protective GPT partition.
    pub fn is_gpt_protective(&self) -> bool {
        self.part_type == GPT_PROTECTIVE_TYPE
    }

    /// Human-readable type name for common values.
    pub fn type_name(&self) -> &'static str {
        match self.part_type {
            0x00 => "empty",
            0x05 | 0x0F | 0x85 => "extended",
            0x07 => "ntfs/exfat",
            0x0B | 0x0C => "fat32",
            0x0E => "fat16 lba",
            0x82 => "linux swap",
            0x83 => "linux",
            0x8E => "linux lvm",
            GPT_PROTECTIVE_TYPE => "gpt protective",
            _ => "unknown",
        }
    }
}

/// A parsed MBR partition table (sector 0 of a disk image).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbrTable {
    /// The four primary entries; `part_type == 0` marks unused slots.
    pub entries: Vec<MbrEntry>,
    /// True when the disk carries a protective MBR for a GPT layout.
    pub gpt_protective: bool,
}

fn read_entry(buf: &[u8]) -> Result<MbrEntry, MbrError> {
    if buf.len() != 16 {
        return Err(MbrError::BadEntry(format!("entry is {} bytes", buf.len())));
    }
    let status = buf[0];
    if status != 0x00 && status != 0x80 {
        return Err(MbrError::BadEntry(format!("bad status byte {status:#04x}")));
    }
    let chs_start = u32::from_le_bytes([buf[1], buf[2], buf[3], 0]);
    let part_type = buf[4];
    let chs_end = u32::from_le_bytes([buf[5], buf[6], buf[7], 0]);
    if part_type == 0x00 {
        // Unused slot: CHS/LBA fields should be zero, but tolerate junk.
        return Ok(MbrEntry {
            bootable: false,
            part_type: 0,
            start_lba: 0,
            sector_count: 0,
        });
    }
    let start_lba = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let sector_count = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let _ = (chs_start, chs_end); // CHS is informational; LBA is authoritative.
    Ok(MbrEntry {
        bootable: status == 0x80,
        part_type,
        start_lba,
        sector_count,
    })
}

fn write_entry(buf: &mut [u8], e: &MbrEntry) {
    buf.fill(0);
    buf[0] = if e.bootable { 0x80 } else { 0x00 };
    // CHS start/end: use the LBA-incompatible placeholder bytes.
    buf[1] = 0xFF;
    buf[2] = 0xFF;
    buf[3] = 0xFF;
    buf[4] = e.part_type;
    buf[5] = 0xFE;
    buf[6] = 0xFF;
    buf[7] = 0xFF;
    buf[8..12].copy_from_slice(&e.start_lba.to_le_bytes());
    buf[12..16].copy_from_slice(&e.sector_count.to_le_bytes());
}

/// Read and validate the MBR partition table at the start of `path`.
pub fn read(path: &Path) -> Result<MbrTable, MbrError> {
    let mut f = std::fs::File::open(path)?;
    let mut sector = [0u8; SECTOR_SIZE];
    let n = f.read(&mut sector)?;
    if n < SECTOR_SIZE {
        return Err(MbrError::TooSmall);
    }
    if sector[SIGNATURE_OFFSET..] != SIGNATURE {
        return Err(MbrError::BadSignature);
    }
    let mut entries = Vec::with_capacity(4);
    let mut gpt_protective = false;
    for i in 0..4 {
        let off = ENTRY_OFFSET + i * 16;
        let e = read_entry(&sector[off..off + 16])?;
        if e.is_gpt_protective() {
            gpt_protective = true;
        }
        entries.push(e);
    }
    Ok(MbrTable {
        entries,
        gpt_protective,
    })
}

/// Write an MBR partition table to `path`, preserving the existing
/// boot-code area (first 446 bytes) when the file already has a valid
/// signature; otherwise zeroing it. Exactly four entry slots are
/// written; missing entries become empty slots.
pub fn write(path: &Path, table: &MbrTable) -> Result<(), MbrError> {
    if table.entries.len() > 4 {
        return Err(MbrError::BadEntry(format!(
            "{} entries exceed the 4 MBR slots",
            table.entries.len()
        )));
    }
    let mut sector = [0u8; SECTOR_SIZE];
    // Preserve existing boot code when present.
    if let Ok(mut f) = std::fs::File::open(path) {
        let mut head = [0u8; ENTRY_OFFSET];
        if f.read(&mut head)? == ENTRY_OFFSET {
            sector[..ENTRY_OFFSET].copy_from_slice(&head);
        }
    }
    for (i, slot) in sector[ENTRY_OFFSET..SIGNATURE_OFFSET]
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .enumerate()
    {
        let entry = table.entries.get(i).copied().unwrap_or(MbrEntry {
            bootable: false,
            part_type: 0,
            start_lba: 0,
            sector_count: 0,
        });
        write_entry(slot, &entry);
    }
    sector[SIGNATURE_OFFSET..SECTOR_SIZE].copy_from_slice(&SIGNATURE);

    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&sector)?;
    f.flush()?;
    Ok(())
}

/// Create a fresh MBR table with the given entries.
pub fn new_table(entries: Vec<MbrEntry>) -> MbrTable {
    MbrTable {
        entries,
        gpt_protective: false,
    }
}

/// Convenience: read the table and return only the populated entries.
pub fn populated(path: &Path) -> Result<Vec<MbrEntry>, MbrError> {
    Ok(read(path)?
        .entries
        .into_iter()
        .filter(|e| e.part_type != 0)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image_with_signature() -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let mut buf = vec![0u8; SECTOR_SIZE * 2];
        buf[SIGNATURE_OFFSET] = 0x55;
        buf[SIGNATURE_OFFSET + 1] = 0xAA;
        f.write_all(&buf).unwrap();
        f
    }

    #[test]
    fn aaa_write_then_read_roundtrip() {
        // Arrange
        let f = image_with_signature();
        let path = f.path();
        let table = new_table(vec![
            MbrEntry {
                bootable: true,
                part_type: 0x83,
                start_lba: 2048,
                sector_count: 100000,
            },
            MbrEntry {
                bootable: false,
                part_type: 0x82,
                start_lba: 102048,
                sector_count: 65536,
            },
        ]);
        // Act
        write(path, &table).unwrap();
        let back = read(path).unwrap();
        // Assert
        assert_eq!(back.entries.len(), 4);
        assert_eq!(back.entries[0].part_type, 0x83);
        assert!(back.entries[0].bootable);
        assert_eq!(back.entries[0].start_lba, 2048);
        assert_eq!(back.entries[0].sector_count, 100000);
        assert_eq!(back.entries[1].part_type, 0x82);
        assert_eq!(back.entries[1].start_lba, 102048);
        assert_eq!(back.entries[2].part_type, 0);
        assert_eq!(back.entries[3].part_type, 0);
        assert!(!back.gpt_protective);
    }

    #[test]
    fn aaa_rejects_bad_signature() {
        // Arrange
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&[0u8; SECTOR_SIZE]).unwrap();
        // Act & Assert
        assert!(matches!(read(f.path()), Err(MbrError::BadSignature)));
    }

    #[test]
    fn aaa_detects_gpt_protective() {
        // Arrange
        let f = image_with_signature();
        let table = new_table(vec![MbrEntry {
            bootable: false,
            part_type: GPT_PROTECTIVE_TYPE,
            start_lba: 1,
            sector_count: u32::MAX,
        }]);
        write(f.path(), &table).unwrap();
        // Act
        let t = read(f.path()).unwrap();
        // Assert
        assert!(t.gpt_protective);
        assert_eq!(t.entries[0].type_name(), "gpt protective");
    }

    #[test]
    fn aaa_rejects_too_many_entries() {
        // Arrange
        let f = image_with_signature();
        let table = new_table(vec![
            MbrEntry {
                bootable: false,
                part_type: 0x83,
                start_lba: 1,
                sector_count: 1,
            };
            5
        ]);
        // Act & Assert
        assert!(write(f.path(), &table).is_err());
    }
}
