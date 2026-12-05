<!-- File: pgcram_state.tla -->
<!-- Project: pgcram -->
<!-- Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович) -->
<!-- Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved. -->
<!-- SPDX-License-Identifier: BUSL-1.1 -->
<!--  -->
<!-- Licensed under the Business Source License 1.1 (see LICENSE file in the root directory). -->
<!-- Non-production evaluation and benchmarking are permitted. -->
<!-- Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor. -->
# Сборка latex
```bash
pdflatex -interaction=nonstopmode INVARIANTS.tex && pdflatex -interaction=nonstopmode INVARIANTS.tex
pdflatex -interaction=nonstopmode MODEL_AND_CONTRACTS.tex && pdflatex -interaction=nonstopmode MODEL_AND_CONTRACTS.tex
pdflatex -interaction=nonstopmode DESIGN_AS_PROOF.tex && pdflatex -interaction=nonstopmode DESIGN_AS_PROOF.tex
```
# Запуск проверки
```bash
tlc -workers auto -config pgcram.cfg pgcram.tla
```
# Руководство по запуску тестовых прогонов и бенчмарков `pgcram`

Данное руководство описывает порядок сборки, запуска блочного устройства `pgcram-ublk`, проведения нагрузочного тестирования PostgreSQL (`pgbench`) и снятия метрик сжатия и дедупликации через `pgcram-cli`.

---

## 1. Предварительные требования

* **ОС и ядро:** Linux с поддержкой модулей `ublk_drv` и `io_uring` (рекомендуется ядро 6.1+).
* **Окружение:** Nix с поддержкой flakes (`nix develop` / `nix shell`) либо установленный тулчейн Rust (`cargo`) и утилиты PostgreSQL (`initdb`, `pg_ctl`, `pgbench`, `psql`).
* **Права доступа:** `sudo` для загрузки модуля ядра `ublk_drv`, создания файловой системы и монтирования блочного устройства `/dev/ublkbX`.

---

## 2. Сборка компонентов в режиме `release`

Перед первым запуском соберите драйвер блочного устройства (`pgcram-ublk`) и CLI-инспектор метаданных (`pgcram-cli`):

```bash
cd ~/pgcram
nix develop --command cargo build --release -p pgcram-ublk -p pgcram-cli
```

---

## 3. Автоматический сравнительный бенчмарк (PostgreSQL `pgbench`)

Скрипт `scripts/bench_pg_compression.sh` автоматически выполняет два последовательных прогона на образе диска размером **4096 MiB** с нагрузкой **`PGBENCH_SCALE=50`** (~1.5 ГБ данных):

1. **Прогон 1 (Без сжатия в СУБД):** `wal_compression = off` — всю дедупликацию и сжатие выполняет исключительно `pgcram`.
2. **Прогон 2 (Со сжатием и дедупликацией в PostgreSQL):** `wal_compression = zstd`, `default_toast_compression = lz4`, B-tree `deduplicate_items = on`.

### Запуск стандартного прогона

```bash
# Предварительно кэшируем права sudo
sudo -v

# Запускаем бенчмарк
~/pgcram/scripts/bench_pg_compression.sh
```
После того как в консоли появится надпись
```bash
>>> Логический размер PGDATA перед размонтированием: 1,5G
```
в другом терминале выполняем:
```bash
sudo pkill -9 -x pgcram-ublk
```
и так два раза

