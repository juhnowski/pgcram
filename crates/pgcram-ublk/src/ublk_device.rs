// File: crates/pgcram-ublk/src/ublk_device.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
use std::os::fd::RawFd;
use std::ffi::CString;
use io_uring::{IoUring, opcode, types, squeue, cqueue};

// UAPI константы из linux/ublk_cmd.h
// ============================================================================
// Admin command codes
const UBLK_CMD_ADD_DEV: u8 = 0x04;
const UBLK_CMD_DEL_DEV: u8 = 0x05;
const UBLK_CMD_START_DEV: u8 = 0x06;
const UBLK_CMD_STOP_DEV: u8 = 0x07;
const UBLK_CMD_SET_PARAMS: u8 = 0x08;

// Control command ioctl macros: _IOWR('u', nr, struct ublksrv_ctrl_cmd)
pub const UBLK_U_CMD_ADD_DEV: u64 = _IOWR(b'u', UBLK_CMD_ADD_DEV, size_of::<UblksrvCtrlCmd>() as u32);
pub const UBLK_U_CMD_DEL_DEV: u64 = _IOW(b'u', UBLK_CMD_DEL_DEV, size_of::<UblksrvCtrlCmd>() as u32);
pub const UBLK_U_CMD_START_DEV: u64 = _IOWR(b'u', UBLK_CMD_START_DEV, size_of::<UblksrvCtrlCmd>() as u32);
pub const UBLK_U_CMD_STOP_DEV: u64 = _IOW(b'u', UBLK_CMD_STOP_DEV, size_of::<UblksrvCtrlCmd>() as u32);
pub const UBLK_U_CMD_SET_PARAMS: u64 = _IOWR(b'u', UBLK_CMD_SET_PARAMS, size_of::<UblksrvCtrlCmd>() as u32);

// IO command constants
pub const UBLK_U_IO_FETCH_REQ: u64 = _IOWR(b'u', 0x20, size_of::<UblksrvIoCmd>() as u32);
pub const UBLK_U_IO_COMMIT_AND_FETCH_REQ: u64 = _IOWR(b'u', 0x21, size_of::<UblksrvIoCmd>() as u32);

// Helper function to compute size_of without std
#[inline]
const fn size_of<T>() -> usize {
    std::mem::size_of::<T>()
}

// ============================================================================
// Структуры в точном соответствии с linux/ublk_cmd.h (#[repr(C)])
// ============================================================================

/// struct ublksrv_ctrl_cmd — обёртка для всех control ioctl команд
/// Размер: 32 байта (на 64-битной системе)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UblksrvCtrlCmd {
    pub dev_id: u32,        // dev_id: must be valid
    pub queue_id: u16,      // queue_id: -1 if not for a queue
    pub len: u16,           // cmd specific buffer length
    pub addr: u64,          // buffer address (points to params/dev_info/etc)
    pub data: [u64; 1],     // inline data (single element array)
    pub dev_path_len: u16,  // for UBLK_F_UNPRIVILEGED_DEV only
    pub pad: u16,
    pub reserved: u32,
}

impl Default for UblksrvCtrlCmd {
    fn default() -> Self {
        UblksrvCtrlCmd {
            dev_id: 0,
            queue_id: 0xffff, // -1 as u16
            len: 0,
                addr: 0,
                data: [unsafe { libc::getpid() } as u64],
            dev_path_len: 0,
            pad: 0,
            reserved: 0,
        }
    }
}

/// struct ublksrv_ctrl_dev_info — параметры устройства при ADD_DEV
/// Размер: 64 байта
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblksrvCtrlDevInfo {
    pub nr_hw_queues: u16,
    pub queue_depth: u16,
    pub state: u16,
    pub pad0: u16,
    pub max_io_buf_bytes: u32,
    pub dev_id: u32,
    pub ublksrv_pid: i32,
    pub pad1: u32,
    pub flags: u64,
    pub ublksrv_flags: u64,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub reserved1: u64,
    pub reserved2: u64,
}

/// struct ublk_param_basic — базовые параметры устройства
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamBasic {
    pub attrs: u32,
    pub logical_bs_shift: u8,
    pub physical_bs_shift: u8,
    pub io_opt_shift: u8,
    pub io_min_shift: u8,
    pub max_sectors: u32,
    pub chunk_sectors: u32,
    pub dev_sectors: u64,
    pub virt_boundary_mask: u64,
}

