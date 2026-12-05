// File: crates/pgcram-codec/src/lib.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.

use pgcram_core::{CompressionAlgo, ContentHash, CoreError, SECTOR_SIZE};

pub fn is_zero_block(block: &[u8; SECTOR_SIZE]) -> bool {
    let (prefix, aligned, suffix) = unsafe { block.align_to::<u128>() };
    prefix.iter().all(|&b| b == 0)
        && aligned.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

pub fn hash_block(block: &[u8; SECTOR_SIZE]) -> ContentHash {
    let digest = blake3::hash(block);
    ContentHash(*digest.as_bytes())
}

pub fn compress_block(
    block: &[u8; SECTOR_SIZE],
    preferred: CompressionAlgo,
) -> (CompressionAlgo, Vec<u8>) {
    match preferred {
        CompressionAlgo::Raw => (CompressionAlgo::Raw, block.to_vec()),
        CompressionAlgo::Lz4 => {
            let compressed = lz4_flex::compress(block);
            if compressed.len() < SECTOR_SIZE - 64 {
                (CompressionAlgo::Lz4, compressed)
            } else {
                (CompressionAlgo::Raw, block.to_vec())
            }
        }
        CompressionAlgo::Zstd => match zstd::bulk::compress(block, 1) {
            Ok(compressed) if compressed.len() < SECTOR_SIZE - 64 => {
                (CompressionAlgo::Zstd, compressed)
            }
            _ => (CompressionAlgo::Raw, block.to_vec()),
        },
    }
}

/// Адаптивный выбор алгоритма сжатия на основе анализа энтропии/сжимаемости блока.
/// Возваращает выбранный алгоритм и сжатые данные.
pub fn compress_adaptive(block: &[u8; SECTOR_SIZE]) -> (CompressionAlgo, Vec<u8>) {
    // Быстрая эвристика: считаем частоту самого частого байта
    // Высокая повторяемость (dense) -> Zstd может дать хороший выигрыш
    // Низкая повторяемость (high entropy) -> Raw
    // Средняя -> LZ4

    let mut freq = [0u64; 256];
    for &b in block.iter() {
        freq[b as usize] += 1;
    }

    let max_freq = *freq.iter().max().unwrap_or(&0) as f64;
    let entropy_ratio = max_freq / SECTOR_SIZE as f64;

    // Если доминирующий байт > 30% блока -> плотные данные, пробуем Zstd
    // Если доминирующий байт > 10% но < 30% -> умеренно сжимаемые данные, используем LZ4
    // Иначе -> высокая энтропия, оставляем Raw

    if entropy_ratio > 0.30 {
        // Плотные повторяющиеся данные -> пробуем Zstd
        match zstd::bulk::compress(block, 1) {
            Ok(compressed) if compressed.len() < SECTOR_SIZE / 3 => {
                // Zstd даёт >3x сжатие
                (CompressionAlgo::Zstd, compressed)
            }
            Ok(compressed) if compressed.len() < SECTOR_SIZE - 64 => {
                // Zstd даёт хоть какой-то выигрыш, проверяем LZ4
                let lz4_compressed = lz4_flex::compress(block);
                if lz4_compressed.len() < compressed.len() {
                    (CompressionAlgo::Lz4, lz4_compressed)
                } else {
                    (CompressionAlgo::Zstd, compressed)
                }
            }
            _ => {
                // Zstd не дал выигрыша -> пробуем LZ4
                let lz4_compressed = lz4_flex::compress(block);
                if lz4_compressed.len() < SECTOR_SIZE - 64 {
                    (CompressionAlgo::Lz4, lz4_compressed)
                } else {
                    (CompressionAlgo::Raw, block.to_vec())
                }
            }
        }
    } else if entropy_ratio > 0.10 {
        // Умеренная сжимаемость -> LZ4 (быстрее Zstd)
        let compressed = lz4_flex::compress(block);
        if compressed.len() < SECTOR_SIZE - 64 {
            (CompressionAlgo::Lz4, compressed)
        } else {
            (CompressionAlgo::Raw, block.to_vec())
        }
    } else {
        // Высокая энтропия (белый шум) -> Raw
        (CompressionAlgo::Raw, block.to_vec())
    }
}

pub fn decompress_block(
    algo: CompressionAlgo,
    compressed: &[u8],
    out: &mut [u8; SECTOR_SIZE],
) -> Result<(), CoreError> {
    match algo {
        CompressionAlgo::Raw => {
            if compressed.len() != SECTOR_SIZE {
                return Err(CoreError::InvariantViolation("Неверный размер RAW-блока"));
            }
            out.copy_from_slice(compressed);
            Ok(())
        }
        CompressionAlgo::Lz4 => {
            let written = lz4_flex::decompress_into(compressed, out)
                .map_err(|_| CoreError::InvariantViolation("Ошибка распаковки LZ4"))?;
            if written != SECTOR_SIZE {
                return Err(CoreError::InvariantViolation("Неполный блок LZ4"));
            }
            Ok(())
        }
        CompressionAlgo::Zstd => {
            let written = zstd::bulk::decompress_to_buffer(compressed, out)
                .map_err(|_| CoreError::InvariantViolation("Ошибка распаковки Zstd"))?;
            if written != SECTOR_SIZE {
                return Err(CoreError::InvariantViolation("Неполный блок Zstd"));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_adaptive_codec_selection() {
        // 1. Повторяющиеся данные (низкая энтропия) - должен выбрать Zstd или Lz4 со сжатием > 2x
        let mut dense_block = [0u8; SECTOR_SIZE];
        dense_block[0..100].copy_from_slice(&[0xAA; 100]); // Повторяющиеся данные
        for i in 100..SECTOR_SIZE {
            dense_block[i] = dense_block[i % 100]; // Циклический паттерн
        }

        let (algo_dense, compressed_dense) = compress_adaptive(&dense_block);
        let compression_ratio = SECTOR_SIZE as f64 / compressed_dense.len() as f64;

        // Проверяем, что выбран Zstd или Lz4 (не Raw) и сжатие > 2x
        assert_ne!(
            algo_dense,
            CompressionAlgo::Raw,
            "Повторяющиеся данные должны сжиматься"
        );
        assert!(
            compression_ratio > 2.0,
            "Сжатие должно быть >2x, получено {}x",
            compression_ratio
        );

        // Проверка Аксиомы A2: decompress_block возвращает исходный блок
        let mut decompressed = [0u8; SECTOR_SIZE];
        decompress_block(algo_dense, &compressed_dense, &mut decompressed).unwrap();
        assert_eq!(
            &decompressed, &dense_block,
            "Распакованные данные должны совпадать"
        );

        // 2. Псевдослучайный шум (высокая энтропия) - должен выбрать Raw
        // Используем паттерн с низкой повторяемостью (каждый байт уникален почти везде)
        let mut high_entropy_block = [0u8; SECTOR_SIZE];
        for (i, byte) in high_entropy_block.iter_mut().enumerate().take(SECTOR_SIZE) {
            *byte = ((i * 7919) & 0xFF) as u8;
        }

        let (algo_entropy, compressed_entropy) = compress_adaptive(&high_entropy_block);
        assert_eq!(
            algo_entropy,
            CompressionAlgo::Raw,
            "Высокая энтропия должна вести к Raw"
        );
        assert_eq!(
            compressed_entropy.len(),
            SECTOR_SIZE,
            "Raw блок должен иметь полный размер"
        );

        // Проверка Аксиомы A2 для Raw
        let mut decompressed_entropy = [0u8; SECTOR_SIZE];
        decompress_block(algo_entropy, &compressed_entropy, &mut decompressed_entropy).unwrap();
        assert_eq!(
            &decompressed_entropy, &high_entropy_block,
            "Распакованные данные должны совпадать"
        );
    }
}