Результат работы:
```text
[ilya@nixos:~/pgcram]$ ~/pgcram/scripts/bench_pg_compression.sh

==================================================================
  ПРОГОН: 1. PostgreSQL БЕЗ сжатия (wal_compression = off)
  Scale: 50 | Время нагрузки: 30s | Диск: 4096 MiB
==================================================================
mke2fs 1.47.3 (8-Jul-2025)
initdb: warning: enabling "trust" authentication for local connections
initdb: hint: You can change this by editing pg_hba.conf or using the option -A, or --auth-local and --auth-host, the next time you run initdb.
>>> Инициализация данных pgbench (scale=50)...
>>> Нагрузочный тест pgbench (30s, 8 потоков)...
starting vacuum...end.
number of transactions actually processed: 42113
tps = 1389.893583 (without initial connection time)
>>> Логический размер PGDATA перед размонтированием: 1,5G

==================================================================
  СТАТИСТИКА ХРАНИЛИЩА PGCRAM: /var/lib/pgcram/bench_pg_uncompressed.img
==================================================================
Суперблок и геометрия:
  Поколение (Generation)      : 3
  LSN последнего чекпоинта    : 370437
  Текущий LSN ядра            : 460577
  Логическая ёмкость диска    : 4.00 GiB (4294967296 B) (1048576 блоков по 4 KiB)
  Сегменты данных             : 1024 сегментов (32768 секторов WAL)
  Размер файла образа (stat)  : 4.00 GiB (4294967296 B)

Дедупликация (BLAKE3):
  Активных логических блоков  : 384983
  Уникальных физических блоков: 379928
  Сэкономлено дубликатов      : 5055 блоков
  Коэффициент дедупликации    : 1.01x

Сжатие уникальных блоков (4 KiB):
  Zstd                        : 379298 блоков
  LZ4                         : 307 блоков
  Raw (несжимаемые)           : 323 блоков
  Уникальные данные ДО сжатия : 1.45 GiB (1556185088 B)
  Уникальные данные ПОСЛЕ     : 160.26 MiB (168042900 B)
  Чистый коэффициент сжатия   : 9.26x

Итоговая эффективность:
  Логический объём данных     : 1.47 GiB (1576890368 B)
  Выделено контейнеров на диске: 321.00 MiB (336588800 B) (82175 секторов 4 KiB)
  Data Reduction (по payload) : 9.38x (экономия 89.3%)
  Data Reduction (с учётом выравнивания контейнеров): 4.68x
==================================================================

==================================================================
  ПРОГОН: 2. PostgreSQL СО сжатием и дедупликацией (wal_compression = zstd, toast = lz4, btree dedup = on)
  Scale: 50 | Время нагрузки: 30s | Диск: 4096 MiB
==================================================================
mke2fs 1.47.3 (8-Jul-2025)
initdb: warning: enabling "trust" authentication for local connections
initdb: hint: You can change this by editing pg_hba.conf or using the option -A, or --auth-local and --auth-host, the next time you run initdb.
>>> Инициализация данных pgbench (scale=50)...
>>> Нагрузочный тест pgbench (30s, 8 потоков)...
starting vacuum...end.
number of transactions actually processed: 42534
tps = 1393.842267 (without initial connection time)
>>> Логический размер PGDATA перед размонтированием: 1,4G

==================================================================
  СТАТИСТИКА ХРАНИЛИЩА PGCRAM: /var/lib/pgcram/bench_pg_compressed.img
==================================================================
Суперблок и геометрия:
  Поколение (Generation)      : 3
  LSN последнего чекпоинта    : 366094
  Текущий LSN ядра            : 435811
  Логическая ёмкость диска    : 4.00 GiB (4294967296 B) (1048576 блоков по 4 KiB)
  Сегменты данных             : 1024 сегментов (32768 секторов WAL)
  Размер файла образа (stat)  : 4.00 GiB (4294967296 B)

Дедупликация (BLAKE3):
  Активных логических блоков  : 359756
  Уникальных физических блоков: 354723
  Сэкономлено дубликатов      : 5033 блоков
  Коэффициент дедупликации    : 1.01x

Сжатие уникальных блоков (4 KiB):
  Zstd                        : 345876 блоков
  LZ4                         : 262 блоков
  Raw (несжимаемые)           : 8585 блоков
  Уникальные данные ДО сжатия : 1.35 GiB (1452945408 B)
  Уникальные данные ПОСЛЕ     : 157.30 MiB (164942422 B)
  Чистый коэффициент сжатия   : 8.81x

Итоговая эффективность:
  Логический объём данных     : 1.37 GiB (1473560576 B)
  Выделено контейнеров на диске: 313.35 MiB (328568832 B) (80217 секторов 4 KiB)
  Data Reduction (по payload) : 8.93x (экономия 88.8%)
  Data Reduction (с учётом выравнивания контейнеров): 4.48x
==================================================================
```

