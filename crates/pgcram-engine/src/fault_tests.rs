// File: crates/pgcram-engine/src/fault_tests.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
#[cfg(test)]
#[allow(
    clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks,
    clippy::collapsible_if
)]
mod tests {
    use crate::recover::{recover_from_raw, recover_from_raw_with_snapshot};
    use crate::{EngineCore, EngineEffect, EngineEvent};
    use pgcram_core::{
        CoreError, FORMAT_VERSION, Lba, MAGIC_SB, Pba, SECTOR_SIZE, SECTORS_PER_SEGMENT, Superblock,
    };
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    #[allow(
        clippy::manual_is_multiple_of,
        clippy::chunks_exact_to_as_chunks,
        clippy::collapsible_if
    )]
    struct FaultInjectingRamDisk {
        durable_sectors: BTreeMap<u64, [u8; SECTOR_SIZE]>,
        volatile_sectors: BTreeMap<u64, [u8; SECTOR_SIZE]>,
    }

    #[allow(
        clippy::manual_is_multiple_of,
        clippy::chunks_exact_to_as_chunks,
        clippy::collapsible_if
    )]
    impl FaultInjectingRamDisk {
        fn new(total_lbas: u64, total_segments: u32) -> Self {
            let mut disk = Self {
                durable_sectors: BTreeMap::new(),
                volatile_sectors: BTreeMap::new(),
            };

            let mut sb0 = Superblock {
                magic: MAGIC_SB,
                generation: 1,
                checkpoint_lsn: 0,
                total_logical_blocks: total_lbas,
                journal_start_pba: 1024,
                cow_root_pba: 32768,
                version: FORMAT_VERSION,
                flags: 0,
                total_segments,
                journal_sectors: 256,
                cow_root_len_4k: 16,
                crc32c: 0,
                _reserved: [0u8; 4096 - 72],
            };
            sb0.crc32c = sb0.compute_crc();

            let mut sec0 = [0u8; SECTOR_SIZE];
            sec0.copy_from_slice(bytemuck::bytes_of(&sb0));
            disk.durable_sectors.insert(0, sec0);
            disk
        }

        fn write_aligned(&mut self, start_pba: Pba, buf: &[u8]) -> Result<(), CoreError> {
            if buf.len() % SECTOR_SIZE != 0 {
                return Err(CoreError::UnalignedIo);
            }
            for (i, chunk) in buf.chunks_exact(SECTOR_SIZE).enumerate() {
                let mut sec = [0u8; SECTOR_SIZE];
                sec.copy_from_slice(chunk);
                self.volatile_sectors.insert(start_pba.0 + i as u64, sec);
            }
            Ok(())
        }

        fn read_aligned(&self, start_pba: Pba, buf: &mut [u8]) -> Result<(), CoreError> {
            if buf.len() % SECTOR_SIZE != 0 {
                return Err(CoreError::UnalignedIo);
            }
            for (i, chunk) in buf.chunks_exact_mut(SECTOR_SIZE).enumerate() {
                let pba = start_pba.0 + i as u64;
                if let Some(sec) = self
                    .volatile_sectors
                    .get(&pba)
                    .or_else(|| self.durable_sectors.get(&pba))
                {
                    chunk.copy_from_slice(sec);
                } else {
                    chunk.fill(0);
                }
            }
            Ok(())
        }

        fn flush(&mut self) {
            for (pba, sec) in std::mem::take(&mut self.volatile_sectors) {
                self.durable_sectors.insert(pba, sec);
            }
        }

        fn simulate_power_loss(&mut self, corrupt_tail: bool) {
            if corrupt_tail
                && let Some((last_pba, mut partial_sec)) = self.volatile_sectors.pop_last()
            {
                partial_sec[SECTOR_SIZE - 1] ^= 0xFF;
                self.durable_sectors.insert(last_pba, partial_sec);
            }
            self.volatile_sectors.clear();
        }

        fn read_journal_region(&self, start_pba: u64, sectors: u32) -> Vec<u8> {
            let mut out = vec![0u8; sectors as usize * SECTOR_SIZE];
            for i in 0..sectors as u64 {
                if let Some(sec) = self.durable_sectors.get(&(start_pba + i)) {
                    let off = i as usize * SECTOR_SIZE;
                    out[off..off + SECTOR_SIZE].copy_from_slice(sec);
                }
            }
            out
        }
    }

    fn execute_effects_on_disk(
        core: &mut EngineCore,
        disk: &mut FaultInjectingRamDisk,
        effects: Vec<EngineEffect>,
    ) -> Result<Option<[u8; SECTOR_SIZE]>, CoreError> {
        let mut read_res = None;
        for eff in effects {
            match eff {
                EngineEffect::WritePhysData { pba, aligned_buf }
                | EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    disk.write_aligned(pba, &aligned_buf)?;
                }
                EngineEffect::PhysFlush => {
                    disk.flush();
                }
                EngineEffect::PhysDiscard { .. } => {}
                EngineEffect::ReadPhysContainer { req_id, lba, ptr } => {
                    let mut buf = vec![0u8; ptr.len_4k as usize * SECTOR_SIZE];
                    disk.read_aligned(ptr.pba, &mut buf)?;
                    let next = core.step(EngineEvent::ReadContainerCompleted {
                        req_id,
                        lba,
                        ptr,
                        raw_sectors: buf,
                    });
                    if let Some(d) = execute_effects_on_disk(core, disk, next)? {
                        read_res = Some(d);
                    }
                }
                EngineEffect::CompleteRead { data, .. } => read_res = Some(*data),
                EngineEffect::CompleteAck { result, .. } => result?,
            }
        }
        Ok(read_res)
    }

    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn generate_pg_page(pattern_seed: u8) -> [u8; SECTOR_SIZE] {
        let mut page = [0u8; SECTOR_SIZE];
        if pattern_seed == 0 {
            return page;
        }
        page[0..4].copy_from_slice(&[0x00, 0x00, pattern_seed, 0x01]);
        for chunk in page[64..512].as_chunks_mut::<16>().0 {
            chunk.fill(pattern_seed);
        }
        page
    }

    fn write_page(core: &mut EngineCore, lba: u64, seed: u8) -> Vec<EngineEffect> {
        core.step(EngineEvent::Write4k {
            req_id: 0,
            lba: Lba(lba),
            data: Box::new(generate_pg_page(seed)),
            fua: true,
        })
    }

    fn recover_checkpoint(disk: &FaultInjectingRamDisk, core: &EngineCore) -> EngineCore {
        let sb0 = disk.durable_sectors[&0];
        let sb1 = disk.durable_sectors[&1];
        let (root, sectors) = core.prev_cow_root.unwrap();
        let mut snapshot = vec![0; sectors as usize * SECTOR_SIZE];
        disk.read_aligned(Pba(root), &mut snapshot).unwrap();
        let journal = disk.read_journal_region(core.journal_start_pba.0, core.journal_sectors);
        recover_from_raw_with_snapshot(&sb0, &sb1, Some(&snapshot), &journal).unwrap()
    }

    #[test]
    fn allocator_and_wal_wrap_then_checkpoint_again_after_restart() {
        let mut disk = FaultInjectingRamDisk::new(8, 1);
        let mut core = recover_from_raw(&disk.durable_sectors[&0], &[0; SECTOR_SIZE], &[]).unwrap();
        core.journal_sectors = 4;
        core.data_start_pba = Pba(core.journal_start_pba.0 + u64::from(core.journal_sectors));
        core.next_free_pba = core.data_start_pba;

        for lba in 0..3 {
            let effects = write_page(&mut core, lba, lba as u8 + 1);
            execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
        }
        let first_pba = core.index[&core.map[&Lba(0)]].pba;
        core.next_free_pba = Pba(core.data_start_pba.0 + SECTORS_PER_SEGMENT);
        let effects = core.step(EngineEvent::Checkpoint { req_id: 0 });
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
        let (root, _) = core.prev_cow_root.unwrap();
        assert!(root > first_pba.0);
        assert_eq!(core.active_sb_slot, 1);

        // Wrap ordinary allocation as well. It must skip both live data and the snapshot.
        core.next_free_pba = Pba(core.data_start_pba.0 + SECTORS_PER_SEGMENT);
        for lba in 3..5 {
            let effects = write_page(&mut core, lba, lba as u8 + 1);
            execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
            assert!(core.index[&core.map[&Lba(lba)]].pba.0 > root);
        }

        core = recover_checkpoint(&disk, &core);
        assert_eq!(core.active_sb_slot, 1);
        assert_eq!(core.journal_sector_cursor, 5);
        assert_eq!(core.last_checkpoint_journal_cursor, 3);
        let effects = write_page(&mut core, 5, 6);
        assert!(effects.iter().any(|effect| matches!(
            effect, EngineEffect::AppendJournalSector { pba, .. }
                if pba.0 == core.journal_start_pba.0 + 1
        )));
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();

        let effects = core.step(EngineEvent::Checkpoint { req_id: 0 });
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
        assert_eq!(core.active_sb_slot, 0);
        core = recover_checkpoint(&disk, &core);
        for lba in 0..6 {
            let read = core.prepare_read(0, Lba(lba));
            let data = execute_effects_on_disk(&mut core, &mut disk, vec![read]).unwrap();
            assert_eq!(data, Some(generate_pg_page(lba as u8 + 1)));
        }
    }

    #[test]
    fn exhaustion_preserves_the_old_mapping_and_checkpoint_wal() {
        let mut disk = FaultInjectingRamDisk::new(8, 1);
        let mut core = recover_from_raw(&disk.durable_sectors[&0], &[0; SECTOR_SIZE], &[]).unwrap();
        core.journal_sectors = 2;
        core.data_start_pba = Pba(core.journal_start_pba.0 + u64::from(core.journal_sectors));
        core.next_free_pba = core.data_start_pba;

        let effects = write_page(&mut core, 0, 1);
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
        let effects = core.step(EngineEvent::Checkpoint { req_id: 0 });
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();

        let committed = (
            core.generation,
            core.active_sb_slot,
            core.prev_cow_root,
            core.last_checkpoint_journal_cursor,
        );
        let old_hash = core.map[&Lba(0)];
        let old_ptr = core.index[&old_hash];
        let lsn = core.lsn;
        core.allocated_ranges.insert((
            core.next_free_pba.0,
            core.data_start_pba.0 + SECTORS_PER_SEGMENT,
        ));

        let effects = write_page(&mut core, 0, 2);
        assert_eq!(
            execute_effects_on_disk(&mut core, &mut disk, effects),
            Err(CoreError::NoSpace)
        );
        assert_eq!(core.map[&Lba(0)], old_hash);
        assert_eq!(core.index[&old_hash], old_ptr);
        assert_eq!(core.refcount[&old_hash], 1);
        assert_eq!(core.lsn, lsn);

        for lba in 1..3 {
            // Deduplication uses a WAL record without requiring a new extent.
            let effects = write_page(&mut core, lba, 1);
            execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
        }
        let durable = disk.durable_sectors.clone();
        let effects = core.step(EngineEvent::Checkpoint { req_id: 0 });
        assert_eq!(
            execute_effects_on_disk(&mut core, &mut disk, effects),
            Err(CoreError::NoSpace)
        );
        assert_eq!(
            (
                core.generation,
                core.active_sb_slot,
                core.prev_cow_root,
                core.last_checkpoint_journal_cursor
            ),
            committed
        );
        let effects = write_page(&mut core, 3, 1);
        assert_eq!(
            execute_effects_on_disk(&mut core, &mut disk, effects),
            Err(CoreError::NoSpace)
        );
        assert_eq!(disk.durable_sectors, durable);

        core = recover_checkpoint(&disk, &core);
        assert_eq!(core.map.len(), 3);
        let read = core.prepare_read(0, Lba(0));
        assert_eq!(
            execute_effects_on_disk(&mut core, &mut disk, vec![read]).unwrap(),
            Some(generate_pg_page(1)),
        );
        assert_eq!(
            write_page(&mut core, 3, 1),
            vec![EngineEffect::CompleteAck {
                req_id: 0,
                result: Err(CoreError::NoSpace),
            }]
        );
    }

    #[test]
    fn recovery_rejects_snapshot_and_data_at_the_same_pba() {
        let mut disk = FaultInjectingRamDisk::new(8, 1);
        let sb0 = disk.durable_sectors[&0];
        let mut core = recover_from_raw(&sb0, &[0; SECTOR_SIZE], &[]).unwrap();
        let effects = write_page(&mut core, 0, 1);
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();
        let effects = core.step(EngineEvent::Checkpoint { req_id: 0 });
        execute_effects_on_disk(&mut core, &mut disk, effects).unwrap();

        let sb1 = disk.durable_sectors[&1];
        let (root, _) = core.prev_cow_root.unwrap();
        let mut snapshot = disk.durable_sectors[&root];
        // Put the data pointer on top of the snapshot and recompute the record CRC.
        snapshot[72..80].copy_from_slice(&root.to_le_bytes());
        let record_crc = crc32c::crc32c(&snapshot[32..88]);
        snapshot[16..20].copy_from_slice(&record_crc.to_le_bytes());
        assert!(matches!(
            recover_from_raw_with_snapshot(&sb0, &sb1, Some(&snapshot), &[]),
            Err(CoreError::InvariantViolation(_))
        ));
    }

    #[derive(Debug, Clone)]
    enum Op {
        Write { lba: u64, seed: u8, fua: bool },
        Discard { lba: u64 },
        Flush,
        PowerCrash { torn_write: bool },
    }

    fn op_strategy(max_lba: u64) -> impl Strategy<Value = Op> {
        prop_oneof![
            5 => (0..max_lba, 0..6u8, any::<bool>())
                .prop_map(|(lba, seed, fua)| Op::Write { lba, seed, fua }),
            1 => (0..max_lba).prop_map(|lba| Op::Discard { lba }),
            2 => Just(Op::Flush),
            2 => any::<bool>().prop_map(|torn_write| Op::PowerCrash { torn_write }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(500))]

        #[test]
        fn prove_crash_consistency_and_invariants(
            ops in prop::collection::vec(op_strategy(8), 1..80)
        ) {
            let max_lba = 8u64;
            let mut disk = FaultInjectingRamDisk::new(max_lba, 16);
            let sb0 = disk.durable_sectors[&0];
            let sb1 = [0u8; SECTOR_SIZE];
            let mut core = recover_from_raw(&sb0, &sb1, &[]).unwrap();

            let mut flushed_model = vec![[0u8; SECTOR_SIZE]; max_lba as usize];
            let mut current_model = vec![[0u8; SECTOR_SIZE]; max_lba as usize];
            let mut req_id = 1u64;

            for op in ops {
                match op {
                    Op::Write { lba, seed, fua } => {
                        let block = generate_pg_page(seed);
                        let effs = core.step(EngineEvent::Write4k {
                            req_id,
                            lba: Lba(lba),
                            data: Box::new(block),
                            fua,
                        });
                        req_id += 1;
                        execute_effects_on_disk(&mut core, &mut disk, effs).unwrap();
                        current_model[lba as usize] = block;
                        if fua {
                            flushed_model = current_model.clone();
                        }
                    }
                    Op::Discard { lba } => {
                        let effs = core.step(EngineEvent::Discard {
                            req_id,
                            lba: Lba(lba),
                            count: 1,
                        });
                        req_id += 1;
                        execute_effects_on_disk(&mut core, &mut disk, effs).unwrap();
                        current_model[lba as usize] = [0u8; SECTOR_SIZE];
                    }
                    Op::Flush => {
                        let effs = core.step(EngineEvent::Flush { req_id });
                        req_id += 1;
                        execute_effects_on_disk(&mut core, &mut disk, effs).unwrap();
                        flushed_model = current_model.clone();
                    }
                    Op::PowerCrash { torn_write } => {
                        disk.simulate_power_loss(torn_write);
                        let s0 = disk.durable_sectors.get(&0).copied().unwrap_or([0u8; SECTOR_SIZE]);
                        let s1 = disk.durable_sectors.get(&1).copied().unwrap_or([0u8; SECTOR_SIZE]);
                        let j_bytes = disk.read_journal_region(1024, 256);

                        let recovered_once = recover_from_raw(&s0, &s1, &j_bytes).unwrap();
                        let recovered_twice = recover_from_raw(&s0, &s1, &j_bytes).unwrap();
                        prop_assert_eq!(&recovered_once.map, &recovered_twice.map);
                        prop_assert_eq!(&recovered_once.refcount, &recovered_twice.refcount);
                        core = recovered_once;

                        for (lba, expected) in flushed_model.iter().enumerate() {
                            let read_eff = core.prepare_read(req_id, Lba(lba as u64));
                            req_id += 1;
                            let read_data = execute_effects_on_disk(&mut core, &mut disk, vec![read_eff])
                                .unwrap()
                                .unwrap();
                            prop_assert!(&read_data == expected, "LBA {} differs from the flushed model", lba);
                        }
                        core.audit_invariants().unwrap();
                        current_model.clone_from(&flushed_model);
                    }
                }
            }
        }
    }

    #[test]
    fn test_multislot_container_packing() {
        use pgcram_core::ContainerHeader;
        let max_lba = 8u64;
        let mut disk = FaultInjectingRamDisk::new(max_lba, 16);
        let sb0 = disk.durable_sectors[&0];
        let sb1 = [0u8; SECTOR_SIZE];
        let mut core = recover_from_raw(&sb0, &sb1, &[]).unwrap();

        let mut req_id = 1u64;
        let mut expected_data = BTreeMap::new();

        let block1 = generate_pg_page(1);
        let block2 = generate_pg_page(2);
        let block3 = generate_pg_page(3);
        let block4 = generate_pg_page(4);

        for (lba, block) in [(0u64, block1), (1, block2), (2, block3), (3, block4)] {
            let effs = core.step(EngineEvent::Write4k {
                req_id,
                lba: Lba(lba),
                data: Box::new(block),
                fua: false,
            });
            req_id += 1;
            execute_effects_on_disk(&mut core, &mut disk, effs).unwrap();
            expected_data.insert(lba, block);
        }

        let effs = core.step(EngineEvent::Flush { req_id });
        execute_effects_on_disk(&mut core, &mut disk, effs.clone()).unwrap();

        let mut write_phys_count = 0;
        let mut write_phys_slot_count = 0;
        for eff in &effs {
            if let EngineEffect::WritePhysData {
                aligned_buf,
                pba: _,
            } = eff
            {
                write_phys_count += 1;
                let hdr_size = std::mem::size_of::<ContainerHeader>();
                let header: ContainerHeader =
                    bytemuck::pod_read_unaligned(&aligned_buf[..hdr_size]);
                write_phys_slot_count = header.slot_count;
            }
        }

        assert_eq!(
            write_phys_count, 1,
            "Expected exactly 1 WritePhysData for 4 blocks"
        );
        assert!(
            write_phys_slot_count >= 4,
            "Expected at least 4 slots in container header"
        );

        let s0 = disk
            .durable_sectors
            .get(&0)
            .copied()
            .unwrap_or([0u8; SECTOR_SIZE]);
        let s1 = disk
            .durable_sectors
            .get(&1)
            .copied()
            .unwrap_or([0u8; SECTOR_SIZE]);
        let j_bytes = disk.read_journal_region(1024, 256);

        core = recover_from_raw(&s0, &s1, &j_bytes).unwrap();

        for (lba, expected_block) in expected_data {
            let read_eff = core.prepare_read(req_id, Lba(lba));
            req_id += 1;
            let read_data = execute_effects_on_disk(&mut core, &mut disk, vec![read_eff])
                .unwrap()
                .unwrap();
            assert_eq!(read_data, expected_block);
        }
    }
}