/// struct ublk_param_discard — параметры TRIM/DISCARD
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamDiscard {
    pub discard_alignment: u32,
    pub discard_granularity: u32,
    pub max_discard_sectors: u32,
    pub max_write_zeroes_sectors: u32,
    pub max_discard_segments: u16,
    pub reserved0: u16,
}

/// struct ublk_param_devt — read-only device number (заполняется ядром)
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamDevt {
    pub char_major: u32,
    pub char_minor: u32,
    pub disk_major: u32,
    pub disk_minor: u32,
}

/// struct ublk_param_zoned — параметры zoned устройства
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamZoned {
    pub max_open_zones: u32,
    pub max_active_zones: u32,
    pub max_zone_append_sectors: u32,
    pub reserved: [u8; 20],
}

/// struct ublk_param_dma_align — выравнивание DMA
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamDmaAlign {
    pub alignment: u32,
    pub pad: [u8; 4],
}

/// struct ublk_param_segment — параметры сегментов
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamSegment {
    pub seg_boundary_mask: u64,
    pub max_segment_size: u32,
    pub max_segments: u16,
    pub pad: [u8; 2],
}

/// struct ublk_param_integrity — параметры целостности
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblkParamIntegrity {
    pub flags: u32,
    pub max_integrity_segments: u16,
    pub interval_exp: u8,
    pub metadata_size: u8,
    pub pi_offset: u8,
    pub csum_type: u8,
    pub tag_size: u8,
    pub pad: [u8; 5],
}

/// struct ublk_params — все параметры устройства
/// Размер: 160+ байт (зависит от структуры)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UblkParams {
    pub len: u32,           // total length of params buffer
    pub types: u32,         // bitmask of UBLK_PARAM_TYPE_*
    pub basic: UblkParamBasic,
    pub discard: UblkParamDiscard,
    pub devt: UblkParamDevt,
    pub zoned: UblkParamZoned,
    pub dma: UblkParamDmaAlign,
    pub seg: UblkParamSegment,
    pub integrity: UblkParamIntegrity,
}

impl Default for UblkParams {
    fn default() -> Self {
        UblkParams {
            len: size_of::<UblkParams>() as u32,
            types: 0,
            basic: UblkParamBasic::default(),
            discard: UblkParamDiscard::default(),
            devt: UblkParamDevt::default(),
            zoned: UblkParamZoned::default(),
            dma: UblkParamDmaAlign::default(),
            seg: UblkParamSegment::default(),
            integrity: UblkParamIntegrity::default(),
        }
    }
}

// ============================================================================
// Структуры для I/O запросов (из linux/ublk_cmd.h)
// ============================================================================

/// struct ublksrv_io_desc — дескриптор I/O в shared memory
/// Размер: 24 байта
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblksrvIoDesc {
    // op: bit 0-7, flags: bit 8-31
    pub op_flags: u32,
    pub nr_sectors: u32,    // or nr_zones for REPORT_ZONES
    pub start_sector: u64,  // start sector for this I/O
    pub addr: u64,          // buffer address in ublksrv daemon vm space
}

/// struct ublksrv_io_cmd — I/O команда для FETCH/COMMIT
/// Размер: 16 байт
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UblksrvIoCmd {
    pub q_id: u16,
    pub tag: u16,
    pub result: i32,
    pub addr: u64,          // buffer address (valid for FETCH* only)
}

// ============================================================================
// Операционные константы из linux/ublk_cmd.h
// ============================================================================

// I/O operation codes
#[allow(dead_code)]
pub const UBLK_IO_OP_READ: u32 = 0;
#[allow(dead_code)]
pub const UBLK_IO_OP_WRITE: u32 = 1;
#[allow(dead_code)]
pub const UBLK_IO_OP_FLUSH: u32 = 2;
#[allow(dead_code)]
pub const UBLK_IO_OP_DISCARD: u32 = 3;

// I/O flags
#[allow(dead_code)]
pub const UBLK_IO_F_FUA: u32 = 1 << 13;
#[allow(dead_code)]
pub const UBLK_IO_F_SHMEM_ZC: u32 = 1 << 19;

// I/O result codes
#[allow(dead_code)]
pub const UBLK_IO_RES_OK: i32 = 0;
#[allow(dead_code)]
pub const UBLK_IO_RES_NEED_GET_DATA: i32 = 1;
#[allow(dead_code)]
pub const UBLK_IO_RES_ABORT: i32 = -libc::ENODEV;

