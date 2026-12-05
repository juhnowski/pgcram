#!/usr/bin/env bash
# File: scripts/bench_pg_compression.sh
# Project: pgcram
# Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
# Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
# SPDX-License-Identifier: BUSL-1.1
#
# Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
# Non-production evaluation and benchmarking are permitted.
# Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE}")/.." && pwd)"
UBKL_BIN="$REPO_DIR/target/release/pgcram-ublk"
CLI_BIN="$REPO_DIR/target/release/pgcram-cli"
SIZE_MB="${SIZE_MB:-4096}"
PGBENCH_SCALE="${PGBENCH_SCALE:-50}"
PGBENCH_TIME="${PGBENCH_TIME:-30}"

MOUNT_POINT="/mnt/pgcram"
PGDATA="$MOUNT_POINT/pgdata"
PGSOCK="/tmp/pgcram_bench_sock"
PGLOG="/tmp/pgcram_bench_pg.log"
DRIVER_LOG="/tmp/pgcram_bench_driver.log"
UBLK_DEV=""
DRIVER_PID=""

cleanup() {
    if [[ -d "$PGDATA" ]]; then
        nix shell nixpkgs#postgresql -c pg_ctl -D "$PGDATA" -m immediate stop >/dev/null 2>&1 || true
    fi
    if mountpoint -q "$MOUNT_POINT" 2>/dev/null; then
        sudo umount "$MOUNT_POINT" 2>/dev/null || sudo umount -l "$MOUNT_POINT" 2>/dev/null || true
    fi
    if pgrep -x pgcram-ublk >/dev/null 2>&1; then
        sudo pkill -INT -x pgcram-ublk 2>/dev/null || true
        sleep 2
        sudo pkill -9 -x pgcram-ublk 2>/dev/null || true
    fi
    rm -rf "$PGSOCK"
}
trap cleanup EXIT INT TERM

run_profile() {
    local profile_name="$1"
    local backing_file="$2"
    local pg_extra_conf="$3"

    echo ""
    echo "=================================================================="
    echo "  ПРОГОН: $profile_name"
    echo "  Scale: $PGBENCH_SCALE | Время нагрузки: ${PGBENCH_TIME}s | Диск: ${SIZE_MB} MiB"
    echo "=================================================================="

    cleanup
    sudo modprobe -r ublk_drv 2>/dev/null || true
    sudo modprobe ublk_drv
    sudo mkdir -p "$(dirname "$backing_file")" "$MOUNT_POINT"
    sudo rm -f "$backing_file"
    mkdir -p "$PGSOCK"

    : > "$DRIVER_LOG"
    RUST_LOG=info sudo -E "$UBKL_BIN" --backing "$backing_file" --size-mb "$SIZE_MB" >"$DRIVER_LOG" 2>&1 &
    DRIVER_PID=$!

    for _ in $(seq 1 30); do
        if grep -q "UBLK device /dev/ublkb" "$DRIVER_LOG" 2>/dev/null; then
            UBLK_DEV=$(grep -o "/dev/ublkb[0-9]*" "$DRIVER_LOG" | tail -n 1)
            [[ -b "$UBLK_DEV" ]] && break
        fi
        sleep 0.5
    done

    sudo mkfs.ext4 -F "$UBLK_DEV" >/dev/null
    sudo mount "$UBLK_DEV" "$MOUNT_POINT"
    sudo chown -R "$USER" "$MOUNT_POINT"

    nix shell nixpkgs#postgresql -c bash -c "
        set -euo pipefail
        initdb -D '$PGDATA' >/dev/null
        cat <<CONF >> '$PGDATA/postgresql.conf'
shared_buffers = 512MB
max_wal_size = 2GB
checkpoint_timeout = 15min
$pg_extra_conf
CONF
        pg_ctl -D '$PGDATA' -o '-k $PGSOCK -h \"\"' -l '$PGLOG' start >/dev/null
        createdb -h '$PGSOCK' pgbench_db
        echo '>>> Инициализация данных pgbench (scale=$PGBENCH_SCALE)...'
        pgbench -h '$PGSOCK' -i -s '$PGBENCH_SCALE' pgbench_db >/dev/null 2>&1
        echo '>>> Нагрузочный тест pgbench (${PGBENCH_TIME}s, 8 потоков)...'
        pgbench -h '$PGSOCK' -c 8 -j 4 -T '$PGBENCH_TIME' pgbench_db | grep -E 'tps =|number of transactions'
        psql -h '$PGSOCK' -d pgbench_db -c \"CREATE INDEX idx_accounts_bid_dedup ON pgbench_accounts (bid) WITH (deduplicate_items = on);\" >/dev/null
        pg_ctl -D '$PGDATA' stop >/dev/null
    "

    LOGICAL_PGDATA=$(du -sh "$PGDATA" | awk '{print $1}')
    echo ">>> Логический размер PGDATA перед размонтированием: $LOGICAL_PGDATA"

    sudo umount "$MOUNT_POINT"
    sudo pkill -INT -x pgcram-ublk
    wait "$DRIVER_PID" 2>/dev/null || true
    DRIVER_PID=""

    echo ""
    sudo "$CLI_BIN" stats --backing "$backing_file"
}

# Убедимся, что оба бинарника собраны в release
if [[ ! -x "$UBKL_BIN" || ! -x "$CLI_BIN" ]]; then
    cd "$REPO_DIR"
    nix develop --command cargo build --release -p pgcram-ublk -p pgcram-cli
fi

# Профиль 1: Без сжатия внутри PostgreSQL (чистое сжатие на уровне pgcram)
run_profile \
    "1. PostgreSQL БЕЗ сжатия (wal_compression = off)" \
    "/var/lib/pgcram/bench_pg_uncompressed.img" \
    "wal_compression = off"

# Профиль 2: С включённым сжатием и дедупликацией внутри PostgreSQL
run_profile \
    "2. PostgreSQL СО сжатием и дедупликацией (wal_compression = zstd, toast = lz4, btree dedup = on)" \
    "/var/lib/pgcram/bench_pg_compressed.img" \
    "wal_compression = zstd
default_toast_compression = lz4"