### Настройка параметров объёма и длительности

Вы можете переопределить размер виртуального диска (`SIZE_MB`), масштаб базы (`PGBENCH_SCALE`) и длительность транзакционной нагрузки (`PGBENCH_TIME`) через переменные окружения:

```bash
SIZE_MB=6144 PGBENCH_SCALE=100 PGBENCH_TIME=60 ~/pgcram/scripts/bench_pg_compression.sh
```

---

## 4. Ручной пошаговый запуск тестового стенда

Если требуется протестировать произвольную нагрузку или нестандартную конфигурацию PostgreSQL, выполните следующие шаги.

### Шаг 1. Загрузка модуля ядра и запуск драйвера `pgcram-ublk`

```bash
sudo modprobe ublk_drv
sudo mkdir -p /var/lib/pgcram /mnt/pgcram
sudo rm -f /var/lib/pgcram/manual_test.img

RUST_LOG=info sudo -E ~/pgcram/target/release/pgcram-ublk \
  --backing /var/lib/pgcram/manual_test.img \
  --size-mb 4096 > /tmp/pgcram_driver.log 2>&1 &

# Проверка созданного блочного устройства (обычно /dev/ublkb0)
grep "UBLK device" /tmp/pgcram_driver.log
```

### Шаг 2. Форматирование и монтирование устройства

```bash
sudo mkfs.ext4 -F /dev/ublkb0
sudo mount /dev/ublkb0 /mnt/pgcram
sudo chown -R "\$USER" /mnt/pgcram
```

### Шаг 3. Инициализация PostgreSQL и запуск нагрузки

```bash
nix shell nixpkgs#postgresql -c bash -c '
  initdb -D /mnt/pgcram/pgdata
  pg_ctl -D /mnt/pgcram/pgdata -o "-k /tmp -h \"\"" -l /tmp/pg.log start
  createdb -h /tmp testdb

  # Генерация данных (scale=50 -> ~750 МБ - 1.5 ГБ)
  pgbench -h /tmp -i -s 50 testdb

  # Нагрузочный тест OLTP (30 секунд, 8 клиентов, 4 потока)
  pgbench -h /tmp -c 8 -j 4 -T 30 testdb

  # Корректная остановка СУБД со сбросом чекпоинта
  pg_ctl -D /mnt/pgcram/pgdata stop
'
```

### Шаг 4. Размонтирование и остановка драйвера

```bash
sudo umount /mnt/pgcram
sudo pkill -INT -x pgcram-ublk
```

*(Если процесс `pgcram-ublk` после записи строки `Received interrupt signal` в `/tmp/pgcram_driver.log` не завершился автоматически в течение 2 секунд, завершите его принудительно: `sudo pkill -9 -x pgcram-ublk` — все данные на этот момент уже сброшены при `umount`).*

---

## 5. Снятие статистики сжатия и дедупликации (`pgcram-cli`)

После размонтирования устройства проверьте внутренние метаданные образа, коэффициент дедупликации BLAKE3 и итоговый Data Reduction Ratio:

```bash
sudo ~/pgcram/target/release/pgcram-cli stats --backing /var/lib/pgcram/manual_test.img
```

Сравнить логический размер файла образа с реальным местом, занятым на диске хоста (с учётом разреженных областей `sparse file`), можно командой:

```bash
ls -lh /var/lib/pgcram/manual_test.img && du -sh /var/lib/pgcram/manual_test.img
```

---

## 6. Мониторинг состояния во время выполнения теста

Во время длительных прогонов во втором терминале можно отслеживать прогресс драйвера и сброс буферов ядра Linux:

```bash
# Логи драйвера ublk
tail -f /tmp/pgcram_driver.log

# Очередь грязных страниц ядра (Dirty / Writeback) при размонтировании
watch -n 1 'grep -E "Dirty|Writeback" /proc/meminfo'
```