// Feature flags
#[allow(dead_code)]
pub const UBLK_F_USER_RECOVERY: u64 = 1 << 3;
#[allow(dead_code)]
pub const UBLK_F_UNPRIVILEGED_DEV: u64 = 1 << 5;
#[allow(dead_code)]
pub const UBLK_F_SUPPORT_ZERO_COPY: u64 = 1 << 0;
#[allow(dead_code)]
pub const UBLK_F_BATCH_IO: u64 = 1 << 15;

// Parameter type flags
pub const UBLK_PARAM_TYPE_BASIC: u32 = 1 << 0;
pub const UBLK_PARAM_TYPE_DISCARD: u32 = 1 << 1;
const UBLK_ATTR_VOLATILE_CACHE: u32 = 1 << 2;

// Device state
pub const UBLK_S_DEV_DEAD: u16 = 0;
#[allow(dead_code)]
pub const UBLK_S_DEV_LIVE: u16 = 1;

// Block device constants
const BLK_SECTOR_SIZE: u64 = 512;

// ============================================================================
// Макросы для создания ioctl команд (как в Linux UAPI)
// ============================================================================

/// _IOC(dir, type, nr, size) — вычисляет ioctl код
/// SAFETY: Эти функции только вычисляют ioctl код, не выполняя его
#[inline]
#[allow(non_snake_case)]
const fn _IOC(dir: u8, type_: u8, nr: u8, size: u32) -> u64 {
    ((dir as u64) << 30) | ((size as u64) << 16) | ((type_ as u64) << 8) | (nr as u64)
}

/// _IOWR(type, nr, size) — read/write ioctl
#[inline]
#[allow(non_snake_case)]
const fn _IOWR(type_: u8, nr: u8, size: u32) -> u64 {
    _IOC(3, type_, nr, size)
}

/// _IOW(type, nr, size) — write-only ioctl
#[inline]
#[allow(non_snake_case)]
const fn _IOW(type_: u8, nr: u8, size: u32) -> u64 {
    _IOC(1, type_, nr, size)
}

/// _IOR(type, nr, size) — read-only ioctl
#[inline]
#[allow(non_snake_case)]
const fn _IOR(type_: u8, nr: u8, size: u32) -> u64 {
    _IOC(2, type_, nr, size)
}

// ============================================================================
// UBLK Device wrapper
// ============================================================================

/// Безопасная обёртка над UBLK устройством
#[allow(dead_code)]
pub struct UblkDevice {
    pub dev_id: i32,
    pub control_fd: Option<RawFd>,
    pub queue_depth: u32,
    pub block_size: u32,
    pub nr_sectors: u64,
}

