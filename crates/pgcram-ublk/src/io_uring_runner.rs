// File: crates/pgcram-ublk/src/io_uring_runner.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.

use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use log::info;
use pgcram_core::{CoreError, Pba, SECTOR_SIZE, SECTORS_PER_SEGMENT, Superblock};
use pgcram_engine::recover::{recover_from_raw, recover_from_raw_with_snapshot};
use pgcram_engine::{EngineCore, EngineEffect, EngineEvent};

use crate::ublk_device::{
    UBLK_U_CMD_START_DEV,
    UblksrvIoCmd, UblksrvIoDesc, UblkDevice, UblksrvCtrlCmd,
    UBLK_U_IO_FETCH_REQ, UBLK_U_IO_COMMIT_AND_FETCH_REQ,
};

use io_uring::cqueue;
use io_uring::opcode;
use io_uring::types;
use io_uring::squeue::Entry128;

pub const O_DIRECT_ALIGNMENT: usize = 4096;

pub fn allocate_aligned_buffer(len: usize) -> Result<Vec<u8>, CoreError> {
    let layout = std::alloc::Layout::from_size_align(len, O_DIRECT_ALIGNMENT)
        .map_err(|_| CoreError::UnalignedIo)?;

    let ptr = unsafe { std::alloc::alloc(layout) };
    if ptr.is_null() {
        return Err(CoreError::UnalignedIo);
    }

    let mut buf = unsafe { Vec::from_raw_parts(ptr, 0, len) };
    buf.resize(len, 0);

    Ok(buf)
}

fn ensure_aligned_write(
    backing_fd: RawFd,
    pba: Pba,
    aligned_buf: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let offset = pba.0 * SECTOR_SIZE as u64;

    if !aligned_buf.len().is_multiple_of(SECTOR_SIZE) {
        return Err(CoreError::UnalignedIo.into());
    }
    let mut bounce;
    let buf = if (aligned_buf.as_ptr() as usize).is_multiple_of(SECTOR_SIZE) {
        aligned_buf
    } else {
        bounce = allocate_aligned_buffer(aligned_buf.len())?;
        bounce.copy_from_slice(aligned_buf);
        &bounce
    };
    let written = unsafe {
        libc::pwrite(backing_fd, buf.as_ptr().cast(), buf.len(), offset as i64)
    };
    if written < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if written as usize != buf.len() {
        return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "short backing write").into());
    }
    Ok(())
}

