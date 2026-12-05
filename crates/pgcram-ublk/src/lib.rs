// File: crates/pgcram-ublk/src/lib.rs
// Project: pgcram
// Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
// Copyright (c) 2026 Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович). All rights reserved.
// SPDX-License-Identifier: BUSL-1.1
//
// Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
// Non-production evaluation and benchmarking are permitted.
// Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
//
use pgcram_core::{CoreError, Lba, Pba, SECTOR_SIZE};
use pgcram_engine::{EngineCore, EngineEffect, EngineEvent};

pub trait RawBlockDevice {
    fn read_at(&self, pba: Pba, buf: &mut [u8]) -> Result<(), CoreError>;
    fn write_at(&mut self, pba: Pba, buf: &[u8]) -> Result<(), CoreError>;
    fn flush(&mut self) -> Result<(), CoreError>;
    fn discard(&mut self, pba: Pba, sectors_4k: u32) -> Result<(), CoreError>;
}

pub struct ImperativeShell<D: RawBlockDevice> {
    pub core: EngineCore,
    pub device: D,
    next_req_id: u64,
    persistence_failed: bool,
}

impl<D: RawBlockDevice> ImperativeShell<D> {
    pub fn new(core: EngineCore, device: D) -> Self {
        Self {
            core,
            device,
            next_req_id: 1,
            persistence_failed: false,
        }
    }

    pub fn write_4k(
        &mut self,
        lba: Lba,
        data: [u8; SECTOR_SIZE],
        fua: bool,
    ) -> Result<(), CoreError> {
        self.check_backing()?;
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let effects = self.core.step(EngineEvent::Write4k {
            req_id,
            lba,
            data: Box::new(data),
            fua,
        });
        self.execute_effects(effects)?;
        self.checkpoint_if_needed(req_id)
    }

    pub fn read_4k(&mut self, lba: Lba) -> Result<[u8; SECTOR_SIZE], CoreError> {
        self.check_backing()?;
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let initial_effect = self.core.prepare_read(req_id, lba);
        self.execute_effects(vec![initial_effect])?
            .ok_or(CoreError::InvariantViolation("Чтение не вернуло буфер"))
    }

    pub fn flush(&mut self) -> Result<(), CoreError> {
        self.check_backing()?;
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let effects = self.core.step(EngineEvent::Flush { req_id });
        self.execute_effects(effects)?;
        self.checkpoint_if_needed(req_id)
    }

    pub fn discard(&mut self, lba: Lba, count: u32) -> Result<(), CoreError> {
        self.check_backing()?;
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let effects = self.core.step(EngineEvent::Discard { req_id, lba, count });
        self.execute_effects(effects)?;
        self.checkpoint_if_needed(req_id)
    }

    fn check_backing(&self) -> Result<(), CoreError> {
        if self.persistence_failed {
            return Err(CoreError::InvariantViolation(
                "Backing persistence failed; recover before continuing",
            ));
        }
        Ok(())
    }

    fn checkpoint_if_needed(&mut self, req_id: u64) -> Result<(), CoreError> {
        if self.core.needs_checkpoint() {
            let effects = self.core.step(EngineEvent::Checkpoint { req_id });
            match self.execute_effects(effects) {
                Err(CoreError::NoSpace) if !self.persistence_failed => {}
                result => {
                    result?;
                }
            }
        }
        Ok(())
    }

    fn execute_effects(
        &mut self,
        effects: Vec<EngineEffect>,
    ) -> Result<Option<[u8; SECTOR_SIZE]>, CoreError> {
        let mut read_result = None;

        for effect in effects {
            match effect {
                EngineEffect::WritePhysData { pba, aligned_buf }
                | EngineEffect::AppendJournalSector { pba, aligned_buf } => {
                    if aligned_buf.len() % SECTOR_SIZE != 0 {
                        return Err(CoreError::UnalignedIo);
                    }
                    self.device
                        .write_at(pba, &aligned_buf)
                        .inspect_err(|_| self.persistence_failed = true)?;
                }
                EngineEffect::PhysFlush => {
                    self.device.flush().inspect_err(|_| self.persistence_failed = true)?;
                }
                EngineEffect::PhysDiscard { pba, sectors_4k } => {
                    self.device
                        .discard(pba, sectors_4k)
                        .inspect_err(|_| self.persistence_failed = true)?;
                }
                EngineEffect::ReadPhysContainer { req_id, lba, ptr } => {
                    let mut buf = vec![0u8; ptr.len_4k as usize * SECTOR_SIZE];
                    self.device.read_at(ptr.pba, &mut buf)?;
                    let next_effects = self.core.step(EngineEvent::ReadContainerCompleted {
                        req_id,
                        lba,
                        ptr,
                        raw_sectors: buf,
                    });
                    if let Some(data) = self.execute_effects(next_effects)? {
                        read_result = Some(data);
                    }
                }
                EngineEffect::CompleteRead { data, .. } => {
                    read_result = Some(*data);
                }
                EngineEffect::CompleteAck { result, .. } => {
                    result?;
                }
            }
        }

        Ok(read_result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingFlushDevice;

    impl RawBlockDevice for FailingFlushDevice {
        fn read_at(&self, _pba: Pba, _buf: &mut [u8]) -> Result<(), CoreError> {
            unreachable!("The test never reads persisted data");
        }

        fn write_at(&mut self, _pba: Pba, _buf: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), CoreError> {
            Err(CoreError::NoSpace)
        }

        fn discard(&mut self, _pba: Pba, _sectors_4k: u32) -> Result<(), CoreError> {
            unreachable!("A failed flush must stop before discard");
        }
    }

    #[test]
    fn failed_persistence_prevents_further_writes() {
        let mut shell = ImperativeShell::new(EngineCore::new(2, 1), FailingFlushDevice);
        shell.write_4k(Lba(0), [1; SECTOR_SIZE], false).unwrap();
        assert_eq!(shell.flush(), Err(CoreError::NoSpace));
        let lsn = shell.core.lsn;

        assert!(shell.write_4k(Lba(1), [2; SECTOR_SIZE], false).is_err());
        assert_eq!(shell.core.lsn, lsn);
        assert!(!shell.core.map.contains_key(&Lba(1)));
    }
}
