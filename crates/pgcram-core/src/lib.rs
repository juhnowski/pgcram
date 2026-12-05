// File: crates/pgcram-core/src/lib.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
use bytemuck::{Pod, Zeroable};
use thiserror::Error;

pub const SECTOR_SIZE: usize = 4096;
pub const SEGMENT_SIZE: usize = 4 * 1024 * 1024;
pub const SECTORS_PER_SEGMENT: u64 = (SEGMENT_SIZE / SECTOR_SIZE) as u64;
pub const MAGIC_SB: [u8; 8] = *b"PGCRAMSB";
pub const MAGIC_CONT: [u8; 4] = *b"PGCN";
pub const MAGIC_JSEC: [u8; 4] = *b"PGJS";
pub const FORMAT_VERSION: u32 = 1;
pub const MAX_SLOTS_PER_CONTAINER: usize = 16;
pub const MAX_RECORDS_PER_SECTOR: usize = 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Lba(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pba(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SegmentId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Lsn(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentHash(pub [u8; 32]);

impl ContentHash {
    pub const ZERO: Self = Self([0u8; 32]);
    pub fn is_bot(&self) -> bool {
        self.0 == [0u8; 32]
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionAlgo {
    Raw = 0,
    Lz4 = 1,
    Zstd = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysPtr {
    pub seg_id: SegmentId,
    pub pba: Pba,
    pub len_4k: u8,
    pub slot_idx: u8,
    pub byte_len: u16,
    pub algo: CompressionAlgo,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error("CRC32C checksum mismatch")]
    CrcMismatch,
    #[error("Invalid magic signature")]
    InvalidMagic,
    #[error("4096B alignment violation (Protocol P3)")]
    UnalignedIo,
    #[error("Address space out of bounds")]
    OutOfBounds,
    #[error("No free segments available on media")]
    NoSpace,
    #[error("System invariant violation: {0}")]
    InvariantViolation(&'static str),
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Superblock {
    pub magic: [u8; 8],
    pub generation: u64,
    pub checkpoint_lsn: u64,
    pub total_logical_blocks: u64,
    pub journal_start_pba: u64,
    pub cow_root_pba: u64,
    pub version: u32,
    pub flags: u32,
    pub total_segments: u32,
    pub journal_sectors: u32,
    pub cow_root_len_4k: u32,
    pub crc32c: u32,
    pub _reserved: [u8; 4096 - 72],
}

const _: () = assert!(std::mem::size_of::<Superblock>() == 4096);

impl Superblock {
    pub fn compute_crc(&self) -> u32 {
        let bytes = bytemuck::bytes_of(self);
        crc32c::crc32c(&bytes[..68])
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.magic != MAGIC_SB {
            return Err(CoreError::InvalidMagic);
        }
        if self.crc32c != self.compute_crc() {
            return Err(CoreError::CrcMismatch);
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct SlotDescriptor {
    pub hash: [u8; 32],
    pub offset_in_cont: u16,
    pub compressed_len: u16,
    pub algo: u8,
    pub _pad: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct ContainerHeader {
    pub magic: [u8; 4],
    pub slot_count: u8,
    pub total_sectors_4k: u8,
    pub _pad: u16,
    pub sequence_id: u64,
    pub payload_crc32c: u32,
    pub header_crc32c: u32,
    pub _reserved: [u8; 40],
    pub slots: [SlotDescriptor; MAX_SLOTS_PER_CONTAINER],
}

const _: () = assert!(std::mem::size_of::<SlotDescriptor>() == 40);
const _: () = assert!(std::mem::size_of::<ContainerHeader>() == 704);

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalOp {
    Write = 1,
    Discard = 2,
    GcMove = 3,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct JournalRecord {
    pub lsn: u64,
    pub lba: u64,
    pub hash_old: [u8; 32],
    pub hash_new: [u8; 32],
    pub phys_pba: u64,
    pub len_4k: u8,
    pub slot_idx: u8,
    pub algo: u8,
    pub op: u8,
    pub compressed_len: u16,
    pub _pad_u16: u16,
    pub crc32c: u32,
    pub _pad_tail: [u8; 28],
}

const _: () = assert!(std::mem::size_of::<JournalRecord>() == 128);
const _: () = assert!(4096 % std::mem::size_of::<JournalRecord>() == 0);

impl JournalRecord {
    pub fn compute_crc(&self) -> u32 {
        let bytes = bytemuck::bytes_of(self);
        crc32c::crc32c(&bytes[..96])
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.crc32c != self.compute_crc() {
            return Err(CoreError::CrcMismatch);
        }
        Ok(())
    }
}

pub fn encode_journal_batch(records: &[JournalRecord]) -> [u8; SECTOR_SIZE] {
    let mut sector = [0u8; SECTOR_SIZE];
    let record_size = std::mem::size_of::<JournalRecord>();
    let max_records = ((SECTOR_SIZE - 8 - 4) / record_size).min(MAX_RECORDS_PER_SECTOR);
    let count = records.len().min(max_records) as u16;

    sector[0..4].copy_from_slice(&MAGIC_JSEC);
    sector[4..6].copy_from_slice(&count.to_le_bytes());
    sector[6..8].copy_from_slice(&(count * record_size as u16).to_le_bytes());

    for (i, rec) in records.iter().take(count as usize).enumerate() {
        let start = 8 + i * record_size;
        sector[start..start + record_size].copy_from_slice(bytemuck::bytes_of(rec));
    }

    let crc = crc32c::crc32c(&sector[0..SECTOR_SIZE - 4]);
    sector[SECTOR_SIZE - 4..SECTOR_SIZE].copy_from_slice(&crc.to_le_bytes());

    sector
}

pub fn decode_journal_batch(sector: &[u8; SECTOR_SIZE]) -> Result<Vec<JournalRecord>, CoreError> {
    let mut magic = [0u8; 4];
    magic.copy_from_slice(&sector[0..4]);
    if magic != MAGIC_JSEC {
        return Ok(Vec::new());
    }

    let mut sector_for_crc = *sector;
    sector_for_crc[SECTOR_SIZE - 4..SECTOR_SIZE].fill(0);
    let computed_crc = crc32c::crc32c(&sector_for_crc[..SECTOR_SIZE - 4]);
    let stored_crc = u32::from_le_bytes([
        sector[SECTOR_SIZE - 4],
        sector[SECTOR_SIZE - 3],
        sector[SECTOR_SIZE - 2],
        sector[SECTOR_SIZE - 1],
    ]);
    if computed_crc != stored_crc {
        return Err(CoreError::CrcMismatch);
    }

    let count = u16::from_le_bytes([sector[4], sector[5]]) as usize;
    let record_size = std::mem::size_of::<JournalRecord>();
    let mut records = Vec::with_capacity(count);

    for i in 0..count {
        let offset = 8 + i * record_size;
        if offset + record_size > SECTOR_SIZE - 4 {
            break;
        }
        let rec: JournalRecord =
            bytemuck::pod_read_unaligned(&sector[offset..offset + record_size]);
        if rec.validate().is_ok() && rec.lsn > 0 {
            records.push(rec);
        }
    }

    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_batch_roundtrip() {
        let mut records = Vec::new();
        for i in 0..31u64 {
            let mut rec = JournalRecord::default();
            rec.lsn = i + 1;
            rec.lba = i * 2;
            rec.op = JournalOp::Write as u8;
            rec.algo = 0;
            rec.len_4k = 1;
            rec.slot_idx = i as u8;
            rec.phys_pba = 1000 + i;
            rec.compressed_len = 100;
            rec.hash_new = [i as u8; 32];
            rec.crc32c = rec.compute_crc();
            records.push(rec);
        }

        let sector = encode_journal_batch(&records);

        assert_eq!(&sector[0..4], &MAGIC_JSEC);

        let count = u16::from_le_bytes([sector[4], sector[5]]);
        assert_eq!(count, 31);

        let decoded = decode_journal_batch(&sector).expect("CRC must match");
        assert_eq!(decoded.len(), 31);

        for (i, rec) in decoded.iter().enumerate() {
            assert_eq!(rec.lsn, (i as u64) + 1);
        }
    }
}
