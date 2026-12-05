// File: crates/pgcram-engine/src/recover.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
use crate::EngineCore;
use pgcram_core::{
    CompressionAlgo, ContentHash, CoreError, JournalOp, JournalRecord, Lba, Lsn, Pba, PhysPtr,
    SECTOR_SIZE, SECTORS_PER_SEGMENT, SegmentId, Superblock, decode_journal_batch,
};

/// Восстановление из суперблоков и журнала (без снимка LBA-карты)
/// Сохраняет обратную совместимость для существующих тестов
pub fn recover_from_raw(
    sb0_sector: &[u8; SECTOR_SIZE],
    sb1_sector: &[u8; SECTOR_SIZE],
    journal_bytes: &[u8],
) -> Result<EngineCore, CoreError> {
    recover_from_raw_with_snapshot(sb0_sector, sb1_sector, None, journal_bytes)
}

/// Восстановление с CoW-снимком LBA-карты
pub fn recover_from_raw_with_snapshot(
    sb0_sector: &[u8; SECTOR_SIZE],
    sb1_sector: &[u8; SECTOR_SIZE],
    cow_snapshot_bytes: Option<&[u8]>,
    journal_bytes: &[u8],
) -> Result<EngineCore, CoreError> {
    let sb0: Superblock = bytemuck::pod_read_unaligned(sb0_sector);
    let sb1: Superblock = bytemuck::pod_read_unaligned(sb1_sector);

    let (active_sb_slot, active_sb) = match (sb0.validate(), sb1.validate()) {
        (Ok(()), Ok(())) if sb1.generation > sb0.generation => (1, &sb1),
        (Ok(()), _) => (0, &sb0),
        (Err(_), Ok(())) => (1, &sb1),
        (Err(e), Err(_)) => return Err(e),
    };

    let mut core = EngineCore::new(active_sb.total_logical_blocks, active_sb.total_segments);
    core.journal_start_pba = Pba(active_sb.journal_start_pba);
    core.journal_sectors = active_sb.journal_sectors;
    core.data_start_pba = Pba(active_sb.journal_start_pba + active_sb.journal_sectors as u64);
    core.next_free_pba = core.data_start_pba;
    core.lsn = Lsn(active_sb.checkpoint_lsn);
    core.generation = active_sb.generation;
    core.active_sb_slot = active_sb_slot;

    if let Some(snapshot) = cow_snapshot_bytes {
        let start = active_sb.cow_root_pba;
        let len = active_sb.cow_root_len_4k;
        let end = physical_extent_end(start, u64::from(len))?;
        core.prev_cow_root = Some((start, len));
        core.allocated_ranges.insert((start, end));
        recover_from_snapshot(&mut core, snapshot)?;
    }

    replay_journal(&mut core, active_sb, journal_bytes)?;
    for ptr in core.index.values_mut() {
        let start = ptr.pba.0;
        if let Some(&(_, end)) = core
            .allocated_ranges
            .range((start, 0)..=(start, u64::MAX))
            .next()
        {
            ptr.len_4k = (end - start) as u8;
        }
    }
    if let Some(&(_, end)) = core.allocated_ranges.last() {
        core.next_free_pba = Pba(end.max(core.data_start_pba.0));
    }
    core.next_container_seq =
        (core.allocated_ranges.len() - usize::from(core.prev_cow_root.is_some())) as u64 + 1;

    core.audit_invariants()?;
    Ok(core)
}

