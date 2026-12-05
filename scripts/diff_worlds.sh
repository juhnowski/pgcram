#!/usr/bin/env bash
# File: scripts/diff_worlds.sh
# Project: pgcram
# Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
# Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
# SPDX-License-Identifier: BUSL-1.1
#
# Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
# Non-production evaluation and benchmarking are permitted.
# Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
set -euo pipefail

WORLDS_DIR="../worlds"
CRATE_NAME="my_storage_crate" # Замените на имя вашего пакета из Cargo.toml
SO_FILES=()

echo "=== Этап 1: Фильтрация миров компилятором и Clippy ==="

for world in "$WORLDS_DIR"/*; do
    if [ -d "$world" ]; then
        echo "Проверка мира: $world"
        (
            cd "$world"
            # Жесткий отсев миров с "флогистонами" и предупреждениями
            cargo clippy --lib -- -D warnings
            cargo build --release --lib
        )
        SO_PATH="$world/target/release/lib${CRATE_NAME}.so"
        if [ -f "$SO_PATH" ]; then
            SO_FILES+=("$SO_PATH")
        fi
    fi
done

if [ "${#SO_FILES[@]}" -lt 2 ]; then
    echo "Недостаточно выживших миров для сравнения (нужно минимум 2, выжило: ${#SO_FILES[@]})."
    exit 1
fi

echo "=== Этап 2: Дифференциальный эксперимент (${#SO_FILES[@]} миров) ==="
cargo run --release --example diff_runner -- "${SO_FILES[@]}"
