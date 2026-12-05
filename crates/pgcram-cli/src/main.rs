// File: crates/pgcram-cli/src/main.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.

use pgcram_core::{CompressionAlgo, MAGIC_SB, SECTOR_SIZE};
use pgcram_engine::recover::recover_from_raw_with_snapshot;
use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::process;

struct ParsedSb {
    valid: bool,
    generation: u64,
    checkpoint_lsn: u64,
    total_logical_blocks: u64,
    journal_start_pba: u64,
    cow_root_pba: u64,
    total_segments: u32,
    journal_sectors: u32,
    cow_root_len_4k: u32,
}

fn parse_sb(buf: &[u8; SECTOR_SIZE]) -> ParsedSb {
    let valid = buf[0..8] == MAGIC_SB;
    let generation = u64::from_le_bytes(buf[8..16].try_into().unwrap());
    let checkpoint_lsn = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    let total_logical_blocks = u64::from_le_bytes(buf[24..32].try_into().unwrap());
    let journal_start_pba = u64::from_le_bytes(buf[32..40].try_into().unwrap());
    let cow_root_pba = u64::from_le_bytes(buf[40..48].try_into().unwrap());
    let total_segments = u32::from_le_bytes(buf[56..60].try_into().unwrap());
    let journal_sectors = u32::from_le_bytes(buf[60..64].try_into().unwrap());
    let cow_root_len_4k = u32::from_le_bytes(buf[64..68].try_into().unwrap());

    ParsedSb {
        valid,
        generation,
        checkpoint_lsn,
        total_logical_blocks,
        journal_start_pba,
        cow_root_pba,
        total_segments,
        journal_sectors,
        cow_root_len_4k,
    }
}

fn read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("Ошибка позиционирования на смещение {offset}: {e}"))?;
    file.read_exact(buf)
        .map_err(|e| format!("Ошибка чтения {} байт по смещению {offset}: {e}", buf.len()))?;
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB ({bytes} B)", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB ({bytes} B)", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB ({bytes} B)", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn print_usage() {
    eprintln!("Использование:");
    eprintln!("  pgcram-cli stats --backing <путь_к_образу>");
}

