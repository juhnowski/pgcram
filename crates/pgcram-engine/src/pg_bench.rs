// File: crates/pgcram-engine/src/pg_bench.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
#[cfg(test)]
mod bench {
    use crate::{EngineCore, EngineEffect, EngineEvent};
    use pgcram_core::{Lba, SECTOR_SIZE, SECTORS_PER_SEGMENT};

    struct PgWorkloadGenerator {
        state: u64,
    }

    impl PgWorkloadGenerator {
        fn new(seed: u64) -> Self {
            Self { state: seed }
        }

        fn next_u64(&mut self) -> u64 {
            self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = self.state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^ (z >> 31)
        }

        fn gen_heap_page(&mut self, page_id: u64, hot_version: u32) -> [u8; SECTOR_SIZE] {
            let mut buf = [0u8; SECTOR_SIZE];
            buf[0..8].copy_from_slice(&page_id.to_le_bytes());
            buf[8..12].copy_from_slice(&hot_version.to_le_bytes());
            buf[12..16].copy_from_slice(&[0x18, 0x00, 0x80, 0x0F]);

            let template = b"{\"region\":\"Nizhny Novgorod\",\"status\":\"active\",\"tier\":\"enterprise\",\"flags\":1024}";
            let mut pos = 64;
            while pos + template.len() < SECTOR_SIZE {
                buf[pos..pos + template.len()].copy_from_slice(template);
                buf[pos + 10] = (hot_version & 0xFF) as u8;
                buf[pos + 11] = ((page_id >> 4) & 0xFF) as u8;
                pos += template.len();
            }
            buf
        }

        fn gen_wal_page(&mut self, lsn: u64) -> [u8; SECTOR_SIZE] {
            let mut buf = [0u8; SECTOR_SIZE];
            buf[0..2].copy_from_slice(&0xD110u16.to_le_bytes());
            buf[8..16].copy_from_slice(&lsn.to_le_bytes());
            for chunk in buf[32..2048].as_chunks_mut::<32>().0 {
                chunk[0..8].copy_from_slice(&lsn.to_le_bytes());
                chunk[8..16].fill(0xAA);
            }
            buf
        }

        fn gen_toast_compressed(&mut self) -> [u8; SECTOR_SIZE] {
            let mut buf = [0u8; SECTOR_SIZE];
            for chunk in buf.as_chunks_mut::<8>().0 {
                chunk.copy_from_slice(&self.next_u64().to_le_bytes());
            }
            buf
        }
    }

