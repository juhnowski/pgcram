#!/usr/bin/env bash
# File: scripts/test_postgres.sh
# Project: pgcram
# Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
# Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
# SPDX-License-Identifier: BUSL-1.1
#
# Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
# Non-production evaluation and benchmarking are permitted.
# Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE}")/.." && pwd)"
BACKING_FILE="${1:-/var/lib/pgcram/pgcram_e2e_test.img}"
SIZE_MB="${2:-2048}"
PGBENCH_SCALE="${PGBENCH_SCALE:-10}"
PGBENCH_TIME="${PGBENCH_TIME:-15}"

BIN_PATH="$REPO_DIR/target/release/pgcram-ublk"
MOUNT_POINT="/mnt/pgcram"
PGDATA="$MOUNT_POINT/pgdata"
PGSOCK="/tmp/pgcram_pgsock"
PGLOG="/tmp/pgcram_pg.log"
DRIVER_LOG="/tmp/pgcram_driver.log"
UBLK_DEV=""
DRIVER_PID=""

cleanup() {
    echo ""
    echo "[Очистка] Останавливаю PostgreSQL и драйвер..."
    if [[ -d "$PGDATA" ]]; then
        nix shell nixpkgs#postgresql -c pg_ctl -D "$PGDATA" -m immediate stop >/dev/null 2>&1 || true
    fi
    if mountpoint -q "$MOUNT_POINT" 2>/dev/null; then
        sudo umount "$MOUNT_POINT" 2>/dev/null || sudo umount -l "$MOUNT_POINT" 2>/dev/null || true
    fi
    if pgrep -x pgcram-ublk >/dev/null 2>&1; then
        sudo pkill -9 -x pgcram-ublk 2>/dev/null || true
    fi
    if [[ -n "$DRIVER_PID" ]]; then
        wait "$DRIVER_PID" 2>/dev/null || true
    fi
    rm -rf "$PGSOCK"
}
trap cleanup EXIT INT TERM

start_driver() {
    local mode="$1"
    echo ">>> Запускаю pgcram-ublk ($mode)..."
    : > "$DRIVER_LOG"
    RUST_LOG="${RUST_LOG:-info}" sudo -E "$BIN_PATH" \
        --backing "$BACKING_FILE" \
        --size-mb "$SIZE_MB" >"$DRIVER_LOG" 2>&1 &
    DRIVER_PID=$!

    for _ in $(seq 1 30); do
        if grep -q "UBLK device /dev/ublkb" "$DRIVER_LOG" 2>/dev/null; then
            UBLK_DEV=$(grep -o "/dev/ublkb[0-9]*" "$DRIVER_LOG" | tail -n 1)
            if [[ -b "$UBLK_DEV" ]]; then
                echo ">>> Устройство $UBLK_DEV готово."
                return 0
            fi
        fi
        sleep 0.5
    done

    echo "ОШИБКА: Устройство /dev/ublkbX не появилось за 15 секунд. Лог драйвера:"
    cat "$DRIVER_LOG"
    exit 1
}

stop_driver() {
    echo ">>> Корректно останавливаю pgcram-ublk (SIGINT)..."
    sudo pkill -INT -x pgcram-ublk 2>/dev/null || true
    for _ in $(seq 1 20); do
        if ! pgrep -x pgcram-ublk >/dev/null 2>&1; then
            break
        fi
        sleep 0.5
    done
    if pgrep -x pgcram-ublk >/dev/null 2>&1; then
        echo ">>> Принудительно завершаю зависший pgcram-ublk (SIGKILL)..."
        sudo pkill -9 -x pgcram-ublk 2>/dev/null || true
    fi
    wait "$DRIVER_PID" 2>/dev/null || true
    DRIVER_PID=""
    sleep 1
}

echo "========================================================"
echo "  СКВОЗНОЙ E2E-ТЕСТ PGCRAM + POSTGRESQL (PGBENCH)"
echo "========================================================"

# 1. Сборка релизного бинарника при необходимости
if [[ ! -x "$BIN_PATH" ]]; then
    echo "[1/7] Собираю release-версию pgcram-ublk..."
    cd "$REPO_DIR"
    nix develop --command cargo build --release -p pgcram-ublk
else
    echo "[1/7] Использую собранный бинарник: $BIN_PATH"
fi

# 2. Сброс зависших ublk-устройств и чистая подготовка
sudo pkill -9 pgcram-ublk 2>/dev/null || true
sudo umount -l "$MOUNT_POINT" 2>/dev/null || true
sudo modprobe -r ublk_drv 2>/dev/null || true
sudo modprobe ublk_drv