fn run_stats(backing_path: &str) -> Result<(), String> {
    let mut file = File::open(backing_path)
        .map_err(|e| format!("Не удалось открыть файл образа '{backing_path}': {e}"))?;

    let backing_file_len = file
        .metadata()
        .map_err(|e| format!("Не удалось получить метаданные файла: {e}"))?
        .len();

    let mut sb0_sector = [0u8; SECTOR_SIZE];
    let mut sb1_sector = [0u8; SECTOR_SIZE];
    read_exact_at(&mut file, 0, &mut sb0_sector)?;
    read_exact_at(&mut file, SECTOR_SIZE as u64, &mut sb1_sector)?;

    let sb0 = parse_sb(&sb0_sector);
    let sb1 = parse_sb(&sb1_sector);

    let active_sb = match (sb0.valid, sb1.valid) {
        (true, true) => {
            if sb1.generation > sb0.generation {
                &sb1
            } else {
                &sb0
            }
        }
        (true, false) => &sb0,
        (false, true) => &sb1,
        (false, false) => {
            return Err("В файле образа не найдено ни одного валидного суперблока PGCRAM".into());
        }
    };

    let journal_bytes_len = (active_sb.journal_sectors as usize) * SECTOR_SIZE;
    let mut journal_bytes = vec![0u8; journal_bytes_len];
    read_exact_at(
        &mut file,
        active_sb.journal_start_pba * SECTOR_SIZE as u64,
        &mut journal_bytes,
    )?;

    let cow_snapshot_bytes = if active_sb.cow_root_pba > 0 && active_sb.cow_root_len_4k > 0 {
        let snap_len = (active_sb.cow_root_len_4k as usize) * SECTOR_SIZE;
        let mut snap_buf = vec![0u8; snap_len];
        read_exact_at(
            &mut file,
            active_sb.cow_root_pba * SECTOR_SIZE as u64,
            &mut snap_buf,
        )?;
        Some(snap_buf)
    } else {
        None
    };

    let core = recover_from_raw_with_snapshot(
        &sb0_sector,
        &sb1_sector,
        cow_snapshot_bytes.as_deref(),
        &journal_bytes,
    )
    .map_err(|e| format!("Ошибка восстановления метаданных: {e:?}"))?;

    // Подсчёт точных метрик дедупликации и сжатия
    let logical_blocks = core.map.len() as u64;
    let unique_blocks = core.index.len() as u64;
    let dedup_saved_blocks = logical_blocks.saturating_sub(unique_blocks);

    let mut raw_blocks = 0u64;
    let mut lz4_blocks = 0u64;
    let mut zstd_blocks = 0u64;
    let mut compressed_payload_bytes = 0u64;

    for ptr in core.index.values() {
        match ptr.algo {
            CompressionAlgo::Raw => raw_blocks += 1,
            CompressionAlgo::Lz4 => lz4_blocks += 1,
            CompressionAlgo::Zstd => zstd_blocks += 1,
        }
        let stored_len = if ptr.byte_len == 0 {
            SECTOR_SIZE as u64
        } else {
            ptr.byte_len as u64
        };
        compressed_payload_bytes += stored_len;
    }

    let logical_bytes = logical_blocks * SECTOR_SIZE as u64;
    let unique_uncompressed_bytes = unique_blocks * SECTOR_SIZE as u64;

    let allocated_sectors_4k: u64 = core
        .allocated_ranges
        .iter()
        .map(|(start, end)| end.saturating_sub(*start))
        .sum();
    let allocated_phys_bytes = allocated_sectors_4k * SECTOR_SIZE as u64;

    let dedup_ratio = if unique_blocks > 0 {
        logical_blocks as f64 / unique_blocks as f64
    } else {
        1.0
    };

    let compression_ratio = if compressed_payload_bytes > 0 {
        unique_uncompressed_bytes as f64 / compressed_payload_bytes as f64
    } else {
        1.0
    };

    let effective_payload_ratio = if compressed_payload_bytes > 0 {
        logical_bytes as f64 / compressed_payload_bytes as f64
    } else {
        1.0
    };

    let effective_container_ratio = if allocated_phys_bytes > 0 {
        logical_bytes as f64 / allocated_phys_bytes as f64
    } else {
        1.0
    };

    let space_savings_pct = if logical_bytes > 0 {
        (1.0 - (compressed_payload_bytes as f64 / logical_bytes as f64)) * 100.0
    } else {
        0.0
    };

    println!("==================================================================");
    println!("  СТАТИСТИКА ХРАНИЛИЩА PGCRAM: {backing_path}");
    println!("==================================================================");
    println!("Суперблок и геометрия:");
    println!("  Поколение (Generation)      : {}", active_sb.generation);
    println!(
        "  LSN последнего чекпоинта    : {}",
        active_sb.checkpoint_lsn
    );
    println!("  Текущий LSN ядра            : {}", core.lsn.0);
    println!(
        "  Логическая ёмкость диска    : {} ({} блоков по 4 KiB)",
        format_bytes(active_sb.total_logical_blocks * SECTOR_SIZE as u64),
        active_sb.total_logical_blocks
    );
    println!(
        "  Сегменты данных             : {} сегментов ({} секторов WAL)",
        active_sb.total_segments, active_sb.journal_sectors
    );
    println!(
        "  Размер файла образа (stat)  : {}",
        format_bytes(backing_file_len)
    );
    println!();
    println!("Дедупликация (BLAKE3):");
    println!("  Активных логических блоков  : {logical_blocks}");
    println!("  Уникальных физических блоков: {unique_blocks}");
    println!("  Сэкономлено дубликатов      : {dedup_saved_blocks} блоков");
    println!("  Коэффициент дедупликации    : {dedup_ratio:.2}x");
    println!();
    println!("Сжатие уникальных блоков (4 KiB):");
    println!("  Zstd                        : {zstd_blocks} блоков");
    println!("  LZ4                         : {lz4_blocks} блоков");
    println!("  Raw (несжимаемые)           : {raw_blocks} блоков");
    println!(
        "  Уникальные данные ДО сжатия : {}",
        format_bytes(unique_uncompressed_bytes)
    );
    println!(
        "  Уникальные данные ПОСЛЕ     : {}",
        format_bytes(compressed_payload_bytes)
    );
    println!("  Чистый коэффициент сжатия   : {compression_ratio:.2}x");
    println!();
    println!("Итоговая эффективность:");
    println!(
        "  Логический объём данных     : {}",
        format_bytes(logical_bytes)
    );
    println!(
        "  Выделено контейнеров на диске: {} ({allocated_sectors_4k} секторов 4 KiB)",
        format_bytes(allocated_phys_bytes)
    );
    println!(
        "  Data Reduction (по payload) : {effective_payload_ratio:.2}x (экономия {space_savings_pct:.1}%)"
    );
    println!(
        "  Data Reduction (с учётом выравнивания контейнеров): {effective_container_ratio:.2}x"
    );
    println!("==================================================================");

    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        process::exit(1);
    }

    match args[1].as_str() {
        "stats" => {
            let mut backing: Option<String> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--backing" | "-b" => {
                        if i + 1 >= args.len() {
                            eprintln!("Ошибка: после {} ожидается путь к файлу", args[i]);
                            process::exit(1);
                        }
                        backing = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--help" | "-h" => {
                        print_usage();
                        return;
                    }
                    other => {
                        eprintln!("Неизвестный аргумент: {other}");
                        print_usage();
                        process::exit(1);
                    }
                }
            }

            let Some(path) = backing else {
                eprintln!("Ошибка: не указан обязательный параметр --backing <путь>");
                print_usage();
                process::exit(1);
            };
            if let Err(err) = run_stats(&path) {
                eprintln!("Ошибка: {err}");
                process::exit(1);
            }
        }
        "--help" | "-h" => print_usage(),
        other => {
            eprintln!("Неизвестная команда: {other}");
            print_usage();
            process::exit(1);
        }
    }
}