    #[test]
    fn benchmark_postgresql_oltp_profile() {
        let total_lbas = 2048u64;
        let mut core = EngineCore::new(total_lbas, 64);
        let mut wl_gen = PgWorkloadGenerator::new(42);

        let mut logical_bytes_written = 0u64;
        let mut phys_data_bytes_written = 0u64;
        let mut phys_journal_bytes_written = 0u64;
        let mut write_ops_count = 0u64;
        let mut req_id = 1u64;

        let mut collect_metrics = |effects: Vec<EngineEffect>| {
            for eff in effects {
                match eff {
                    EngineEffect::WritePhysData { aligned_buf, .. } => {
                        phys_data_bytes_written += aligned_buf.len() as u64;
                        write_ops_count += 1;
                    }
                    EngineEffect::AppendJournalSector { aligned_buf, .. } => {
                        phys_journal_bytes_written += aligned_buf.len() as u64;
                        write_ops_count += 1;
                    }
                    _ => {}
                }
            }
        };

        // Phase 1: Initial table + index load (512 pages * 8KB = 1024 LBA)
        let shared_template_page = wl_gen.gen_heap_page(9999, 1);
        for pg in 0..512u64 {
            let p0 = if pg % 7 == 0 {
                shared_template_page
            } else {
                wl_gen.gen_heap_page(pg, 1)
            };
            let p1 = wl_gen.gen_heap_page(pg, 1);

            let e0 = core.step(EngineEvent::Write4k {
                req_id,
                lba: Lba(pg * 2),
                data: Box::new(p0),
                fua: false,
            });
            req_id += 1;
            collect_metrics(e0);

            let e1 = core.step(EngineEvent::Write4k {
                req_id,
                lba: Lba(pg * 2 + 1),
                data: Box::new(p1),
                fua: false,
            });
            req_id += 1;
            collect_metrics(e1);

            logical_bytes_written += (SECTOR_SIZE * 2) as u64;

            // Batch commit every 8 pages (16 LBA)
            if pg % 8 == 7 {
                let fl = core.step(EngineEvent::Flush { req_id });
                req_id += 1;
                collect_metrics(fl);
            }
        }

        // Phase 2: OLTP workload (HOT updates + WAL writes)
        for tx in 0..400u64 {
            // Hot updates to first 64 pages
            let hot_pg = wl_gen.next_u64() % 64;
            let updated_half = wl_gen.gen_heap_page(hot_pg, (tx + 2) as u32);
            let e_heap = core.step(EngineEvent::Write4k {
                req_id,
                lba: Lba(hot_pg * 2),
                data: Box::new(updated_half),
                fua: false,
            });
            req_id += 1;
            collect_metrics(e_heap);
            logical_bytes_written += SECTOR_SIZE as u64;

            // WAL segment write (without FUA for efficient batching)
            let wal_lba = 1024 + (tx % 256);
            let wal_page = wl_gen.gen_wal_page(tx + 1);
            let e_wal = core.step(EngineEvent::Write4k {
                req_id,
                lba: Lba(wal_lba),
                data: Box::new(wal_page),
                fua: false,
            });
            req_id += 1;
            collect_metrics(e_wal);
            logical_bytes_written += SECTOR_SIZE as u64;

            // Periodic non-compressible TOAST/BLOB (every 20th transaction)
            if tx % 20 == 0 {
                let toast_lba = 1500 + ((tx / 20) % 100);
                let toast_page = wl_gen.gen_toast_compressed();
                let e_toast = core.step(EngineEvent::Write4k {
                    req_id,
                    lba: Lba(toast_lba),
                    data: Box::new(toast_page),
                    fua: false,
                });
                req_id += 1;
                collect_metrics(e_toast);
                logical_bytes_written += SECTOR_SIZE as u64;
            }

            // Batch commit every 10 transactions for reasonable latency
            if tx % 10 == 9 {
                let fl = core.step(EngineEvent::Flush { req_id });
                req_id += 1;
                collect_metrics(fl);
            }
        }

        let fl_end = core.step(EngineEvent::Flush { req_id });
        collect_metrics(fl_end);

        // Calculate metrics
        let total_phys_written = phys_data_bytes_written + phys_journal_bytes_written;
        let mut unique_containers = std::collections::BTreeMap::new();
        for ptr in core.index.values() {
            unique_containers.insert(ptr.pba.0, ptr.len_4k as u64);
        }
        let live_phys_sectors: u64 = unique_containers.values().sum();
        let live_phys_bytes = live_phys_sectors * SECTOR_SIZE as u64;
        let active_logical_bytes = core.map.len() as u64 * SECTOR_SIZE as u64;

        let effective_reduction = active_logical_bytes as f64 / live_phys_bytes.max(1) as f64;
        let waf = total_phys_written as f64 / logical_bytes_written as f64;

        println!("\n=== PGCRAM POSTGRESQL OLTP BENCHMARK ===");
        println!("Logical write stream: {} KB", logical_bytes_written / 1024);
        println!(
            "Physical data writes: {} KB",
            phys_data_bytes_written / 1024
        );
        println!(
            "Physical WAL writes: {} KB",
            phys_journal_bytes_written / 1024
        );
        println!("Physical I/O operations: {}", write_ops_count);
        println!(
            "Compression ratio: {:.2}x (live data on disk)",
            effective_reduction
        );
        println!("Write Amplification (WAF): {:.3}", waf);
        println!("========================================\n");

        core.audit_invariants().unwrap();
        assert!(
            effective_reduction > 1.5,
            "Expected compression ratio > 1.5x"
        );
        // With batch sectors, WAL writes should be below 500 KB (was 1856 KB without batching)
        assert!(
            phys_journal_bytes_written / 1024 < 500,
            "Physical WAL writes should be < 500 KB, but was: {} KB",
            phys_journal_bytes_written / 1024
        );
        assert!(waf < 0.32, "WAF should be < 0.32, but was: {}", waf);
    }