/// Восстанавливает core.map, core.index, core.refcount, core.allocated_ranges из снимка
fn recover_from_snapshot(core: &mut EngineCore, snapshot_bytes: &[u8]) -> Result<(), CoreError> {
    if snapshot_bytes.len() < 32 {
        return Err(CoreError::InvalidMagic);
    }

    // Проверяем магию
    if &snapshot_bytes[0..8] != b"PGCR_MAP" {
        return Err(CoreError::InvalidMagic);
    }

    let entry_count = u64::from_le_bytes([
        snapshot_bytes[8],
        snapshot_bytes[9],
        snapshot_bytes[10],
        snapshot_bytes[11],
        snapshot_bytes[12],
        snapshot_bytes[13],
        snapshot_bytes[14],
        snapshot_bytes[15],
    ]);

    let stored_crc = u32::from_le_bytes([
        snapshot_bytes[16],
        snapshot_bytes[17],
        snapshot_bytes[18],
        snapshot_bytes[19],
    ]);

    // Проверяем размер буфера
    let record_size: usize = 56;
    let expected_total: usize = 32 + (entry_count as usize) * record_size;
    if snapshot_bytes.len() < expected_total {
        return Err(CoreError::InvalidMagic);
    }

    // Вычисляем CRC записей
    let records_slice = &snapshot_bytes[32..32 + (entry_count as usize) * record_size];
    let computed_crc = crc32c::crc32c(records_slice);
    if stored_crc != computed_crc {
        return Err(CoreError::CrcMismatch);
    }

    for i in 0..entry_count {
        let offset = (i as usize) * record_size;
        let record_bytes = &records_slice[offset..offset + record_size];

        let lba = u64::from_le_bytes([
            record_bytes[0],
            record_bytes[1],
            record_bytes[2],
            record_bytes[3],
            record_bytes[4],
            record_bytes[5],
            record_bytes[6],
            record_bytes[7],
        ]);

        let mut hash = [0u8; 32];
        hash.copy_from_slice(&record_bytes[8..40]);

        let phys_pba = u64::from_le_bytes([
            record_bytes[40],
            record_bytes[41],
            record_bytes[42],
            record_bytes[43],
            record_bytes[44],
            record_bytes[45],
            record_bytes[46],
            record_bytes[47],
        ]);

        let len_4k = record_bytes[48];
        let slot_idx = record_bytes[49];
        let algo = match record_bytes[50] {
            0 => CompressionAlgo::Raw,
            1 => CompressionAlgo::Lz4,
            2 => CompressionAlgo::Zstd,
            _ => CompressionAlgo::Raw,
        };
        let byte_len = u16::from_le_bytes([record_bytes[52], record_bytes[53]]);

        let seg_id = SegmentId(
            ((phys_pba.saturating_sub(core.data_start_pba.0)) / SECTORS_PER_SEGMENT) as u32,
        );

        let ptr = PhysPtr {
            seg_id,
            pba: Pba(phys_pba),
            len_4k,
            slot_idx,
            byte_len,
            algo,
        };

        core.map.insert(Lba(lba), ContentHash(hash));
        core.index.insert(ContentHash(hash), ptr);
        *core.refcount.entry(ContentHash(hash)).or_insert(0) += 1;

        register_container_extent(core, ptr)?;
    }

    Ok(())
}

fn physical_extent_end(start: u64, length: u64) -> Result<u64, CoreError> {
    if start == 0 || length == 0 {
        return Err(CoreError::OutOfBounds);
    }
    start.checked_add(length).ok_or(CoreError::OutOfBounds)
}

fn register_container_extent(core: &mut EngineCore, ptr: PhysPtr) -> Result<(), CoreError> {
    let start = ptr.pba.0;
    let mut end = physical_extent_end(start, u64::from(ptr.len_4k))?;
    if let Some((root_start, root_len)) = core.prev_cow_root
        && start < root_start + u64::from(root_len)
        && root_start < end
    {
        return Err(CoreError::InvariantViolation(
            "Инв. I5: Пересечение физических экстентов",
        ));
    }
    if let Some(prior) = core.extent_at(start) {
        // Legacy records may describe different prefixes of the same packed container.
        end = end.max(prior.1);
        core.allocated_ranges.remove(&prior);
    }
    if core.overlapping_extent(start, end).is_some() {
        return Err(CoreError::InvariantViolation(
            "Инв. I5: Пересечение физических экстентов",
        ));
    }
    core.allocated_ranges.insert((start, end));
    Ok(())
}