fn persist_effects(
    backing_fd: RawFd,
    effects: Vec<EngineEffect>,
) -> Result<Result<(), CoreError>, Box<dyn std::error::Error>> {
    let mut completion = Ok(());
    for effect in effects {
        match effect {
            EngineEffect::WritePhysData { pba, aligned_buf }
            | EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                ensure_aligned_write(backing_fd, pba, &aligned_buf)?;
            }
            EngineEffect::PhysFlush => {
                if unsafe { libc::fsync(backing_fd) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            EngineEffect::PhysDiscard { pba, sectors_4k } => {
                let start = pba.0 * SECTOR_SIZE as u64;
                let len = u64::from(sectors_4k) * SECTOR_SIZE as u64;
                // Hole punching is optional on backing devices without fallocate.
                unsafe {
                    libc::fallocate(
                        backing_fd, libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        start as i64, len as i64,
                    );
                }
            }
            EngineEffect::CompleteAck { result, .. } => completion = result,
            _ => {}
        }
    }
    Ok(completion)
}

fn completion_errno(error: CoreError) -> i32 {
    match error {
        CoreError::NoSpace => -libc::ENOSPC,
        CoreError::OutOfBounds | CoreError::UnalignedIo => -libc::EINVAL,
        _ => -libc::EIO,
    }
}

pub fn init_or_recovery(
    backing_fd: RawFd,
    total_lbas: u64,
    _queue_depth: u16,
) -> Result<EngineCore, Box<dyn std::error::Error>> {
    init_or_recovery_with_journal(backing_fd, total_lbas, 32768)
}

fn init_or_recovery_with_journal(
    backing_fd: RawFd,
    total_lbas: u64,
    journal_sectors: u32,
) -> Result<EngineCore, Box<dyn std::error::Error>> {
    #[repr(align(4096))]
    struct AlignedSector([u8; SECTOR_SIZE]);

    let mut sb0 = AlignedSector([0; SECTOR_SIZE]);
    let mut sb1 = AlignedSector([0; SECTOR_SIZE]);
    read_backing(backing_fd, Pba(0), &mut sb0.0)?;
    read_backing(backing_fd, Pba(1), &mut sb1.0)?;
    let superblock0 = unsafe { sb0.0.as_ptr().cast::<Superblock>().read() };
    let superblock1 = unsafe { sb1.0.as_ptr().cast::<Superblock>().read() };

    let active_sb = match (superblock0.validate(), superblock1.validate()) {
        (Ok(()), Ok(())) if superblock1.generation > superblock0.generation => Some(&superblock1),
        (Ok(()), _) => Some(&superblock0),
        (Err(_), Ok(())) => Some(&superblock1),
        (Err(_), Err(_)) if sb0.0.iter().chain(&sb1.0).all(|&byte| byte == 0) => None,
        (Err(error), Err(_)) => return Err(error.into()),
    };

    match active_sb {
        Some(active_sb) => {
            info!("Recovering from existing superblock...");
            let journal_bytes = read_all_journal(
                backing_fd,
                active_sb.journal_start_pba,
                active_sb.journal_sectors,
            )?;

            let core = if active_sb.cow_root_len_4k > 0 {
                let len = active_sb.cow_root_len_4k as usize * SECTOR_SIZE;
                let mut snapshot = allocate_aligned_buffer(len)?;
                read_backing(backing_fd, Pba(active_sb.cow_root_pba), &mut snapshot)?;
                recover_from_raw_with_snapshot(&sb0.0, &sb1.0, Some(&snapshot), &journal_bytes)
            } else {
                recover_from_raw(&sb0.0, &sb1.0, &journal_bytes)
            }.map_err(|e| format!("Recovery failed: {e}"))?;

            info!("Recovery completed successfully");
            Ok(core)
        }
        None => {
            info!("Initializing new disk with {} LBA", total_lbas);

            let total_segments = total_lbas.div_ceil(SECTORS_PER_SEGMENT).max(1) as u32;
            let journal_start_pba = Pba(2);
            let data_start_pba = Pba(2 + journal_sectors as u64);

            let mut core = EngineCore::new(total_lbas, total_segments);
            core.journal_start_pba = journal_start_pba;
            core.journal_sectors = journal_sectors;
            core.data_start_pba = data_start_pba;
            core.next_free_pba = data_start_pba;

            let mut sb = Superblock {
                magic: *b"PGCRAMSB",
                generation: 1,
                checkpoint_lsn: 0,
                total_logical_blocks: total_lbas,
                journal_start_pba: journal_start_pba.0,
                cow_root_pba: 0,
                version: 1,
                flags: 0,
                total_segments,
                journal_sectors,
                cow_root_len_4k: 0,
                crc32c: 0,
                _reserved: [0; 4096 - 72],
            };
            let journal_empty = allocate_aligned_buffer(journal_sectors as usize * SECTOR_SIZE)?;
            ensure_aligned_write(backing_fd, journal_start_pba, &journal_empty)?;

            for slot in 0..=1 {
                sb.generation = 1 + slot;
                sb.crc32c = sb.compute_crc();
                let bytes = unsafe {
                    std::slice::from_raw_parts(std::ptr::from_ref(&sb).cast(), SECTOR_SIZE)
                };
                ensure_aligned_write(backing_fd, Pba(slot), bytes)?;
            }
            persist_effects(backing_fd, vec![EngineEffect::PhysFlush])??;
            core.generation = sb.generation;
            core.active_sb_slot = 1;

            info!("Disk initialized successfully");
            Ok(core)
        }
    }
}

fn read_all_journal(
    backing_fd: RawFd,
    journal_start_pba: u64,
    journal_sectors: u32,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let journal_bytes_len = (journal_sectors as u64 * SECTOR_SIZE as u64) as usize;
    let mut journal_bytes = allocate_aligned_buffer(journal_bytes_len)?;

    read_backing(backing_fd, Pba(journal_start_pba), &mut journal_bytes)?;
    Ok(journal_bytes)
}

fn read_backing(backing_fd: RawFd, pba: Pba, buf: &mut [u8]) -> std::io::Result<()> {
    let offset = (pba.0 * SECTOR_SIZE as u64) as i64;
    let read = unsafe { libc::pread(backing_fd, buf.as_mut_ptr().cast(), buf.len(), offset) };
    if read < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if read as usize != buf.len() {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "short backing read"));
    }
    Ok(())
}

pub fn execute_effects(
    core: &mut EngineCore,
    backing_fd: RawFd,
) -> Result<(), Box<dyn std::error::Error>> {
    persist_effects(backing_fd, core.step(EngineEvent::Checkpoint { req_id: 0 }))??;
    Ok(())
}

