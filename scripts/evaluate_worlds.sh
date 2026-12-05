#!/usr/bin/env bash
# File: scripts/evaluate_worlds.sh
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

if [ ! -d "$WORLDS_DIR" ] || [ -z "$(ls -A "$WORLDS_DIR" 2>/dev/null)" ]; then
    echo "Директория $WORLDS_DIR пуста. Создайте параллельные треды (Git Worktree) в панели агентов Zed."
    exit 1
fi

printf "\n%-28s | %-12s | %-18s | %-12s\n" "МИР (WORKTREE)" "CLIPPY/TYPES" "PROPTEST (500 CRASH)" "ВРЕМЯ (СЕК)"
printf -- "--------------------------------------------------------------------------------\n"

for world in "$WORLDS_DIR"/*; do
    [ -d "$world" ] || continue
    world_name=$(basename "$world")

    # Фильтр 1: Компиляция и строгий Clippy
    if ! (cd "$world" && cargo clippy --workspace --all-targets -- -D warnings >/dev/null 2>&1); then
        printf "%-28s | %-12s | %-18s | %-12s\n" "$world_name" "FAIL (Сбор)" "ПРОПУЩЕНО" "-"
        continue
    fi

    # Фильтр 2: Генеративный тест отказов в release-режиме + замер времени
    start_ts=$(date +%s.%N)
    if (cd "$world" && cargo test -p pgcram-engine --release >/dev/null 2>&1); then
        end_ts=$(date +%s.%N)
        elapsed=$(awk "BEGIN {printf \"%.2f\", $end_ts - $start_ts}")
        printf "%-28s | %-12s | %-18s | %-12s\n" "$world_name" "PASS" "PASS (I1-I7 OK)" "${elapsed}s"
    else
        printf "%-28s | %-12s | %-18s | %-12s\n" "$world_name" "PASS" "FAIL (Аномалия)" "-"
    fi
done

printf "\nАнализ завершён. Смержите в main только мир со статусом PASS.\n"