impl UblkDevice {
    /// Submit a control command via io_uring UringCmd80.
    /// The Linux kernel's /dev/ublk-control does not support the traditional syscall-based
    /// libc::ioctl() (returns ENOTTY); instead it accepts control commands exclusively
    /// through io_uring UringCmd80 (128-byte SQE io_uring::squeue::Entry128).
    pub(crate) fn submit_ctrl_cmd(
        control_fd: RawFd,
        cmd_op: u64,
        cmd: &UblksrvCtrlCmd,
    ) -> Result<i32, Box<dyn std::error::Error>> {
        // Convert the 32-byte cmd struct into an 80-byte array for UringCmd80
        let cmd_bytes = unsafe {
            std::slice::from_raw_parts(cmd as *const UblksrvCtrlCmd as *const u8, std::mem::size_of::<UblksrvCtrlCmd>())
        };
        let mut sqe_cmd = [0u8; 80];
        sqe_cmd[..cmd_bytes.len()].copy_from_slice(cmd_bytes);

        // Build io_uring with Entry128 for UringCmd80
        let mut ring = IoUring::<squeue::Entry128, cqueue::Entry>::builder()
            .build(4)?;

        // Create UringCmd80 opcode
        let cmd_op_64 = cmd_op as u32;
        let sqe = opcode::UringCmd80::new(types::Fd(control_fd), cmd_op_64)
            .cmd(sqe_cmd)
            .build();

        // Submit and wait for completion
        unsafe {
            ring.submission()
                .push(&sqe)
                .map_err(|e| format!("Failed to push SQE: {}", e))?;
        }
        ring.submit_and_wait(1)?;

        let mut cqe_iter = ring.completion();
        let cqe = cqe_iter.next().ok_or("No CQE available")?;

        let ret = cqe.result();
        if ret < 0 {
            Err(std::io::Error::from_raw_os_error(-ret).into())
        } else {
            Ok(ret)
        }
    }
    /// Создаёт новое UBLK устройство
    ///
    /// Sequence per UAPI:
    /// 1. Открыть /dev/ublk-control
    /// 2. UBLK_U_CMD_ADD_DEV с ublksrv_ctrl_dev_info
    /// 3. UBLK_U_CMD_SET_PARAMS с ublk_params
    /// 4. mmap очереди дескрипторов (выполняется в io_uring_runner)
    /// 5. UBLK_U_CMD_START_DEV (в отдельном потоке, так как ядро ждёт все FETCH_REQ)
    pub fn new(dev_id: i32, queue_depth: u16, max_io_buf_bytes: u32) -> Result<Self, Box<dyn std::error::Error>> {
        // Открываем /dev/ublk-control через C-строку (избегаем File name too long)
        let control_path = c"/dev/ublk-control";

        let control_fd = unsafe {
            libc::open(
                control_path.as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC,
            )
        };

        if control_fd < 0 {
            return Err(format!("Cannot open /dev/ublk-control: {}", std::io::Error::last_os_error()).into());
        }

        // UBLK_U_CMD_ADD_DEV
        let mut dev_info = UblksrvCtrlDevInfo {
            nr_hw_queues: 1,
            queue_depth,
            state: UBLK_S_DEV_DEAD,
            pad0: 0,
            max_io_buf_bytes,
            dev_id: dev_id as u32,  // если -1, ядро выберет автоматически
            ublksrv_pid: unsafe { libc::getpid() } as i32,
            pad1: 0,
            flags: UBLK_F_USER_RECOVERY,  // включаем recovery
            ublksrv_flags: 0,
            owner_uid: 0,
            owner_gid: 0,
            reserved1: 0,
            reserved2: 0,
        };

        let cmd: UblksrvCtrlCmd = UblksrvCtrlCmd {
            dev_id: dev_info.dev_id,
            queue_id: 0xffff,
            len: size_of::<UblksrvCtrlDevInfo>() as u16,
            addr: &mut dev_info as *mut UblksrvCtrlDevInfo as u64,
            data: [0; 1],
            dev_path_len: 0,
            pad: 0,
            reserved: 0,
        };

        // UBLK_U_CMD_ADD_DEV via io_uring UringCmd80
        let ret = Self::submit_ctrl_cmd(control_fd, UBLK_U_CMD_ADD_DEV, &cmd)?;

        if ret < 0 {
            unsafe { libc::close(control_fd); }
            return Err(format!("UBLK_U_CMD_ADD_DEV failed: {}", std::io::Error::last_os_error()).into());
        }

        // Ядро вернуло фактический dev_id в cmd
        let actual_dev_id = dev_info.dev_id as i32;
        log::info!("Added UBLK device with dev_id={}", actual_dev_id);

        Ok(UblkDevice {
            dev_id: actual_dev_id,
            control_fd: Some(control_fd),
            queue_depth: queue_depth as u32,
            block_size: 4096,
            nr_sectors: 0,
        })
    }

    /// Устанавливает параметры устройства через UBLK_U_CMD_SET_PARAMS
    pub fn set_params(&mut self, total_lbas: u64) -> Result<(), Box<dyn std::error::Error>> {
        let control_fd = self.control_fd.ok_or("Control fd not open")?;

        let params = UblkParams {
            len: size_of::<UblkParams>() as u32,
            types: UBLK_PARAM_TYPE_BASIC | UBLK_PARAM_TYPE_DISCARD,
            basic: UblkParamBasic {
                // Writes can be acknowledged before the container and WAL are durable.
                attrs: UBLK_ATTR_VOLATILE_CACHE,
                logical_bs_shift: 12,    // 4096 bytes
                physical_bs_shift: 12,   // 4096 bytes
                io_opt_shift: 12,        // 4096 bytes
                io_min_shift: 12,        // 4096 bytes
                max_sectors: 1024,       // 512KB max I/O (1024 * 512)
                chunk_sectors: 0,
                dev_sectors: total_lbas * (4096 / BLK_SECTOR_SIZE),  // в 512-байтовых секторах
                virt_boundary_mask: 0,
            },
            discard: UblkParamDiscard {
                discard_alignment: 0,
                discard_granularity: 4096,
                max_discard_sectors: 1024,
                max_write_zeroes_sectors: 0,
                max_discard_segments: 1,
                reserved0: 0,
            },
            devt: UblkParamDevt::default(),
            zoned: UblkParamZoned::default(),
            dma: UblkParamDmaAlign::default(),
            seg: UblkParamSegment::default(),
            integrity: UblkParamIntegrity::default(),
        };

        let cmd = UblksrvCtrlCmd {
            dev_id: self.dev_id as u32,
            queue_id: 0xffff,
            len: size_of::<UblkParams>() as u16,
            addr: &params as *const UblkParams as u64,
            data: [0; 1],
            dev_path_len: 0,
            pad: 0,
            reserved: 0,
        };

        // UBLK_U_CMD_SET_PARAMS via io_uring UringCmd80
        let ret = Self::submit_ctrl_cmd(control_fd, UBLK_U_CMD_SET_PARAMS, &cmd)?;

        if ret < 0 {
            return Err(format!("UBLK_U_CMD_SET_PARAMS failed: {}", std::io::Error::last_os_error()).into());
        }

        self.nr_sectors = total_lbas * (4096 / BLK_SECTOR_SIZE);
        log::info!("Set params: {} sectors ({} bytes)", self.nr_sectors, self.nr_sectors * BLK_SECTOR_SIZE);
        Ok(())
    }