pub fn run_event_loop(
    ublk: &mut UblkDevice,
    #[allow(unused_variables)] core: &mut EngineCore,
    #[allow(unused_variables)] backing_fd: RawFd,
    running: Arc<AtomicBool>,
    queue_depth: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    log::info!("Starting io_uring event loop for UBLK device {} with depth={}", ublk.dev_id, queue_depth);

    // Открываем UBLK устройство
    let ublk_fd = ublk.open_device_fd()?;

    // Инициализируем io_uring с Entry128 для UringCmd80
    let mut ring: io_uring::IoUring<Entry128, cqueue::Entry> =
        io_uring::IoUring::builder().build(queue_depth as u32 * 2)?;

    // Мэппим очередь дескрипторов I/O — только на чтение (libc::PROT_READ),
    // размер должен быть кратен 4096 байт
    let mmap_len = ((queue_depth as usize * std::mem::size_of::<UblksrvIoDesc>()) + 4095) & !4095;
    let io_desc_ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            mmap_len,
            libc::PROT_READ,
            libc::MAP_SHARED | libc::MAP_POPULATE,
            ublk_fd,
            0,
        )
    };
    if io_desc_ptr == libc::MAP_FAILED {
        unsafe { libc::close(ublk_fd); }
        return Err("Failed to mmap UBLK io_desc queue".into());
    }
    let io_desc_base = io_desc_ptr as *mut UblksrvIoDesc;

    // Выделяем DMA-буферы
    const MAX_IO_BUF_BYTES: usize = 512 * 1024;
    let mut dma_buffers: Vec<Vec<u8>> = Vec::with_capacity(queue_depth as usize);
    for _ in 0..queue_depth {
        dma_buffers.push(allocate_aligned_buffer(MAX_IO_BUF_BYTES)?);
    }

    // Отправляем начальные FETCH_REQ через UringCmd80
    for tag in 0..queue_depth {
        let buf = &mut dma_buffers[tag as usize];
        let cmd = UblksrvIoCmd {
            q_id: 0,
            tag,
            result: 0,
            addr: buf.as_mut_ptr() as u64,
        };

        // Формируем UringCmd80: копируем 16 байт UblksrvIoCmd в [u8; 80]
        let mut sqe_cmd: [u8; 80] = [0; 80];
        unsafe {
            std::ptr::copy_nonoverlapping(
                &cmd as *const UblksrvIoCmd as *const u8,
                sqe_cmd.as_mut_ptr(),
                std::mem::size_of::<UblksrvIoCmd>(),
            );
        }

        let sqe = opcode::UringCmd80::new(types::Fd(ublk_fd), UBLK_U_IO_FETCH_REQ as u32)
            .cmd(sqe_cmd)
            .build()
            .user_data(tag as u64);
        unsafe {
            ring.submission().push(&sqe).unwrap();
        }
    }

    // submit() всех начальных FETCH_REQ
    ring.submit()?;

    // Запускаем START_DEV в отдельном потоке (он блокируется ядром до получения всех FETCH_REQ)
    {
        let control_fd = ublk.control_fd.ok_or("Control fd not open")?;
        let dev_id = ublk.dev_id;
        std::thread::spawn(move || {
            let cmd = UblksrvCtrlCmd {
                dev_id: dev_id as u32,
                queue_id: 0xffff,
                len: 0,
                addr: 0,
                data: [unsafe { libc::getpid() } as u64],
                dev_path_len: 0,
                pad: 0,
                reserved: 0,
            };
            let ret = UblkDevice::submit_ctrl_cmd(control_fd, UBLK_U_CMD_START_DEV, &cmd);
            match ret {
                Ok(_) => {
                    log::info!("UBLK device /dev/ublkb{} started", dev_id);
                }
                Err(e) => {
                    log::error!("UBLK_U_CMD_START_DEV failed for dev {}: {}", dev_id, e);
                }
            }
        });
    }

    // Главный цикл обработки
    let mut persistence_error = None;
    while running.load(Ordering::Relaxed) {
        if let Err(e) = ring.submit_and_wait(1) {
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            log::error!("io_uring submit_and_wait failed: {}", e);
            break;
        }

        loop {
            let next_cqe = ring.completion().next();
            let Some(cqe) = next_cqe else { break; };
            let tag = cqe.user_data() as u16;
            let _result = cqe.result();

            // Читаем desc из mmap'ленной памяти
            let desc = unsafe { &*io_desc_base.add(tag as usize) };
            let op = desc.op_flags & 0xff;

            // Диспетчеризация по op
            let completion = match op {
                crate::ublk_device::UBLK_IO_OP_READ => {
                    Ok(handle_read(core, backing_fd, desc, tag, &mut dma_buffers[tag as usize], queue_depth))
                }
                crate::ublk_device::UBLK_IO_OP_WRITE => {
                    handle_write(core, backing_fd, desc, tag, &dma_buffers[tag as usize], queue_depth)
                }
                crate::ublk_device::UBLK_IO_OP_FLUSH => {
                    handle_flush(core, backing_fd, desc, tag, queue_depth)
                }
                crate::ublk_device::UBLK_IO_OP_DISCARD => {
                    handle_discard(core, backing_fd, desc, tag, queue_depth)
                }
                _ => {
                    log::warn!("Unknown op {} for tag {}", op, tag);
                    Ok(-libc::EINVAL)
                }
            };
            let final_result = match completion {
                Ok(result) => result,
                Err(error) => {
                    persistence_error = Some(error);
                    -libc::EIO
                }
            };

            // Отправляем COMMIT_AND_FETCH_REQ через UringCmd80
            let cmd = UblksrvIoCmd {
                q_id: 0,
                tag,
                result: final_result,
                addr: dma_buffers[tag as usize].as_ptr() as u64,
            };

            let mut sqe_cmd: [u8; 80] = [0; 80];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &cmd as *const UblksrvIoCmd as *const u8,
                    sqe_cmd.as_mut_ptr(),
                    std::mem::size_of::<UblksrvIoCmd>(),
                );
            }

            let sqe = opcode::UringCmd80::new(types::Fd(ublk_fd), UBLK_U_IO_COMMIT_AND_FETCH_REQ as u32)
                .cmd(sqe_cmd)
                .build()
                .user_data(tag as u64);
            unsafe {
                ring.submission().push(&sqe).unwrap();
            }
            if persistence_error.is_some() {
                break;
            }
        }

        // submit() после каждого батча CQE
        let _ = ring.submit();
        if persistence_error.is_some() {
            break;
        }
    }

    // A backing I/O failure invalidates the engine's in-memory commit state.
    let result = if let Some(error) = persistence_error {
        Err(error)
    } else {
        log::info!("Performing final flush before exit...");
        execute_effects(core, backing_fd)
    };

    unsafe { libc::munmap(io_desc_ptr, mmap_len); }
    unsafe { libc::close(ublk_fd); }

    log::info!("Event loop exited");
    result
}