sudo mkdir -p "$(dirname "$BACKING_FILE")" "$MOUNT_POINT"
sudo rm -f "$BACKING_FILE"
rm -rf "$PGSOCK" && mkdir -p "$PGSOCK"

# 3. Первый старт драйвера и создание ФС ext4
echo "[2/7] Первый запуск драйвера и форматирование в ext4..."
start_driver "чистый диск"
sudo mkfs.ext4 -F "$UBLK_DEV"
sudo mount "$UBLK_DEV" "$MOUNT_POINT"
sudo chown -R "$USER" "$MOUNT_POINT"

# 4. Инициализация БД и нагрузочный тест pgbench
echo "[3/7] Инициализация PostgreSQL и прогон pgbench (scale=$PGBENCH_SCALE, time=${PGBENCH_TIME}s)..."
RESULT_BEFORE=$(nix shell nixpkgs#postgresql -c bash -c "
    set -euo pipefail
    initdb -D '$PGDATA' >/dev/null
    pg_ctl -D '$PGDATA' -o '-k $PGSOCK -h \"\"' -l '$PGLOG' start >/dev/null
    createdb -h '$PGSOCK' pgbench_db
    pgbench -h '$PGSOCK' -i -s '$PGBENCH_SCALE' pgbench_db >/dev/null 2>&1
    pgbench -h '$PGSOCK' -c 8 -j 4 -T '$PGBENCH_TIME' pgbench_db >/dev/null 2>&1
    psql -h '$PGSOCK' -d pgbench_db -t -A -c 'SELECT count(*), coalesce(sum(abalance), 0) FROM pgbench_accounts;'
    pg_ctl -D '$PGDATA' stop >/dev/null
")
echo "Контрольная сумма ДО перезапуска (rows|balance): $RESULT_BEFORE"

# 5. Размонтирование и остановка драйвера
echo "[4/7] Размонтирую ФС и останавливаю драйвер..."
sudo umount "$MOUNT_POINT"
stop_driver

# 6. Повторный запуск драйвера на том же образе диска (тест Recovery)
echo "[5/7] Повторный запуск драйвера на существующем образе (проверка восстановления)..."
start_driver "восстановление после перезапуска"
if ! sudo mount "$UBLK_DEV" "$MOUNT_POINT"; then
    echo "=== ЛОГ ДРАЙВЕРА ПРИ ОШИБКЕ MOUNT ==="
    cat "$DRIVER_LOG"
    exit 1
fi

# 7. Проверка данных в восстановленном PostgreSQL и замер сжатия
echo "[6/7] Запускаю PostgreSQL после восстановления и сверяю данные..."
RESULT_AFTER=$(nix shell nixpkgs#postgresql -c bash -c "
    set -euo pipefail
    pg_ctl -D '$PGDATA' -o '-k $PGSOCK -h \"\"' -l '$PGLOG' start >/dev/null
    psql -h '$PGSOCK' -d pgbench_db -t -A -c 'SELECT count(*), coalesce(sum(abalance), 0) FROM pgbench_accounts;'
    pg_ctl -D '$PGDATA' stop >/dev/null
")
echo "Контрольная сумма ПОСЛЕ перезапуска (rows|balance): $RESULT_AFTER"

echo "[7/7] Замеряю логический размер БД против физического размера на диске..."
LOGICAL_SIZE=$(du -sh "$PGDATA" | awk '{print $1}')
PHYSICAL_SIZE=$(sudo du -sh "$BACKING_FILE" | awk '{print $1}')

sudo umount "$MOUNT_POINT"
stop_driver

echo ""
echo "========================================================"
echo "  ИТОГИ ТЕСТА:"
echo "  Контрольная сумма ДО   : $RESULT_BEFORE"
echo "  Контрольная сумма ПОСЛЕ: $RESULT_AFTER"
echo "  Логический размер PGDATA: $LOGICAL_SIZE"
echo "  Физический файл образа  : $PHYSICAL_SIZE"
echo "========================================================"

if [[ "$RESULT_BEFORE" == "$RESULT_AFTER" && -n "$RESULT_BEFORE" ]]; then
    echo "УСПЕХ: Все данные PostgreSQL полностью сохранены и восстановлены без потерь!"
    exit 0
else
    echo "ОШИБКА: Контрольные суммы до и после перезапуска не совпали!"
    exit 1
fi
