// File: crates/pgcram-ublk/src/main.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
mod ublk_device;
mod io_uring_runner;

use std::os::fd::{AsRawFd, IntoRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clap::Parser;
use log::{error, info, warn};
use ublk_device::UblkDevice;

#[derive(Parser, Debug)]
#[command(name = "pgcram-ublk")]
#[command(about = "BLK device driver for pgcram")]
struct Args {
    /// Путь к файлу-образу или сырому разделу NVMe
    #[arg(long)]
    backing: PathBuf,

    /// Логический размер диска в MiB
    #[arg(long, default_value = "1024")]
    size_mb: u64,

    /// ID устройства (для автовыбора установи -1)
    #[arg(long, default_value = "-1")]
    dev_id: i32,

    /// Глубина очереди
    #[arg(long, default_value = "64")]
    queue_depth: u16,
}

fn main() {
    env_logger::init();

    let args = Args::parse();

    if let Err(e) = run(args) {
        error!("Fatal error: {e}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    // Попытка mlockall для O_DIRECT буферов
    unsafe {
        match libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) {
            0 => info!("mlockall succeeded"),
            ret => {
                warn!("mlockall failed with code {ret}, buffer pages may be paged out");
            }
        }
    }

    let total_lbas = args.size_mb * 1024 * 1024 / 4096;
    info!("Starting pgcram-ublk: backing={:?} size_mb={} total_lbas={}",
          args.backing, args.size_mb, total_lbas);

    // Открываем/создаем бэкенд с O_DIRECT
    let backing_fd = open_backing_file(&args.backing, args.size_mb)?;

    // Инициализация или восстановление EngineCore
    let mut core = io_uring_runner::init_or_recovery(backing_fd, total_lbas, args.queue_depth)?;

    // Создаем UBLK устройство
    let dev_id = if args.dev_id < 0 { -1 } else { args.dev_id };
    const UBLKSRV_MAX_IO_BUF_BYTES: u32 = 512 * 1024; // 512KB
    let mut ublk = UblkDevice::new(dev_id, args.queue_depth, UBLKSRV_MAX_IO_BUF_BYTES)?;
    ublk.set_params(total_lbas)?;

    // Устанавливаем обработчики сигналов
    let running = Arc::new(AtomicBool::new(true));
    {
        let running = running.clone();
        ctrlc::set_handler(move || {
            info!("Received interrupt signal");
            running.store(false, Ordering::SeqCst);
        })?;
    }

    // Основной цикл обработки
    let run_result =
        io_uring_runner::run_event_loop(&mut ublk, &mut core, backing_fd, running, args.queue_depth);

    info!("Shutting down...");
    let stop_result = ublk.stop_device();
    let delete_result = ublk.delete_device();
    run_result?;
    stop_result?;
    delete_result?;

    // Финальный flush
    unsafe {
        libc::fsync(backing_fd);
    }

    info!("pgcram-ublk exited cleanly");
    Ok(())
}

fn open_backing_file(path: &PathBuf, size_mb: u64) -> Result<std::ffi::c_int, Box<dyn std::error::Error>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::fs::OpenOptions;

    let path_str = path.to_string_lossy();
    let is_device = path_str.starts_with("/dev/");

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(!is_device);

    if is_device {
        // Для сырых устройств используем O_DIRECT если поддерживается
        options.custom_flags(libc::O_DIRECT);
    } else {
        // Для обычных файлов: O_DIRECT + ftruncate если нужно
        options.custom_flags(libc::O_DIRECT);
    }

    let fd = options.open(path)?;

    // Если это обычный файл, проверяем/устанавливаем размер
    if !is_device {
        use std::os::unix::fs::MetadataExt;
        let metadata = fd.metadata()?;
        let current_size = metadata.size();
        let required_size = size_mb * 1024 * 1024;

        if current_size < required_size {
            unsafe {
                let ret = libc::ftruncate(fd.as_raw_fd(), required_size as i64);
                if ret != 0 {
                    return Err(format!("ftruncate failed: {}", std::io::Error::last_os_error()).into());
                }
            }
        }
    }

    Ok(fd.into_raw_fd())
}
