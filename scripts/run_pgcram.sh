#!/usr/bin/env bash
# File: scripts/run_pgcram.sh
# Project: pgcram
# Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
# Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
# SPDX-License-Identifier: BUSL-1.1
#
# Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
# Non-production evaluation and benchmarking are permitted.
# Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
set -euo pipefail

# Настройки по умолчанию (можно переопределить через переменные окружения или аргументы)
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BACKING_FILE="${1:-/var/lib/pgcram/pgcram_disk.img}"
SIZE_MB="${2:-2048}"
CLEAN_START="${CLEAN_START:-0}"
BIN_PATH="$REPO_DIR/target/release/pgcram-ublk"
MOUNT_POINT="/mnt/pgcram"
UBLK_DEV="/dev/ublkb0"

echo "=== Запуск pgcram-ublk ==="
echo "Образ диска : $BACKING_FILE"
echo "Размер (МБ) : $SIZE_MB"
echo "Чистый старт: $CLEAN_START (установите CLEAN_START=1 для пересоздания диска)"

# 1. Проверяем/собираем release-бинарник
if [[ ! -x "$BIN_PATH" ]]; then
    echo "[1/4] Бинарник не найден, запускаю сборку через nix develop..."
    cd "$REPO_DIR"
    nix develop --command cargo build --release -p pgcram-ublk
else
    echo "[1/4] Использую собранный бинарник: $BIN_PATH"
fi

# 2. Загружаем модуль ядра ublk_drv, если он ещё не загружен
if ! lsmod | grep -q "^ublk_drv"; then
    echo "[2/4] Загружаю модуль ядра ublk_drv..."
    sudo modprobe ublk_drv
else
    echo "[2/4] Модуль ublk_drv уже загружен."
fi

# 3. Очистка предыдущих зависших монтирований и процессов
echo "[3/4] Проверяю предыдущие сессии..."
if mountpoint -q "$MOUNT_POINT" 2>/dev/null; then
    echo "Размонтирую $MOUNT_POINT..."
    sudo umount -l "$MOUNT_POINT" || true
fi
sudo pkill -9 pgcram-ublk 2>/dev/null || true

# Подготовка директории для файла-образа
sudo mkdir -p "$(dirname "$BACKING_FILE")"
if [[ "$CLEAN_START" == "1" ]]; then
    echo "Удаляю старый образ диска ($BACKING_FILE)..."
    sudo rm -f "$BACKING_FILE"
fi

# 4. Запуск драйвера
echo "[4/4] Запускаю pgcram-ublk (нажмите Ctrl+C для корректной остановки)..."
RUST_LOG="${RUST_LOG:-info}" sudo -E "$BIN_PATH" \
    --backing "$BACKING_FILE" \
    --size-mb "$SIZE_MB" &
DRIVER_PID=$!

# Перехват Ctrl+C и SIGTERM для корректного завершения драйвера
cleanup() {
    echo ""
    echo "Получен сигнал остановки. Корректно завершаю pgcram-ublk..."
    if mountpoint -q "$MOUNT_POINT" 2>/dev/null; then
        sudo umount "$MOUNT_POINT" || sudo umount -l "$MOUNT_POINT" || true
    fi
    sudo kill -INT "$DRIVER_PID" 2>/dev/null || true
    wait "$DRIVER_PID" 2>/dev/null || true
    echo "Драйвер остановлен."
}
trap cleanup INT TERM

# Ждём появления блочного устройства /dev/ublkb0 (до 10 секунд)
for i in $(seq 1 20); do
    if [[ -b "$UBLK_DEV" ]]; then
        echo ""
        echo "ГОТОВО! Блочное устройство доступно: $UBLK_DEV"
        echo "Для форматирования и монтирования выполните в другом терминале:"
        echo "  sudo mkfs.ext4 -F $UBLK_DEV && sudo mkdir -p $MOUNT_POINT && sudo mount $UBLK_DEV $MOUNT_POINT"
        break
    fi
    sleep 0.5
done

# Ожидаем завершения процесса драйвера
wait "$DRIVER_PID"