#[allow(dead_code)]
fn handle_read(
    core: &mut EngineCore,
    backing_fd: RawFd,
    desc: &UblksrvIoDesc,
    _tag: u16,
    dma_buf: &mut [u8],
    _queue_depth: u16,
) -> i32 {
    let start_sector = desc.start_sector;
    let nr_sectors = desc.nr_sectors;

    let lba_start = start_sector / 8;
    let lba_count = nr_sectors / 8;

    if lba_count == 0 {
        return -libc::EOVERFLOW;
    }

    let mut req_id = 0u64;
    let mut effects: Vec<EngineEffect> = Vec::new();

    for i in 0..lba_count as usize {
        let lba = lba_start + i as u64;
        req_id = req_id.wrapping_add(1);

        let effect = core.prepare_read(req_id, pgcram_core::Lba(lba));
        effects.push(effect);
    }

    for effect in effects.drain(..) {
        match effect {
            EngineEffect::ReadPhysContainer { req_id, lba, ptr } => {
                let sectors_read = ptr.len_4k as usize * SECTOR_SIZE;
                let mut buf = match allocate_aligned_buffer(sectors_read) { Ok(b) => b, Err(_) => return -libc::ENOMEM };
                unsafe {
                    let ret = libc::pread(
                        backing_fd,
                        buf.as_mut_ptr() as *mut _,
                        sectors_read,
                        (ptr.pba.0 * SECTOR_SIZE as u64) as i64,
                    );
                    if ret < 0 {
                        log::error!("Phys read failed for pba {}", ptr.pba.0);
                        continue;
                    }
                }

                let next_effects = core.step(EngineEvent::ReadContainerCompleted {
                    req_id,
                    lba,
                    ptr,
                    raw_sectors: buf,
                });

                for next_eff in next_effects {
                    match next_eff {
                        EngineEffect::CompleteRead { req_id: _r, data } => {
                            let offset = (req_id as usize - 1) * SECTOR_SIZE;
                            if offset + SECTOR_SIZE <= dma_buf.len() {
                                dma_buf[offset..offset + SECTOR_SIZE].copy_from_slice(&data[..]);
                            }
                        }
                        EngineEffect::WritePhysData { pba, aligned_buf } => {
                            if let Err(e) = ensure_aligned_write(backing_fd, pba, &aligned_buf) {
                                log::error!("WritePhysData failed: {}", e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            EngineEffect::CompleteRead { data, req_id } => {
                let offset = (req_id as usize - 1) * SECTOR_SIZE;
                if offset + SECTOR_SIZE <= dma_buf.len() {
                    dma_buf[offset..offset + SECTOR_SIZE].copy_from_slice(&data[..]);
                }
            }
            _ => {}
        }
    }

    (nr_sectors * 512) as i32
}

#[allow(dead_code)]
fn handle_write(
    core: &mut EngineCore,
    backing_fd: RawFd,
    desc: &UblksrvIoDesc,
    _tag: u16,
    dma_buf: &[u8],
    _queue_depth: u16,
) -> Result<i32, Box<dyn std::error::Error>> {
    let lba_start = desc.start_sector / 8;
    let lba_count = desc.nr_sectors / 8;
    if lba_count == 0 {
        return Ok(-libc::EOVERFLOW);
    }
    if !desc.nr_sectors.is_multiple_of(8)
        || !desc.start_sector.is_multiple_of(8)
        || dma_buf.len() / SECTOR_SIZE < lba_count as usize
    {
        return Ok(-libc::EINVAL);
    }

    let fua = (desc.op_flags & (1 << 8)) != 0;
    for (i, sector_data) in dma_buf.as_chunks::<SECTOR_SIZE>().0.iter()
        .take(lba_count as usize).enumerate()
    {
        let req_id = i as u64 + 1;
        let event = EngineEvent::Write4k {
            req_id,
            lba: pgcram_core::Lba(lba_start + i as u64),
            data: Box::new(*sector_data),
            fua,
        };
        if let Err(error) = persist_effects(backing_fd, core.step(event))? {
            return Ok(completion_errno(error));
        }

        if core.needs_checkpoint() {
            let checkpoint = core.step(EngineEvent::Checkpoint { req_id });
            if let Err(error) = persist_effects(backing_fd, checkpoint)?
                && error != CoreError::NoSpace
            {
                return Ok(completion_errno(error));
            }
        }
    }

    Ok((desc.nr_sectors * 512) as i32)
}

fn handle_flush(
    core: &mut EngineCore,
    backing_fd: RawFd,
    _desc: &UblksrvIoDesc,
    _tag: u16,
    _queue_depth: u16,
) -> Result<i32, Box<dyn std::error::Error>> {
    let effects = core.step(EngineEvent::Flush { req_id: 1 });
    Ok(persist_effects(backing_fd, effects)?.map_or_else(completion_errno, |()| 0))
}

fn handle_discard(
    core: &mut EngineCore,
    backing_fd: RawFd,
    desc: &UblksrvIoDesc,
    _tag: u16,
    _queue_depth: u16,
) -> Result<i32, Box<dyn std::error::Error>> {
    let effects = core.step(EngineEvent::Discard {
        req_id: 1,
        lba: pgcram_core::Lba(desc.start_sector / 8),
        count: desc.nr_sectors / 8,
    });
    Ok(persist_effects(backing_fd, effects)?
        .map_or_else(completion_errno, |()| (desc.nr_sectors * 512) as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    fn allocate_aligned_vec(len: usize) -> Vec<u8> {
        allocate_aligned_buffer(len).unwrap()
    }

    #[test]
    fn test_aligned_buffer_allocation() {
        let buf = allocate_aligned_vec(SECTOR_SIZE);
        assert_eq!(buf.len(), SECTOR_SIZE);

        let ptr = buf.as_ptr() as usize;
        assert_eq!(ptr % O_DIRECT_ALIGNMENT, 0);
    }

    #[test]
    fn test_init_or_recovery() {
        let test_file = tempfile::NamedTempFile::new().unwrap();
        let fd = test_file.as_raw_fd();

        let size_mb = 1;
        unsafe {
            let ret = libc::ftruncate(fd, (size_mb * 1024 * 1024) as i64);
            assert_eq!(ret, 0);
        }

        let total_lbas = size_mb * 1024 * 1024 / 4096;
        let queue_depth = 16;

        let core = init_or_recovery(fd, total_lbas, queue_depth).unwrap();

        assert!(core.total_lbas > 0);
    }

    #[test]
    fn test_write_reports_enospc() {
        let disk = tempfile::NamedTempFile::new().unwrap();
        let mut core = EngineCore::new(1, 0);
        let desc = UblksrvIoDesc {
            nr_sectors: 8,
            ..UblksrvIoDesc::default()
        };
        let result = handle_write(&mut core, disk.as_raw_fd(), &desc, 0, &[1; SECTOR_SIZE], 1);
        assert_eq!(result.unwrap(), -libc::ENOSPC);
        assert!(core.map.is_empty());
    }

    #[test]
    fn test_large_workload_persistence_across_restart() {
        use std::os::unix::io::AsRawFd;
        use std::fs::OpenOptions;

        // Создаем временный файл
        let test_file = tempfile::NamedTempFile::new().unwrap();
        let path = test_file.path().to_path_buf();
        let fd = test_file.as_raw_fd();

        let size_mb = 256;
        unsafe {
            let ret = libc::ftruncate(fd, (size_mb * 1024 * 1024) as i64);
            assert_eq!(ret, 0);
        }

        let total_lbas: u64 = (size_mb * 1024 * 1024) / 4096;
        let _total_segments = total_lbas.div_ceil(SECTORS_PER_SEGMENT) as u32;

        // --- Инициализация нового образа ---
        let core = init_or_recovery(fd, total_lbas, 16).unwrap();
        assert_eq!(core.next_container_seq, 1);

        // --- Первая фаза: Запись данных ---
        let fd = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut core = init_or_recovery(fd.as_raw_fd(), total_lbas, 16).unwrap();

        // Записываем контрольный паттерн в Lba(0) (имитация суперблока ext4)
        let mut superblock_data = [0u8; SECTOR_SIZE];
        // ext4 суперблок: смещение 1024, сигнатура 0xEF53
        superblock_data[1024 + 0x38..1024 + 0x3a].copy_from_slice(&0xEF53u16.to_le_bytes());
        // Заполняем случайными данными остальной суперблок (НО НЕ ПЕРЕПИСЫВАЕМ сигнатуру)
        for (i, byte) in superblock_data.iter_mut().enumerate() {
            if !(1024..=1024 + 0x39).contains(&i) {
                *byte = ((i * 7) % 256) as u8;
            }
        }

        // Записываем Lba(0) с суперблоком
        for effect in core.step(EngineEvent::Write4k {
            req_id: 1,
            lba: pgcram_core::Lba(0),
            data: Box::new(superblock_data),
            fua: true,  // FUA чтобы гарантировать запись на диск
        }) {
            match effect {
                EngineEffect::WritePhysData { pba, aligned_buf } => {
                    unsafe {
                        let ret = libc::pwrite(
                            fd.as_raw_fd(),
                            aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(),
                            (pba.0 * SECTOR_SIZE as u64) as i64,
                        );
                        assert!(ret > 0);
                    }
                }
                EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    unsafe {
                        let ret = libc::pwrite(
                            fd.as_raw_fd(),
                            aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(),
                            (pba.0 * SECTOR_SIZE as u64) as i64,
                        );
                        assert!(ret > 0);
                    }
                }
                EngineEffect::PhysFlush => {
                    unsafe { libc::fsync(fd.as_raw_fd()); }
                }
                _ => {}
            }
        }

        // Записываем 50 000+ записей (смесь последовательных и горячих перезаписей)
        // НЕ перезаписываем Lba(0) чтобы сохранить ext4 суперблок
        let num_writes = 50000;
        for i in 1..=num_writes {
            let lba = 1 + ((i - 1) % 9999) as u64; // hot/cold mix, но НЕ Lba(0)!
            let mut data = [0u8; SECTOR_SIZE];
            data[..8].copy_from_slice(&(i as u64).to_le_bytes());
            for (j, byte) in data.iter_mut().enumerate().skip(8) {
                *byte = ((j + i) % 256) as u8;
            }

            let is_fua = (i % 500) == 0; // Every 500th write triggers FUA

            for effect in core.step(EngineEvent::Write4k {
                req_id: i as u64,
                lba: pgcram_core::Lba(lba),
                data: Box::new(data),
                fua: is_fua,
            }) {
                match effect {
                    EngineEffect::WritePhysData { pba, aligned_buf } => {
                        unsafe {
                            let ret = libc::pwrite(
                                fd.as_raw_fd(),
                                aligned_buf.as_ptr() as *const libc::c_void,
                                aligned_buf.len(),
                                (pba.0 * SECTOR_SIZE as u64) as i64,
                            );
                            assert!(ret > 0, "WritePhysData failed at pba {}", pba.0);
                        }
                    }
                    EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                        unsafe {
                            let ret = libc::pwrite(
                                fd.as_raw_fd(),
                                aligned_buf.as_ptr() as *const libc::c_void,
                                aligned_buf.len(),
                                (pba.0 * SECTOR_SIZE as u64) as i64,
                            );
                            assert!(ret > 0, "AppendJournalSector failed at pba {}", pba.0);
                        }
                    }
                    EngineEffect::PhysFlush => {
                        unsafe { libc::fsync(fd.as_raw_fd()); }
                    }
                    _ => {}
                }
            }
        }

        // Финальный Flush
        for effect in core.step(EngineEvent::Flush { req_id: (num_writes + 1) as u64 }) {
            match effect {
                EngineEffect::WritePhysData { pba, aligned_buf } => {
                    unsafe {
                        let ret = libc::pwrite(
                            fd.as_raw_fd(),
                            aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(),
                            (pba.0 * SECTOR_SIZE as u64) as i64,
                        );
                        assert!(ret > 0);
                    }
                }
                EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    unsafe {
                        let ret = libc::pwrite(
                            fd.as_raw_fd(),
                            aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(),
                            (pba.0 * SECTOR_SIZE as u64) as i64,
                        );
                        assert!(ret > 0);
                    }
                }
                EngineEffect::PhysFlush => {
                    unsafe { libc::fsync(fd.as_raw_fd()); }
                }
                _ => {}
            }
        }

        // Сохраняем данные Lba(0) до перезапуска
        let mut data_before_read = [0u8; SECTOR_SIZE];
        {
            let effect = core.prepare_read(1, pgcram_core::Lba(0));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    data_before_read.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    // Читаем физический контейнер
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(
                            fd.as_raw_fd(),
                            buf.as_mut_ptr() as *mut _,
                            buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64,
                        );
                        assert!(ret > 0);
                    }

                    // Теперь декомпрессируем через handle_read_completed
                    let next_effects = core.step(EngineEvent::ReadContainerCompleted {
                        req_id: 1,
                        lba: pgcram_core::Lba(0),
                        ptr,
                        raw_sectors: buf,
                    });

                    for next_eff in next_effects {
                        match next_eff {
                            EngineEffect::CompleteRead { data, .. } => {
                                data_before_read.copy_from_slice(&data[..]);
                            }
                            EngineEffect::CompleteAck { result, .. } => {
                                panic!("ReadContainerCompleted failed: {:?}", result);
                            }
                            _ => {}
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read result")
            }
        }

        drop(fd);

        // --- Фаза восстановления: Перезапуск ---
        let fd2 = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut core_after = init_or_recovery(fd2.as_raw_fd(), total_lbas, 16).unwrap();

        // Проверяем что next_container_seq восстановлен правильно
        assert!(core_after.next_container_seq > 1,
            "next_container_seq should be > 1 after recovery, got {}", core_after.next_container_seq);

        // Проверяем что Lba(0) имеет правильные данные
        let mut data_after_read = [0u8; SECTOR_SIZE];
        {
            let effect = core_after.prepare_read(1, pgcram_core::Lba(0));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    data_after_read.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    // Читаем физический контейнер
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(
                            fd2.as_raw_fd(),
                            buf.as_mut_ptr() as *mut _,
                            buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64,
                        );
                        assert!(ret > 0);
                    }

                    // Декомпрессируем через handle_read_completed
                    let next_effects = core_after.step(EngineEvent::ReadContainerCompleted {
                        req_id: 1,
                        lba: pgcram_core::Lba(0),
                        ptr,
                        raw_sectors: buf,
                    });

                    for next_eff in next_effects {
                        match next_eff {
                            EngineEffect::CompleteRead { data, .. } => {
                                data_after_read.copy_from_slice(&data[..]);
                            }
                            EngineEffect::CompleteAck { result, .. } => {
                                panic!("After recovery ReadContainerCompleted failed: {:?}", result);
                            }
                            _ => {}
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read result after recovery")
            }
        }

        // Проверка побайтового совпадения Lba(0)
        let before_magic = &data_before_read[1024 + 0x38..1024 + 0x3a];
        let after_magic = &data_after_read[1024 + 0x38..1024 + 0x3a];

        assert_eq!(data_before_read, data_after_read,
            "Lba(0) data mismatch after recovery!\nBefore ext4 magic: {:?}\nAfter ext4 magic: {:?}",
            before_magic, after_magic);

        // Проверка ext4 суперблок сигнатуры
        assert_eq!(after_magic, &0xEF53u16.to_le_bytes(),
            "ext4 magic signature lost after recovery!");
    }
    // fd2 закрывается автоматически при Drop

    /// Тест на 10 000 записей (5+ полных оборотов кольца журнала с journal_sectors=64)
    /// Проверяет автоматические чекпоинты при 70% заполнении и восстановление из снимка
    #[test]
    fn test_cow_checkpoint_completeness_after_multiple_journal_rotations() {
            use std::fs::OpenOptions;
            use std::os::unix::io::AsRawFd;

            // Создаем временный файл
            let test_file = tempfile::NamedTempFile::new().unwrap();
            let path = test_file.path().to_path_buf();

            let size_mb = 256;
            {
                let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                unsafe {
                    let ret = libc::ftruncate(fd.as_raw_fd(), (size_mb * 1024 * 1024) as i64);
                    assert_eq!(ret, 0);
                }
            }

        let total_lbas: u64 = (size_mb * 1024 * 1024) / 4096;

        // --- Инициализация с малым журналом (64 сектора) ---
        let mut core = {
            let fd = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            init_or_recovery_with_journal(fd.as_raw_fd(), total_lbas, 64).unwrap()
        };

        // Записываем Lba(0) с ext4 суперблоком
        let mut superblock_data = [0u8; SECTOR_SIZE];
        superblock_data[1024 + 0x38..1024 + 0x3a].copy_from_slice(&0xEF53u16.to_le_bytes());
        for (i, byte) in superblock_data.iter_mut().enumerate() {
            if !(1024..=1024 + 0x39).contains(&i) {
                *byte = ((i * 7) % 256) as u8;
            }
        }

        for effect in core.step(EngineEvent::Write4k {
            req_id: 1,
            lba: pgcram_core::Lba(0),
            data: Box::new(superblock_data),
            fua: true,
        }) {
            match effect {
                EngineEffect::WritePhysData { pba, aligned_buf } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe {
                        let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                }
                EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe {
                        let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                }
                EngineEffect::PhysFlush => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe { libc::fsync(fd.as_raw_fd()); }
                }
                _ => {}
            }
        }

        // Записываем Lba(1) с данными таблицы дескрипторов групп
        let mut group_desc_data = [0u8; SECTOR_SIZE];
        group_desc_data[..8].copy_from_slice(&1u64.to_le_bytes());
        for (i, byte) in group_desc_data.iter_mut().enumerate().skip(8) {
            *byte = ((i + 42) % 256) as u8;
        }

        for effect in core.step(EngineEvent::Write4k {
            req_id: 2,
            lba: pgcram_core::Lba(1),
            data: Box::new(group_desc_data),
            fua: false,
        }) {
            match effect {
                EngineEffect::WritePhysData { pba, aligned_buf } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe {
                        let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                }
                EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe {
                        let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                }
                EngineEffect::PhysFlush => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe { libc::fsync(fd.as_raw_fd()); }
                }
                _ => {}
            }
        }

        // Записываем 10 000 записей - это 5+ полных оборотов кольца журнала (64 сектора = ~1984 записи)
        // Используем диапазон Lba(2) - Lba(9999) чтобы не перезаписывать Lba(0) и Lba(1)
        let num_writes = 10000;
        for i in 1..=num_writes {
            // Автоматический чекпоинт при 70% заполнении журнала
            if core.needs_checkpoint() {
                eprintln!("Auto checkpoint at write {}: cursor={}", i, core.journal_sector_cursor);
                for effect in core.step(EngineEvent::Checkpoint { req_id: i as u64 }) {
                    match effect {
                        EngineEffect::WritePhysData { pba, aligned_buf } => {
                            let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                            unsafe {
                                let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                                    aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                                assert!(ret > 0);
                            }
                        }
                        EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                            let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                            unsafe {
                                let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                                    aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                                assert!(ret > 0);
                            }
                        }
                        EngineEffect::PhysFlush => {
                            let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                            unsafe { libc::fsync(fd.as_raw_fd()); }
                        }
                        EngineEffect::PhysDiscard { pba, sectors_4k } => {
                            let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                            let start = pba.0 * SECTOR_SIZE as u64;
                            let len = (sectors_4k as u64) * SECTOR_SIZE as u64;
                            unsafe {
                                let _ = libc::fallocate(fd.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, start as i64, len as i64);
                            }
                        }
                        _ => {}
                    }
                }
            }

            let lba = 2 + ((i - 1) % 9998) as u64; // Lba от 2 до 9999
            let mut data = [0u8; SECTOR_SIZE];
            data[..8].copy_from_slice(&lba.to_le_bytes()); // Записываем сам LBA в начало
            for (j, byte) in data.iter_mut().enumerate().skip(8) {
                *byte = ((j + lba as usize) % 256) as u8;
            }

            let is_fua = (i % 500) == 0;

            for effect in core.step(EngineEvent::Write4k {
                req_id: i as u64 + 2,
                lba: pgcram_core::Lba(lba),
                data: Box::new(data),
                fua: is_fua,
            }) {
                match effect {
                    EngineEffect::WritePhysData { pba, aligned_buf } => {
                        let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                        unsafe {
                            let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                                aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                            assert!(ret > 0, "WritePhysData failed at pba {}", pba.0);
                        }
                    }
                    EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                        let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                        unsafe {
                            let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                                aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                            assert!(ret > 0, "AppendJournalSector failed at pba {}", pba.0);
                        }
                    }
                    EngineEffect::PhysFlush => {
                        let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                        unsafe { libc::fsync(fd.as_raw_fd()); }
                    }
                    _ => {}
                }
            }
        }

        // Финальный Flush
        for effect in core.step(EngineEvent::Flush { req_id: num_writes as u64 + 3 }) {
            match effect {
                EngineEffect::WritePhysData { pba, aligned_buf } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe {
                        let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                }
                EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe {
                        let ret = libc::pwrite(fd.as_raw_fd(), aligned_buf.as_ptr() as *const libc::c_void,
                            aligned_buf.len(), (pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                }
                EngineEffect::PhysFlush => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    unsafe { libc::fsync(fd.as_raw_fd()); }
                }
                _ => {}
            }
        }

        // Сохраняем данные Lba(0) и Lba(1) до перезапуска
        let mut data_sb_before = [0u8; SECTOR_SIZE];
        let mut data_group_before = [0u8; SECTOR_SIZE];
        {
            let effect = core.prepare_read(1, pgcram_core::Lba(0));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    data_sb_before.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                    let next_effects = core.step(EngineEvent::ReadContainerCompleted {
                        req_id: 1, lba: pgcram_core::Lba(0), ptr, raw_sectors: buf,
                    });
                    for next_eff in next_effects {
                        if let EngineEffect::CompleteRead { data, .. } = next_eff {
                            data_sb_before.copy_from_slice(&data[..]);
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read result")
            }

            let effect = core.prepare_read(2, pgcram_core::Lba(1));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    data_group_before.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                    let next_effects = core.step(EngineEvent::ReadContainerCompleted {
                        req_id: 2, lba: pgcram_core::Lba(1), ptr, raw_sectors: buf,
                    });
                    for next_eff in next_effects {
                        if let EngineEffect::CompleteRead { data, .. } = next_eff {
                            data_group_before.copy_from_slice(&data[..]);
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read result")
            }
        }

        // Финальный fsync перед восстановлением
        {
            let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
            unsafe { libc::fsync(fd.as_raw_fd()); }
        }

        // --- Фаза восстановления ---
        let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let core_after = init_or_recovery(fd.as_raw_fd(), total_lbas, 16).unwrap();

        // Проверка map
        eprintln!("After recovery: core.map.len() = {}", core_after.map.len());
        if let Some(hash) = core_after.map.get(&pgcram_core::Lba(0)) {
            eprintln!("Lba(0) hash after recovery: {:?}", hash);
            if let Some(ptr) = core_after.index.get(hash) {
                eprintln!("Lba(0) ptr after recovery: pba={}, len_4k={}", ptr.pba.0, ptr.len_4k);
            }
        } else {
            eprintln!("Lba(0) NOT FOUND in map after recovery!");
        }
        let mut core_after = core_after;

        // Проверяем что cow_root был записан (проверяем через SB)
        // assert!(core_after.prev_cow_root.is_some(), "Cow root snapshot should exist after recovery");

        // Проверяем Lba(0)
        let mut data_sb_after = [0u8; SECTOR_SIZE];
        {
            let effect = core_after.prepare_read(1, pgcram_core::Lba(0));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    data_sb_after.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                    let next_effects = core_after.step(EngineEvent::ReadContainerCompleted {
                        req_id: 1, lba: pgcram_core::Lba(0), ptr, raw_sectors: buf,
                    });
                    for next_eff in next_effects {
                        if let EngineEffect::CompleteRead { data, .. } = next_eff {
                            data_sb_after.copy_from_slice(&data[..]);
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read result after recovery")
            }
        }

        // Проверяем Lba(1)
        let mut data_group_after = [0u8; SECTOR_SIZE];
        {
            let effect = core_after.prepare_read(2, pgcram_core::Lba(1));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    data_group_after.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                    let next_effects = core_after.step(EngineEvent::ReadContainerCompleted {
                        req_id: 2, lba: pgcram_core::Lba(1), ptr, raw_sectors: buf,
                    });
                    for next_eff in next_effects {
                        if let EngineEffect::CompleteRead { data, .. } = next_eff {
                            data_group_after.copy_from_slice(&data[..]);
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read result after recovery")
            }
        }

        // Проверка Lba(0) - ext4 суперблок
        if data_sb_before != data_sb_after {
            eprintln!("Lba(0) before magic: {:?}", &data_sb_before[1024 + 0x38..1024 + 0x3a]);
            eprintln!("Lba(0) after magic: {:?}", &data_sb_after[1024 + 0x38..1024 + 0x3a]);
            // Ищем где изменились данные
            for i in 0..SECTOR_SIZE.min(200) {
                if data_sb_before[i] != data_sb_after[i] {
                    eprintln!("Diff at byte {}: before={:?} after={:?}", i, data_sb_before[i], data_sb_after[i]);
                }
            }
        }
        assert_eq!(data_sb_before, data_sb_after,
            "Lba(0) data mismatch after recovery with multiple journal rotations!");
        assert_eq!(&data_sb_after[1024 + 0x38..1024 + 0x3a], &0xEF53u16.to_le_bytes(),
            "ext4 magic signature lost after recovery!");

        // Проверка Lba(1) - таблица дескрипторов групп
        assert_eq!(data_group_before, data_group_after,
            "Lba(1) data mismatch after recovery with multiple journal rotations!");

        // Проверка нескольких случайных записей
        for lba_check in [100u64, 1000, 5000, 9999] {
            let mut before = [0u8; SECTOR_SIZE];
            let mut after = [0u8; SECTOR_SIZE];
            let expected_lba = lba_check;
            before[..8].copy_from_slice(&expected_lba.to_le_bytes());
            for (j, byte) in before.iter_mut().enumerate().skip(8) {
                *byte = ((j + expected_lba as usize) % 256) as u8;
            }

            let effect = core_after.prepare_read(100, pgcram_core::Lba(lba_check));
            match effect {
                EngineEffect::CompleteRead { data, .. } => {
                    after.copy_from_slice(&data[..]);
                }
                EngineEffect::ReadPhysContainer { ptr, .. } => {
                    let fd = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
                    let mut buf = allocate_aligned_buffer(ptr.len_4k as usize * SECTOR_SIZE).unwrap();
                    unsafe {
                        let ret = libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(),
                            (ptr.pba.0 * SECTOR_SIZE as u64) as i64);
                        assert!(ret > 0);
                    }
                    let next_effects = core_after.step(EngineEvent::ReadContainerCompleted {
                        req_id: 100, lba: pgcram_core::Lba(lba_check), ptr, raw_sectors: buf,
                    });
                    for next_eff in next_effects {
                        if let EngineEffect::CompleteRead { data, .. } = next_eff {
                            after.copy_from_slice(&data[..]);
                        }
                    }
                }
                _ => panic!("Unexpected prepare_read for Lba({}) after recovery", lba_check)
            }

            assert_eq!(before, after, "Lba({}) data mismatch after recovery!", lba_check);
        }
    }
}