    /// Запускает блочное устройство через UBLK_U_CMD_START_DEV в отдельном потоке.
    ///
    /// Важно: START_DEV блокируется ядром до приёма всех начальных FETCH_REQ из io_uring,
    /// поэтому запускаем его в фоновом потоке.
    #[allow(dead_code)]
    pub fn start_device(&self) -> Result<(), Box<dyn std::error::Error>> {
        let control_fd = self.control_fd.ok_or("Control fd not open")?;
        let dev_id = self.dev_id;
        let pid = unsafe { libc::getpid() } as i32;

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
                    log::info!("UBLK device /dev/ublkb{} started (pid={})", dev_id, pid);
                }
                Err(e) => {
                    log::error!("UBLK_U_CMD_START_DEV failed for dev {}: {}", dev_id, e);
                }
            }
        });

        Ok(())
    }

    /// Останавливает устройство через UBLK_U_CMD_STOP_DEV
    pub fn stop_device(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let control_fd = self.control_fd.ok_or("Control fd not open")?;

        let cmd = UblksrvCtrlCmd {
            dev_id: self.dev_id as u32,
            queue_id: 0xffff,
            len: 0,
                addr: 0,
                data: [unsafe { libc::getpid() } as u64],
            dev_path_len: 0,
            pad: 0,
            reserved: 0,
        };

        // UBLK_U_CMD_STOP_DEV via io_uring UringCmd80
        let ret = Self::submit_ctrl_cmd(control_fd, UBLK_U_CMD_STOP_DEV, &cmd)?;

        if ret < 0 {
            log::error!("UBLK_U_CMD_STOP_DEV failed: {}", std::io::Error::last_os_error());
        }

        Ok(())
    }

    /// Удаляет устройство через UBLK_U_CMD_DEL_DEV
    pub fn delete_device(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let control_fd = self.control_fd.ok_or("Control fd not open")?;

        let cmd = UblksrvCtrlCmd {
            dev_id: self.dev_id as u32,
            queue_id: 0xffff,
            len: 0,
                addr: 0,
                data: [unsafe { libc::getpid() } as u64],
            dev_path_len: 0,
            pad: 0,
            reserved: 0,
        };

        // UBLK_U_CMD_DEL_DEV via io_uring UringCmd80
        let ret = Self::submit_ctrl_cmd(control_fd, UBLK_U_CMD_DEL_DEV, &cmd)?;

        if ret < 0 {
            log::error!("UBLK_U_CMD_DEL_DEV failed: {}", std::io::Error::last_os_error());
            return Err(format!("UBLK_U_CMD_DEL_DEV failed: {}", std::io::Error::last_os_error()).into());
        }

        if let Some(fd) = self.control_fd.take() {
            unsafe {
                libc::close(fd);
            }
        }

        log::info!("UBLK device /dev/ublkb{} deleted", self.dev_id);
        Ok(())
    }

    /// Открывает устройство для I/O (/dev/ublkc{dev_id})
    /// Использует CString для правильного открытия пути
    pub fn open_device_fd(&self) -> Result<RawFd, Box<dyn std::error::Error>> {
        // CString для /dev/ublkc{dev_id}
        let device_path = CString::new(format!("/dev/ublkc{}", self.dev_id))
            .map_err(|e| format!("Invalid device path: {e}"))?;

        let fd = unsafe {
            libc::open(
                device_path.as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC,
            )
        };

        if fd < 0 {
            return Err(format!("Cannot open /dev/ublkc{}: {}", self.dev_id, std::io::Error::last_os_error()).into());
        }

        Ok(fd)
    }
}

impl Drop for UblkDevice {
    fn drop(&mut self) {
        let _ = self.stop_device();
        let _ = self.delete_device();
    }
}