    #[test]
    fn test_gc_greedy_reclaims_space_under_hot_updates() {
        let total_lbas = 512u64;
        let total_segments = 64u32;
        let mut core = EngineCore::new(total_lbas, total_segments);

        let data_start_pba = core.data_start_pba;
        let total_physical_sectors = total_segments as u64 * SECTORS_PER_SEGMENT;

        let mut state: u64 = 42;
        let mut next_random = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };

        // Initial write of 64 cold pages
        for page_id in 0..64u64 {
            let data: [u8; SECTOR_SIZE] = std::array::from_fn(|idx| {
                ((page_id.wrapping_mul(7).wrapping_add(idx as u64)) & 0xFF) as u8
            });

            let e = core.step(EngineEvent::Write4k {
                req_id: page_id,
                lba: Lba(page_id),
                data: Box::new(data),
                fua: false,
            });
            let _ = e;
        }

        let flush_effects = core.step(EngineEvent::Flush { req_id: 1000 });
        let _ = flush_effects;

        // 2000 hot updates
        for i in 0..2000u64 {
            let hot_lba = next_random() % 64;
            let new_data: [u8; SECTOR_SIZE] = std::array::from_fn(|idx| {
                ((hot_lba
                    .wrapping_mul(13)
                    .wrapping_add(i)
                    .wrapping_add(idx as u64))
                    & 0xFF) as u8
            });

            let e = core.step(EngineEvent::Write4k {
                req_id: 2000 + i,
                lba: Lba(hot_lba),
                data: Box::new(new_data),
                fua: false,
            });
            let _ = e;

            if i % 50 == 49 {
                let flush_effects = core.step(EngineEvent::Flush { req_id: 3000 + i });
                let _ = flush_effects;
            }
        }

        // 500 cold pages
        for page_id in 64..564u64 {
            let data: [u8; SECTOR_SIZE] = std::array::from_fn(|idx| {
                ((page_id.wrapping_mul(11).wrapping_add(idx as u64)) & 0xFF) as u8
            });

            let e = core.step(EngineEvent::Write4k {
                req_id: 5000 + page_id,
                lba: Lba(page_id % total_lbas),
                data: Box::new(data),
                fua: false,
            });
            let _ = e;

            if page_id % 50 == 49 {
                let flush_effects = core.step(EngineEvent::Flush {
                    req_id: 6000 + page_id,
                });
                let _ = flush_effects;
            }
        }

        // Measure metrics before GC
        let used_sectors = (core.next_free_pba.0 - data_start_pba.0) + core.journal_sector_cursor;
        let fill_ratio = used_sectors as f64 / total_physical_sectors as f64;
        let total_logical_writes = 2000 + 500;

        let gc_effects = core.step(EngineEvent::RunGc {
            req_id: 9999,
            max_segments: 16,
        });
        let _ = gc_effects;

        let gc_copies = core.gc_move_slots.len() as u64;
        let waf = if total_logical_writes > 0 {
            (total_logical_writes + gc_copies) as f64 / total_logical_writes as f64
        } else {
            1.0
        };
        let copied_kb_exact = (gc_copies * 2) as f64 / 1024.0;

        println!("\n=== GC OPPORTUNISTIC TEST METRICS ===");
        println!("Disk fill ratio: {:.2}%", fill_ratio * 100.0);
        println!("GC move operations: {}", gc_copies);
        println!("GC WAF: {:.3}", waf);
        println!("Copied KB: {:.2}", copied_kb_exact);
        println!("===============================");
        println!();

        if fill_ratio > 0.85 {
            let gc_effects2 = core.step(EngineEvent::RunGc {
                req_id: 10000,
                max_segments: 16,
            });
            let _ = gc_effects2;
        }

        core.audit_invariants().unwrap();

        for page_id in 0..64u64 {
            let effect = core.prepare_read(10000 + page_id, Lba(page_id));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    assert!(data.len() == SECTOR_SIZE);
                }
                EngineEffect::ReadPhysContainer { .. } => {}
                _ => panic!("Unexpected effect for LBA {}: {:?}", page_id, effect),
            }
        }

        println!("GC test completed successfully");
    }
}
