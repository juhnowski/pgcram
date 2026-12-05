// File: crates/pgcram-engine/src/lib.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
#[cfg(test)]
mod pg_bench;
// crates/pgcram-engine/src/lib.rs
#[cfg(test)]
mod fault_tests;
pub mod recover;

use pgcram_codec::{compress_adaptive, decompress_block, hash_block, is_zero_block};
use pgcram_core::{
    CompressionAlgo, ContainerHeader, ContentHash, CoreError, FORMAT_VERSION, JournalOp,
    JournalRecord, Lba, Lsn, MAGIC_CONT, MAGIC_SB, MAX_RECORDS_PER_SECTOR, MAX_SLOTS_PER_CONTAINER,
    Pba, PhysPtr, SECTOR_SIZE, SECTORS_PER_SEGMENT, SegmentId, SlotDescriptor, Superblock,
    encode_journal_batch,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const CONTAINER_CAPACITY_BYTES: usize = 64 * 1024;
const CONTAINER_RESERVATION_SECTORS: u64 = (CONTAINER_CAPACITY_BYTES / SECTOR_SIZE) as u64;

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum EngineEvent {
    Write4k {
        req_id: u64,
        lba: Lba,
        data: Box<[u8; SECTOR_SIZE]>,
        fua: bool,
    },
    Discard {
        req_id: u64,
        lba: Lba,
        count: u32,
    },
    Flush {
        req_id: u64,
    },
    Checkpoint {
        req_id: u64,
    },
    ReadContainerCompleted {
        req_id: u64,
        lba: Lba,
        ptr: PhysPtr,
        raw_sectors: Vec<u8>,
    },
    RunGc {
        req_id: u64,
        max_segments: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum EngineEffect {
    WritePhysData {
        pba: Pba,
        aligned_buf: Vec<u8>,
    },
    AppendJournalSector {
        pba: Pba,
        aligned_buf: Vec<u8>,
    },
    PhysFlush,
    PhysDiscard {
        pba: Pba,
        sectors_4k: u32,
    },
    ReadPhysContainer {
        req_id: u64,
        lba: Lba,
        ptr: PhysPtr,
    },
    CompleteRead {
        req_id: u64,
        data: Box<[u8; SECTOR_SIZE]>,
    },
    CompleteAck {
        req_id: u64,
        result: Result<(), CoreError>,
    },
}

/// Запись в CoW-снимке LBA-карты (56 байт, выровнено)
/// Запись в CoW-снимке LBA-карты (56 байт)
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CowMapSnapshotRecord {
    pub lba: u64,
    pub hash: [u8; 32],
    pub phys_pba: u64,
    pub len_4k: u8,
    pub slot_idx: u8,
    pub algo: u8,
    pub _pad: u8,
    pub byte_len: u16,
    pub _pad2: u16,
}

#[derive(Debug, Clone)]
pub struct EngineCore {
    pub total_lbas: u64,
    pub total_segments: u32,
    pub journal_start_pba: Pba,
    pub journal_sectors: u32,
    pub journal_sector_cursor: u64, // Монотонный курсор секторов журнала
    pub data_start_pba: Pba,

    pub lsn: Lsn,
    pub generation: u64,
    pub active_sb_slot: u8,
    pub next_container_seq: u64,
    pub next_free_pba: Pba,

    open_container: Option<OpenContainer>,

    pub map: BTreeMap<Lba, ContentHash>,
    pub index: HashMap<ContentHash, PhysPtr>,
    pub refcount: HashMap<ContentHash, u64>,

    pub pending_journal: Vec<JournalRecord>,
    pub deferred_free: Vec<PhysPtr>,
    pub allocated_ranges: BTreeSet<(u64, u64)>,

    sector_live: HashSet<(u32, u64)>,
    segment_live_counts: HashMap<u32, u64>,
    pub(crate) gc_move_slots: Vec<(ContentHash, CompressionAlgo, Vec<u8>, Pba, u8, u16)>,

    // CoW-чекпоинт LBA-карты
    pub last_checkpoint_journal_cursor: u64,
    pub(crate) prev_cow_root: Option<(u64, u32)>, // (pba, len_4k) предыдущего снимка
}

impl EngineCore {
    pub fn new(total_lbas: u64, total_segments: u32) -> Self {
        let journal_start_pba = Pba(1024);
        let journal_sectors = 16384;
        let data_start_pba = Pba(65536);

        Self {
            total_lbas,
            total_segments,
            journal_start_pba,
            journal_sectors,
            journal_sector_cursor: 0,
            data_start_pba,
            lsn: Lsn(0),
            generation: 1,
            active_sb_slot: 0,
            next_container_seq: 1,
            next_free_pba: data_start_pba,
            open_container: None,
            map: BTreeMap::new(),
            index: HashMap::new(),
            refcount: HashMap::new(),
            pending_journal: Vec::new(),
            deferred_free: Vec::new(),
            allocated_ranges: BTreeSet::new(),
            sector_live: HashSet::new(),
            segment_live_counts: HashMap::new(),
            gc_move_slots: Vec::new(),
            last_checkpoint_journal_cursor: 0,
            prev_cow_root: None,
        }
    }

    pub fn step(&mut self, event: EngineEvent) -> Vec<EngineEffect> {
        match event {
            EngineEvent::Write4k {
                req_id,
                lba,
                data,
                fua,
            } => self.handle_write(req_id, lba, &data, fua),
            EngineEvent::Discard { req_id, lba, count } => self.handle_discard(req_id, lba, count),
            EngineEvent::Flush { req_id } => self.handle_flush(req_id),
            EngineEvent::Checkpoint { req_id } => self.handle_checkpoint(req_id),
            EngineEvent::ReadContainerCompleted {
                req_id,
                ptr,
                raw_sectors,
                ..
            } => self.handle_read_completed(req_id, ptr, &raw_sectors),
            EngineEvent::RunGc {
                req_id,
                max_segments,
            } => self.handle_gc(req_id, max_segments),
        }
    }

    /// Проверяет нужно ли выполнить чекпоинт (заполнение журнала >= 70%)
    pub fn needs_checkpoint(&self) -> bool {
        let journals_since_checkpoint = self
            .journal_sector_cursor
            .saturating_sub(self.last_checkpoint_journal_cursor)
            + self.pending_journal.len().div_ceil(MAX_RECORDS_PER_SECTOR) as u64;
        let threshold = ((self.journal_sectors as u64) * 7 / 10).max(1);
        journals_since_checkpoint >= threshold
    }

    fn journal_records_remaining(&self) -> usize {
        let written = self
            .journal_sector_cursor
            .saturating_sub(self.last_checkpoint_journal_cursor);
        let capacity =
            (self.journal_sectors as u64).saturating_sub(written) * MAX_RECORDS_PER_SECTOR as u64;
        usize::try_from(capacity)
            .unwrap_or(usize::MAX)
            .saturating_sub(self.pending_journal.len())
    }

    pub fn prepare_read(&self, req_id: u64, lba: Lba) -> EngineEffect {
        if lba.0 >= self.total_lbas {
            return EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::OutOfBounds),
            };
        }
        match self.map.get(&lba) {
            None => EngineEffect::CompleteRead {
                req_id,
                data: Box::new([0u8; SECTOR_SIZE]),
            },
            Some(hash) => {
                if let Some(container) = &self.open_container {
                    for (container_hash, _algo, compressed) in &container.slots {
                        if container_hash == hash {
                            let mut out = [0u8; SECTOR_SIZE];
                            if let Ok(()) = decompress_block(*_algo, compressed, &mut out) {
                                return EngineEffect::CompleteRead {
                                    req_id,
                                    data: Box::new(out),
                                };
                            }
                        }
                    }
                }
                let ptr = self.index[hash];
                EngineEffect::ReadPhysContainer { req_id, lba, ptr }
            }
        }
    }

    fn handle_write(
        &mut self,
        req_id: u64,
        lba: Lba,
        data: &[u8; SECTOR_SIZE],
        fua: bool,
    ) -> Vec<EngineEffect> {
        if lba.0 >= self.total_lbas {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::OutOfBounds),
            }];
        }

        if is_zero_block(data) {
            let mut effects = self.handle_discard(req_id, lba, 1);
            if fua {
                // Вставляем эффекты сброса журнала и барьера перед финальным CompleteAck
                let ack = effects.pop();
                effects.extend(self.build_flush_effects());
                if let Some(ack_eff) = ack {
                    effects.push(ack_eff);
                }
            }
            return effects;
        }

        let mut effects = Vec::new();
        let hash_new = hash_block(data);
        let hash_old = self.map.get(&lba).copied().unwrap_or(ContentHash::ZERO);

        if hash_old == hash_new {
            if fua {
                effects.extend(self.build_flush_effects());
            }
            effects.push(EngineEffect::CompleteAck {
                req_id,
                result: Ok(()),
            });
            return effects;
        }

        if self.journal_records_remaining() == 0 {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::NoSpace),
            }];
        }

        let ptr_new = if let Some(&existing_ptr) = self.index.get(&hash_new) {
            *self.refcount.entry(hash_new).or_insert(0) += 1;
            existing_ptr
        } else {
            let (algo, compressed) = compress_adaptive(data);
            let compressed_len = compressed.len();
            let hdr_size = std::mem::size_of::<ContainerHeader>();
            if self.open_container.as_ref().is_some_and(|container| {
                container.slots.len() >= MAX_SLOTS_PER_CONTAINER
                    || hdr_size + container.total_compressed_bytes + compressed_len
                        > CONTAINER_CAPACITY_BYTES
            }) {
                self.flush_open_container(&mut effects);
            }
            if self.open_container.is_none() {
                let Some(base_pba) = self.allocate_container_pba(CONTAINER_RESERVATION_SECTORS)
                else {
                    effects.push(EngineEffect::CompleteAck {
                        req_id,
                        result: Err(CoreError::NoSpace),
                    });
                    return effects;
                };
                self.open_container = Some(OpenContainer {
                    base_pba,
                    slots: Vec::with_capacity(MAX_SLOTS_PER_CONTAINER),
                    total_compressed_bytes: 0,
                    first_journal_record: self.pending_journal.len(),
                });
            }
            let container = self.open_container.as_mut().unwrap();
            let slot_idx = container.slots.len() as u8;
            container.slots.push((hash_new, algo, compressed));
            container.total_compressed_bytes += compressed_len;

            // Вычисляем фактический размер container'а в секторах
            let hdr_size = std::mem::size_of::<ContainerHeader>();
            let total_bytes = hdr_size + container.total_compressed_bytes;
            let sectors_needed = total_bytes.div_ceil(SECTOR_SIZE) as u8;

            let seg_id = SegmentId(
                ((container.base_pba.0 - self.data_start_pba.0) / SECTORS_PER_SEGMENT) as u32,
            );
            let ptr = PhysPtr {
                seg_id,
                pba: container.base_pba,
                len_4k: sectors_needed,
                slot_idx,
                byte_len: compressed_len as u16,
                algo,
            };

            self.index.insert(hash_new, ptr);
            self.refcount.insert(hash_new, 1);
            self.mark_sectors_live(ptr.pba.0, ptr.len_4k as u32);
            ptr
        };

        if !hash_old.is_bot() {
            self.decrement_ref(hash_old, None);
        }
        self.map.insert(lba, hash_new);
        self.lsn.0 += 1;

        let mut rec = JournalRecord {
            lsn: self.lsn.0,
            lba: lba.0,
            hash_old: hash_old.0,
            hash_new: hash_new.0,
            phys_pba: ptr_new.pba.0,
            len_4k: ptr_new.len_4k,
            slot_idx: ptr_new.slot_idx,
            algo: ptr_new.algo as u8,
            op: JournalOp::Write as u8,
            compressed_len: ptr_new.byte_len,
            _pad_u16: 0,
            crc32c: 0,
            _pad_tail: [0u8; 28],
        };
        rec.crc32c = rec.compute_crc();
        self.pending_journal.push(rec);

        if fua {
            effects.extend(self.build_flush_effects());
        }
        effects.push(EngineEffect::CompleteAck {
            req_id,
            result: Ok(()),
        });
        effects
    }

    fn handle_discard(&mut self, req_id: u64, start_lba: Lba, count: u32) -> Vec<EngineEffect> {
        let end = start_lba.0.saturating_add(count as u64);
        if end > self.total_lbas {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::OutOfBounds),
            }];
        }

        let live_blocks = self.map.range(Lba(start_lba.0)..Lba(end)).count();
        if live_blocks > self.journal_records_remaining() {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::NoSpace),
            }];
        }

        for offset in 0..count as u64 {
            let lba = Lba(start_lba.0 + offset);
            if let Some(hash_old) = self.map.remove(&lba) {
                self.decrement_ref(hash_old, None);
                self.lsn.0 += 1;

                let mut rec = JournalRecord {
                    lsn: self.lsn.0,
                    lba: lba.0,
                    hash_old: hash_old.0,
                    hash_new: ContentHash::ZERO.0,
                    phys_pba: 0,
                    len_4k: 0,
                    slot_idx: 0,
                    algo: 0,
                    op: JournalOp::Discard as u8,
                    compressed_len: 0,
                    _pad_u16: 0,
                    crc32c: 0,
                    _pad_tail: [0u8; 28],
                };
                rec.crc32c = rec.compute_crc();
                self.pending_journal.push(rec);
            }
        }

        vec![EngineEffect::CompleteAck {
            req_id,
            result: Ok(()),
        }]
    }

    fn handle_flush(&mut self, req_id: u64) -> Vec<EngineEffect> {
        let mut effects = self.build_flush_effects();
        effects.push(EngineEffect::CompleteAck {
            req_id,
            result: Ok(()),
        });
        effects
    }

    fn flush_open_container(&mut self, effects: &mut Vec<EngineEffect>) {
        if let Some(container) = self.open_container.take() {
            let hdr_size = std::mem::size_of::<ContainerHeader>();
            let total_bytes = hdr_size + container.total_compressed_bytes;
            let sectors_4k = total_bytes.div_ceil(SECTOR_SIZE) as u8;
            let mut buf = vec![0u8; sectors_4k as usize * SECTOR_SIZE];

            let mut header = ContainerHeader {
                magic: MAGIC_CONT,
                slot_count: container.slots.len() as u8,
                total_sectors_4k: sectors_4k,
                _pad: 0,
                sequence_id: self.next_container_seq,
                payload_crc32c: 0,
                header_crc32c: 0,
                _reserved: [0u8; 40],
                slots: [SlotDescriptor {
                    hash: [0u8; 32],
                    offset_in_cont: 0,
                    compressed_len: 0,
                    algo: 0,
                    _pad: [0u8; 3],
                }; 16],
            };
            self.next_container_seq += 1;

            let mut offset = hdr_size;
            for (i, (hash, algo, compressed)) in container.slots.iter().enumerate() {
                header.slots[i] = SlotDescriptor {
                    hash: hash.0,
                    offset_in_cont: offset as u16,
                    compressed_len: compressed.len() as u16,
                    algo: *algo as u8,
                    _pad: [0u8; 3],
                };
                let end = offset + compressed.len();
                buf[offset..end].copy_from_slice(compressed);
                offset = end;
            }

            header.payload_crc32c =
                crc32c::crc32c(&buf[hdr_size..hdr_size + container.total_compressed_bytes]);
            header.header_crc32c = crc32c::crc32c(bytemuck::bytes_of(&header)) ^ 0xFFFFFFFF;

            buf[..hdr_size].copy_from_slice(bytemuck::bytes_of(&header));

            let start = container.base_pba.0;
            let reserved_end = start + CONTAINER_RESERVATION_SECTORS;
            let actual_end = start + u64::from(sectors_4k);
            if self.allocated_ranges.remove(&(start, reserved_end)) {
                self.allocated_ranges.insert((start, actual_end));
                if self.next_free_pba.0 == reserved_end {
                    self.next_free_pba = Pba(actual_end);
                }
            }
            for (hash, _, _) in &container.slots {
                if let Some(ptr) = self.index.get_mut(hash)
                    && ptr.pba == container.base_pba
                {
                    ptr.len_4k = sectors_4k;
                }
            }
            for rec in &mut self.pending_journal[container.first_journal_record..] {
                if rec.phys_pba == start {
                    rec.len_4k = sectors_4k;
                    rec.crc32c = rec.compute_crc();
                }
            }

            effects.push(EngineEffect::WritePhysData {
                pba: container.base_pba,
                aligned_buf: buf,
            });
        }
    }

    fn build_flush_effects(&mut self) -> Vec<EngineEffect> {
        let mut effects = Vec::new();
        let wal_records_remaining = self.journal_records_remaining();

        // Оппортунистический GC: перед закрытием open_container,
        // доупакуйте подготовленные слоты GC move (если есть реальные данные)
        if let Some(container) = &mut self.open_container {
            let hdr_size = std::mem::size_of::<ContainerHeader>();

            // Собираем индексы слотов для перемещения (только если есть реальные сжатые данные)
            let mut slots_added: Vec<usize> = Vec::new();
            for (idx, (hash, algo, compressed, _old_pba, _old_slot_idx, _old_byte_len)) in
                self.gc_move_slots.iter().enumerate()
            {
                if slots_added.len() == wal_records_remaining {
                    break;
                }
                // Пропускаем слоты без реальных данных (в симуляторе данные не копируются)
                if compressed.is_empty() {
                    continue;
                }

                let new_slot_bytes = compressed.len();
                let current_used = container.total_compressed_bytes;
                let new_total = current_used + new_slot_bytes;
                let new_free = (CONTAINER_CAPACITY_BYTES - hdr_size).saturating_sub(new_total);

                // Проверяем есть ли место (нужно >= 4KB свободно после добавления)
                if container.slots.len() < MAX_SLOTS_PER_CONTAINER && new_free >= SECTOR_SIZE {
                    let slot_idx = container.slots.len() as u8;
                    let base_pba = container.base_pba;
                    let est_len_4k = (hdr_size + new_total).div_ceil(SECTOR_SIZE) as u8;
                    let seg_id = SegmentId(
                        ((base_pba.0.saturating_sub(self.data_start_pba.0)) / SECTORS_PER_SEGMENT)
                            as u32,
                    );
                    container.slots.push((*hash, *algo, compressed.clone()));
                    container.total_compressed_bytes += new_slot_bytes;
                    slots_added.push(idx);

                    let new_ptr = PhysPtr {
                        seg_id,
                        pba: base_pba,
                        len_4k: est_len_4k,
                        slot_idx,
                        byte_len: compressed.len() as u16,
                        algo: *algo,
                    };
                    self.index.insert(*hash, new_ptr);
                    self.lsn.0 += 1;

                    let mut rec = JournalRecord {
                        lsn: self.lsn.0,
                        lba: 0,
                        hash_old: hash.0,
                        hash_new: hash.0,
                        phys_pba: base_pba.0,
                        len_4k: est_len_4k,
                        slot_idx,
                        algo: *algo as u8,
                        op: JournalOp::GcMove as u8,
                        compressed_len: compressed.len() as u16,
                        _pad_u16: 0,
                        crc32c: 0,
                        _pad_tail: [0u8; 28],
                    };
                    rec.crc32c = rec.compute_crc();
                    self.pending_journal.push(rec);
                }

                if container.slots.len() >= MAX_SLOTS_PER_CONTAINER {
                    break;
                }
            }

            // Удаляем только перемещенные слоты
            for idx in slots_added.into_iter().rev() {
                self.gc_move_slots.swap_remove(idx);
            }
        }

        self.flush_open_container(&mut effects);

        // Упаковываем накопленные записи журнала в батч-сектора
        if !self.pending_journal.is_empty() {
            for chunk in self.pending_journal.chunks(MAX_RECORDS_PER_SECTOR) {
                let sector = encode_journal_batch(chunk);
                let pba = Pba(self.journal_start_pba.0
                    + (self.journal_sector_cursor % self.journal_sectors as u64));
                self.journal_sector_cursor += 1;
                effects.push(EngineEffect::AppendJournalSector {
                    pba,
                    aligned_buf: sector.to_vec(),
                });
            }
            self.pending_journal.clear();
        }

        // Persist the data and WAL before punching holes in retired containers.
        effects.push(EngineEffect::PhysFlush);
        let deferred = std::mem::take(&mut self.deferred_free);
        for ptr in deferred {
            let start = ptr.pba.0;
            if !self.index.values().any(|p| p.pba == ptr.pba)
                && let Some(range) = self.extent_at(start)
                && self.allocated_ranges.remove(&range)
            {
                let sectors_4k = (range.1 - start) as u32;
                self.clear_sector_liveness(start, sectors_4k);
                effects.push(EngineEffect::PhysDiscard {
                    pba: ptr.pba,
                    sectors_4k,
                });
            }
        }

        effects
    }
    fn handle_read_completed(
        &self,
        req_id: u64,
        ptr: PhysPtr,
        raw_sectors: &[u8],
    ) -> Vec<EngineEffect> {
        let hdr_size = std::mem::size_of::<ContainerHeader>();
        if raw_sectors.len() < hdr_size {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::InvariantViolation("Короткий буфер контейнера")),
            }];
        }
        let header: ContainerHeader = bytemuck::pod_read_unaligned(&raw_sectors[..hdr_size]);
        if header.magic != MAGIC_CONT {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::InvalidMagic),
            }];
        }

        // Проверка header_crc32c (кроме самого поля header_crc32c)
        let mut hdr_for_crc = header;
        hdr_for_crc.header_crc32c = 0;
        let computed_crc = crc32c::crc32c(bytemuck::bytes_of(&hdr_for_crc)) ^ 0xFFFFFFFF;
        if computed_crc != header.header_crc32c {
            return vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::CrcMismatch),
            }];
        }

        let slot = &header.slots[ptr.slot_idx as usize];
        let start = slot.offset_in_cont as usize;
        let end = start + slot.compressed_len as usize;
        let compressed_slice = &raw_sectors[start..end];

        let mut out = [0u8; SECTOR_SIZE];
        match decompress_block(ptr.algo, compressed_slice, &mut out) {
            Ok(()) => vec![EngineEffect::CompleteRead {
                req_id,
                data: Box::new(out),
            }],
            Err(e) => vec![EngineEffect::CompleteAck {
                req_id,
                result: Err(e),
            }],
        }
    }
    fn extent_at(&self, start: u64) -> Option<(u64, u64)> {
        self.allocated_ranges
            .range((start, 0)..=(start, u64::MAX))
            .next()
            .copied()
    }

    fn overlapping_extent(&self, start: u64, end: u64) -> Option<(u64, u64)> {
        self.allocated_ranges
            .range(..=(start, u64::MAX))
            .next_back()
            .filter(|&&(_, existing_end)| start < existing_end)
            .or_else(|| {
                self.allocated_ranges
                    .range((start, u64::MAX)..(end, 0))
                    .next()
            })
            .copied()
    }

    fn allocate_container_pba(&mut self, sectors_needed: u64) -> Option<Pba> {
        let mut candidate = self.next_free_pba.0.max(self.data_start_pba.0);
        let max_pba = self.data_start_pba.0 + (self.total_segments as u64) * SECTORS_PER_SEGMENT;

        for _pass in 0..2 {
            while let Some(end_needed) = candidate.checked_add(sectors_needed)
                && end_needed <= max_pba
            {
                if let Some((_, overlap_end)) = self.overlapping_extent(candidate, end_needed) {
                    candidate = overlap_end;
                    continue;
                }
                let new_pba = Pba(candidate);
                self.allocated_ranges.insert((candidate, end_needed));
                self.next_free_pba = Pba(end_needed);
                return Some(new_pba);
            }
            candidate = self.data_start_pba.0;
        }
        None
    }

    fn decrement_ref(&mut self, hash: ContentHash, _reason: Option<&str>) {
        if let Some(cnt) = self.refcount.get_mut(&hash) {
            *cnt -= 1;
            if *cnt == 0 {
                self.refcount.remove(&hash);
                if let Some(ptr) = self.index.remove(&hash) {
                    // Если это GC move, добавляем в deferred_free, игнорируя gc_move_ptr
                    // gc_move_ptr используется только для отладки/инвариантов
                    self.deferred_free.push(ptr);
                }
            }
        }
    }
    #[expect(dead_code)]
    fn pack_single_container(
        &mut self,
        hash: ContentHash,
        algo: CompressionAlgo,
        compressed: &[u8],
        sectors_4k: u8,
    ) -> Vec<u8> {
        let hdr_size = std::mem::size_of::<ContainerHeader>();
        let mut buf = vec![0u8; sectors_4k as usize * SECTOR_SIZE];
        let payload_crc = crc32c::crc32c(compressed);
        let mut header = ContainerHeader {
            magic: MAGIC_CONT,
            slot_count: 1,
            total_sectors_4k: sectors_4k,
            _pad: 0,
            sequence_id: self.next_container_seq,
            payload_crc32c: payload_crc,
            header_crc32c: 0,
            _reserved: [0u8; 40],
            slots: [SlotDescriptor {
                hash: [0u8; 32],
                offset_in_cont: 0,
                compressed_len: 0,
                algo: 0,
                _pad: [0u8; 3],
            }; 16],
        };
        self.next_container_seq += 1;
        header.slots[0] = SlotDescriptor {
            hash: hash.0,
            offset_in_cont: hdr_size as u16,
            compressed_len: compressed.len() as u16,
            algo: algo as u8,
            _pad: [0u8; 3],
        };
        buf[..hdr_size].copy_from_slice(bytemuck::bytes_of(&header));
        buf[hdr_size..hdr_size + compressed.len()].copy_from_slice(compressed);
        buf
    }

    fn handle_checkpoint(&mut self, req_id: u64) -> Vec<EngineEffect> {
        let mut effects = self.build_flush_effects();

        // Сериализуем снимок LBA-карты
        let entry_count = self.map.len() as u64;
        let record_size: usize = std::mem::size_of::<CowMapSnapshotRecord>();
        let records_bytes: usize = (entry_count as usize) * record_size;
        let header_size: usize = 32;
        let total_payload = header_size + records_bytes;
        let total_bytes = total_payload
            .div_ceil(SECTOR_SIZE)
            .checked_mul(SECTOR_SIZE)
            .unwrap_or(total_payload);
        let cow_root_len_4k = (total_bytes / SECTOR_SIZE) as u32;

        let Some(cow_root_pba) = self.allocate_container_pba(u64::from(cow_root_len_4k)) else {
            // The durable root and its WAL still cover recovery.
            effects.push(EngineEffect::CompleteAck {
                req_id,
                result: Err(CoreError::NoSpace),
            });
            return effects;
        };

        // Выравниваем буфер для снимка
        let mut snapshot_buf = vec![0u8; total_bytes];

        // Заголовок: магия (8) + entry_count (8) + crc32c (4) + _pad (12) = 32 байта
        snapshot_buf[0..8].copy_from_slice(b"PGCR_MAP");
        snapshot_buf[8..16].copy_from_slice(&entry_count.to_le_bytes());

        // Вычисляем CRC32C всех записей
        let mut records_slice = vec![0u8; records_bytes];
        let mut offset = 0usize;
        for (lba, &hash) in &self.map {
            if let Some(&ptr) = self.index.get(&hash) {
                // Ручная сериализация в little-endian
                records_slice[offset..offset + 8].copy_from_slice(&lba.0.to_le_bytes());
                records_slice[offset + 8..offset + 40].copy_from_slice(&hash.0);
                records_slice[offset + 40..offset + 48].copy_from_slice(&ptr.pba.0.to_le_bytes());
                records_slice[offset + 48] = ptr.len_4k;
                records_slice[offset + 49] = ptr.slot_idx;
                records_slice[offset + 50] = ptr.algo as u8;
                records_slice[offset + 51] = 0; // _pad
                records_slice[offset + 52..offset + 54]
                    .copy_from_slice(&ptr.byte_len.to_le_bytes());
                records_slice[offset + 54..offset + 56].fill(0); // _pad2 и остаток до 56 байт
                offset += record_size;
            }
        }

        let crc32c = crc32c::crc32c(&records_slice);
        snapshot_buf[16..20].copy_from_slice(&crc32c.to_le_bytes());
        // _pad[12] уже нулевой

        // Копируем записи после заголовка
        snapshot_buf[32..32 + records_bytes].copy_from_slice(&records_slice);

        let prev_snapshot_to_free = self.prev_cow_root;
        self.prev_cow_root = Some((cow_root_pba.0, cow_root_len_4k));

        // Записываем снимок
        effects.push(EngineEffect::WritePhysData {
            pba: cow_root_pba,
            aligned_buf: snapshot_buf,
        });

        // Физиоческий барьер после записи снимка
        effects.push(EngineEffect::PhysFlush);

        // Записываем обновлённый суперблок
        let new_generation = self.generation + 1;
        let new_checkpoint_lsn = self.lsn.0;
        let new_sb_slot = if self.active_sb_slot == 0 { 1 } else { 0 };
        let new_sb_pba = Pba(new_sb_slot as u64);

        let sb = Superblock {
            magic: MAGIC_SB,
            generation: new_generation,
            checkpoint_lsn: new_checkpoint_lsn,
            total_logical_blocks: self.total_lbas,
            journal_start_pba: self.journal_start_pba.0,
            cow_root_pba: cow_root_pba.0,
            journal_sectors: self.journal_sectors,
            version: FORMAT_VERSION,
            flags: 0,
            total_segments: self.total_segments,
            cow_root_len_4k,
            crc32c: 0,
            _reserved: [0u8; 4096 - 72],
        };

        let mut sb_bytes = vec![0u8; SECTOR_SIZE];
        let sb_slice = bytemuck::bytes_of(&sb);
        sb_bytes[..sb_slice.len()].copy_from_slice(sb_slice);
        sb_bytes[68..72].copy_from_slice(&sb.compute_crc().to_le_bytes());

        effects.push(EngineEffect::WritePhysData {
            pba: new_sb_pba,
            aligned_buf: sb_bytes,
        });
        effects.push(EngineEffect::PhysFlush);

        if let Some((old_pba, old_len)) = prev_snapshot_to_free {
            self.allocated_ranges
                .remove(&(old_pba, old_pba + old_len as u64));
        }

        self.generation = new_generation;
        self.active_sb_slot = new_sb_slot;
        self.last_checkpoint_journal_cursor = self.journal_sector_cursor;

        effects.push(EngineEffect::CompleteAck {
            req_id,
            result: Ok(()),
        });
        effects
    }

    pub fn audit_invariants(&self) -> Result<(), CoreError> {
        let mut actual_counts: HashMap<ContentHash, u64> = HashMap::new();
        for hash in self.map.values() {
            if !self.index.contains_key(hash) {
                return Err(CoreError::InvariantViolation(
                    "Инв. I3: Map ссылается на отсутствующий Index",
                ));
            }
            let rc = self.refcount.get(hash).copied().unwrap_or(0);
            if rc == 0 {
                return Err(CoreError::InvariantViolation(
                    "Инв. I3: Map ссылается на блок с RefCount == 0",
                ));
            }
            *actual_counts.entry(*hash).or_insert(0) += 1;
        }
        if actual_counts != self.refcount {
            return Err(CoreError::InvariantViolation(
                "Инв. I4: Расхождение RefCount и Map",
            ));
        }

        // I5: Проверяем что нет пересекающихся физических экстентов
        // Группируем по start и проверяем пересечения
        use std::collections::BTreeMap;
        let mut max_ends: BTreeMap<u64, u64> = BTreeMap::new();
        for &(start, end) in &self.allocated_ranges {
            max_ends
                .entry(start)
                .and_modify(|e| *e = (*e).max(end))
                .or_insert(end);
        }

        let mut prev_end = 0u64;
        for (start, &end) in &max_ends {
            if *start < prev_end {
                return Err(CoreError::InvariantViolation(
                    "Инв. I5: Пересечение физических экстентов",
                ));
            }
            prev_end = end;
        }

        Ok(())
    }

    fn mark_sectors_live(&mut self, pba: u64, sectors_count: u32) {
        let seg_id = ((pba - self.data_start_pba.0) / SECTORS_PER_SEGMENT) as u32;
        for i in 0..sectors_count {
            let sector_pba = pba + i as u64;
            let offset_in_seg = sector_pba - seg_id as u64 * SECTORS_PER_SEGMENT;
            if self.sector_live.insert((seg_id, offset_in_seg)) {
                *self.segment_live_counts.entry(seg_id).or_insert(0) += 1;
            }
        }
    }

    #[expect(dead_code)]
    fn mark_sectors_dead(&mut self, pba: u64, sectors_count: u32) {
        let seg_id = ((pba - self.data_start_pba.0) / SECTORS_PER_SEGMENT) as u32;
        for i in 0..sectors_count {
            let sector_pba = pba + i as u64;
            let offset_in_seg = sector_pba - seg_id as u64 * SECTORS_PER_SEGMENT;
            if self.sector_live.remove(&(seg_id, offset_in_seg))
                && let Some(count) = self.segment_live_counts.get_mut(&seg_id)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.segment_live_counts.remove(&seg_id);
                }
            }
        }
    }

    fn clear_sector_liveness(&mut self, pba: u64, sectors_count: u32) {
        let seg_id = ((pba - self.data_start_pba.0) / SECTORS_PER_SEGMENT) as u32;
        for i in 0..sectors_count {
            let sector_pba = pba + i as u64;
            let offset_in_seg = sector_pba - seg_id as u64 * SECTORS_PER_SEGMENT;
            if self.sector_live.remove(&(seg_id, offset_in_seg))
                && let Some(count) = self.segment_live_counts.get_mut(&seg_id)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.segment_live_counts.remove(&seg_id);
                }
            }
        }
    }

    fn handle_gc(&mut self, req_id: u64, max_segments: usize) -> Vec<EngineEffect> {
        let mut effects = Vec::new();

        // Всегда выполняем GC при явном вызове RunGc
        effects.extend(self.run_gc_internal(max_segments));

        effects.push(EngineEffect::CompleteAck {
            req_id,
            result: Ok(()),
        });
        effects
    }

    fn run_gc_internal(&mut self, max_segments: usize) -> Vec<EngineEffect> {
        let mut effects = Vec::new();

        // Находим сегменты с live_ratio < 1.0 (любые с мёртвыми данными)
        let mut candidate_segments: Vec<(u32, f64, u64)> = self
            .segment_live_counts
            .iter()
            .filter_map(|(&seg_id, &live_count)| {
                let capacity = SECTORS_PER_SEGMENT;
                let live_ratio = live_count as f64 / (capacity as f64);
                if live_ratio < 1.0 {
                    Some((seg_id, live_ratio, live_count))
                } else {
                    None
                }
            })
            .collect();

        // Сортируем по live_ratio (сначала самые разреженные)
        candidate_segments.sort_by_key(|(idx, _live_ratio, _)| *idx);
        candidate_segments
            .sort_by_key(|(_, live_ratio, _)| std::cmp::Reverse(live_ratio.to_bits()));

        let segments_to_reclaim: Vec<u32> = candidate_segments
            .into_iter()
            .take(max_segments)
            .map(|(seg_id, _, _)| seg_id)
            .collect();

        // Для каждого сегмента-донора собираем живые сжатые срезы
        for seg_id in segments_to_reclaim {
            let segment_live_ptrs: Vec<(ContentHash, PhysPtr)> = self
                .index
                .iter()
                .filter(|(hash, ptr)| {
                    ptr.seg_id.0 == seg_id && self.refcount.get(*hash).copied().unwrap_or(0) > 0
                })
                .map(|(hash, ptr)| (*hash, *ptr))
                .collect();

            if segment_live_ptrs.is_empty() {
                // Сегмент полностью мёртв - просто очищаем его
                self.segment_live_counts.remove(&seg_id);
                continue;
            }

            // Не подменяем реальные данные фейковыми нулями до реализации чтения контейнеров при GC
            let _ = segment_live_ptrs;
        }

        effects.extend(self.build_flush_effects());
        effects
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OpenContainer {
    base_pba: Pba,
    slots: Vec<(ContentHash, CompressionAlgo, Vec<u8>)>,
    total_compressed_bytes: usize,
    first_journal_record: usize,
}