fn release_unused_container(core: &mut EngineCore, pba: Pba) {
    if !core.index.values().any(|ptr| ptr.pba == pba)
        && let Some(extent) = core.extent_at(pba.0)
    {
        core.allocated_ranges.remove(&extent);
    }
}

fn replay_journal(
    core: &mut EngineCore,
    active_sb: &Superblock,
    journal_bytes: &[u8],
) -> Result<(), CoreError> {
    let mut valid_records = Vec::new();
    for (sector_index, sector) in journal_bytes
        .as_chunks::<SECTOR_SIZE>()
        .0
        .iter()
        .take(active_sb.journal_sectors as usize)
        .enumerate()
    {
        if let Ok(records) = decode_journal_batch(sector) {
            valid_records.extend(
                records
                    .into_iter()
                    .map(|record| (record, sector_index as u64)),
            );
        }
    }
    valid_records.sort_by_key(|(rec, _)| rec.lsn);

    let first_uncheckpointed =
        valid_records.partition_point(|(rec, _)| rec.lsn <= active_sb.checkpoint_lsn);
    let uncheckpointed = &valid_records[first_uncheckpointed..];
    if let Some((_, last_sector)) = valid_records.last() {
        let ring_size = u64::from(active_sb.journal_sectors);
        let used = uncheckpointed.first().map_or(0, |&(_, first_sector)| {
            (last_sector + ring_size - first_sector) % ring_size + 1
        });
        let next = last_sector + 1;
        core.journal_sector_cursor = if next < used { next + ring_size } else { next };
        core.last_checkpoint_journal_cursor = core.journal_sector_cursor - used;
    }

    for &(rec, _) in uncheckpointed {
        let lba = Lba(rec.lba);
        let hash_old = ContentHash(rec.hash_old);
        let hash_new = ContentHash(rec.hash_new);

        if rec.op != JournalOp::GcMove as u8
            && let Some(count) = core.refcount.get_mut(&hash_old)
        {
            *count -= 1;
            if *count == 0 {
                core.refcount.remove(&hash_old);
                if let Some(ptr) = core.index.remove(&hash_old) {
                    release_unused_container(core, ptr.pba);
                }
            }
        }

        if rec.op == JournalOp::Write as u8 && !hash_new.is_bot() {
            *core.refcount.entry(hash_new).or_insert(0) += 1;
            core.map.insert(lba, hash_new);
            if !core.index.contains_key(&hash_new) {
                let ptr = journal_pointer(core, &rec)?;
                register_container_extent(core, ptr)?;
                core.index.insert(hash_new, ptr);
            }
        } else if rec.op == JournalOp::GcMove as u8 && !hash_new.is_bot() {
            let ptr = journal_pointer(core, &rec)?;
            if let Some(old_ptr) = core.index.insert(hash_new, ptr)
                && old_ptr.pba != ptr.pba
            {
                release_unused_container(core, old_ptr.pba);
            }
            register_container_extent(core, ptr)?;
            core.refcount.entry(hash_new).or_insert(1);
        } else if rec.op == JournalOp::Discard as u8 {
            core.map.remove(&lba);
        }

        core.lsn = Lsn(rec.lsn);
    }

    Ok(())
}

fn journal_pointer(core: &EngineCore, rec: &JournalRecord) -> Result<PhysPtr, CoreError> {
    let algo = match rec.algo {
        0 => CompressionAlgo::Raw,
        1 => CompressionAlgo::Lz4,
        2 => CompressionAlgo::Zstd,
        _ => {
            return Err(CoreError::InvariantViolation(
                "Unknown algorithm code in journal",
            ));
        }
    };
    let seg_id = SegmentId(
        (rec.phys_pba.saturating_sub(core.data_start_pba.0) / SECTORS_PER_SEGMENT) as u32,
    );
    Ok(PhysPtr {
        seg_id,
        pba: Pba(rec.phys_pba),
        len_4k: rec.len_4k,
        slot_idx: rec.slot_idx,
        byte_len: rec.compressed_len,
        algo,
    })
}
