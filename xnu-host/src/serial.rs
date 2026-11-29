use std::{
    fmt,
    time::{Duration, Instant},
};

use stela_compiler::{
    GuestAddress, Lifter,
    aarch64::{AddressMode, Decoder, MemoryTransfer, Operation, Register, Width},
};
use stela_engine::machine::{
    Cpu, Host, Machine, NoDevices, RequirementKind, Stop,
    engine::RunBudget,
    mmu::{
        self, Access, MemoryType, Outcome, TableMemory,
        alignment::{Kind, Shape},
    },
};

use crate::host::{CLOCK, PosixHost};

pub(crate) type Board = Machine<PosixHost, NoDevices>;
const PAGE: u64 = 4096;
const UPPER: u64 = 0xffff_8000_0000_0000;

#[derive(Debug)]
pub(crate) enum End {
    Engine(Stop),
    Data { address: u64, outcome: Outcome },
    Budget,
}

impl fmt::Display for End {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(stop) => write!(f, "{stop:?}"),
            Self::Data { address, outcome } => {
                write!(f, "checked data access at {address:#x}: {outcome:?}")
            }
            Self::Budget => f.write_str("Budget"),
        }
    }
}

pub(crate) struct Execution {
    deadline: Instant,
    limit: u64,
    pub completions: u64,
}

impl Execution {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(5),
            limit,
            completions: 0,
        }
    }

    pub(crate) fn until_stop(&mut self, board: &mut Board) -> End {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let Some(blocks) = self.limit.checked_sub(self.completions) else {
                return End::Budget;
            };
            if blocks <= board.statistics.blocks || remaining.is_zero() {
                return End::Budget;
            }
            board.host.last_native_fault = None;
            let stop = board.run_with_budget(RunBudget {
                blocks,
                host_ticks: Some(
                    ((remaining.as_nanos() * u128::from(CLOCK)) / 1_000_000_000) as u64,
                ),
            });
            let (fault, write) = match (&stop, board.host.last_native_fault) {
                (Stop::Unsupported(req), Some((14, address, write)))
                    if req.pc == board.cpu.pc
                        && address >= UPPER
                        && matches!(
                            &req.kind,
                            RequirementKind::Native(
                                "a native address check failed where no access faults"
                            )
                        ) =>
                {
                    (address, write)
                }
                _ => return End::Engine(stop),
            };
            match complete(board, fault, write) {
                Ok(true) => self.completions += 1,
                Ok(false) => return End::Engine(stop),
                Err((address, outcome)) => return End::Data { address, outcome },
            }
        }
    }
}

impl TableMemory for PosixHost {
    fn read_descriptor(&mut self, physical: u64) -> Option<u64> {
        let mut bytes = [0; 8];
        self.read_ram(physical, &mut bytes)
            .then(|| u64::from_le_bytes(bytes))
    }

    fn update_descriptor(&mut self, physical: u64, old: u64, new: u64) -> Option<bool> {
        if self.read_descriptor(physical)? != old {
            return Some(false);
        }
        self.write_ram(physical, &new.to_le_bytes()).then_some(true)
    }
}

fn read(cpu: &Cpu, register: Register) -> u64 {
    match register {
        Register::X(i) => cpu.state.x[usize::from(i)],
        Register::Sp => cpu.state.sp,
        Register::Zero => 0,
    }
}

fn write(cpu: &mut Cpu, register: Register, value: u64) {
    match register {
        Register::X(i) => cpu.state.x[usize::from(i)] = value,
        Register::Sp => cpu.state.sp = value,
        Register::Zero => {}
    }
}

fn complete(board: &mut Board, fault: u64, failed_write: bool) -> Result<bool, (u64, Outcome)> {
    let pc = board.cpu.pc;
    let controls = board.cpu.controls(board.cpu.regime());
    if board.cpu.pstate.el != 1
        || controls.sctlr & 1 == 0
        || controls.sctlr & (1 << 25) != 0
        || board.cpu.pstate.ss
        || board.cpu.pstate.pacm
    {
        return Ok(false);
    }
    let mut word = [0; 4];
    if !board.read_virtual(pc, &mut word) {
        return Ok(false);
    }
    let Ok(inst) = Decoder.lift(GuestAddress(pc), u32::from_le_bytes(word)) else {
        return Ok(false);
    };
    let (transfer, bytes, regs, count, base, displacement, mode) = match inst.operation {
        Operation::Memory {
            transfer,
            bytes,
            data,
            base,
            displacement,
            mode,
        } => (
            transfer,
            bytes,
            [data, Register::Zero],
            1,
            base,
            i64::from(displacement),
            mode,
        ),
        Operation::MemoryPair {
            transfer,
            bytes,
            data,
            base,
            displacement,
            mode,
        } => (
            transfer,
            bytes,
            data,
            2,
            base,
            i64::from(displacement),
            mode,
        ),
        Operation::MemoryRegisterOffset(op) => {
            use stela_compiler::aarch64::register_offset::IndexExtend::*;
            let index = read(&board.cpu, op.index);
            let index = match op.extend {
                Uxtw => index as u32 as i64,
                Sxtw => index as u32 as i32 as i64,
                Lsl | Sxtx => index as i64,
            };
            (
                op.transfer,
                op.bytes,
                [op.data, Register::Zero],
                1,
                op.base,
                index.wrapping_shl(u32::from(op.shift)),
                AddressMode::Offset,
            )
        }
        _ => return Ok(false),
    };
    let store = transfer == MemoryTransfer::Store;
    let original = read(&board.cpu, base);
    let updated = original.wrapping_add_signed(displacement);
    let address = if mode == AddressMode::PostIndex {
        original
    } else {
        updated
    };
    if address != fault
        || store != failed_write
        || !matches!(bytes, 1 | 2 | 4 | 8)
        || (mode != AddressMode::Offset && regs[..count].contains(&base))
        || (base == Register::Sp && controls.sctlr & (1 << 3) != 0 && !original.is_multiple_of(16))
        || (!store && count == 2 && regs[0] == regs[1])
    {
        return Ok(false);
    }
    let size = u64::from(bytes);
    let mut physical = [0; 2];
    for (i, pa) in physical[..count].iter_mut().enumerate() {
        let Some(va) = address.checked_add(i as u64 * size) else {
            return Ok(false);
        };
        if va % PAGE + size > PAGE {
            return Ok(false);
        }
        let outcome = mmu::translate_checked(
            &controls,
            va,
            if store { Access::Write } else { Access::Read },
            board.cpu.requester(),
            Shape {
                kind: Kind::Plain,
                bytes: size,
                pair: false,
            },
            &mut board.host,
        );
        match outcome {
            Outcome::Mapped(t)
                if t.memory == MemoryType::Normal
                    && t.attributes != mmu::attributes::TAGGED
                    && board.host.contains(t.physical, usize::from(bytes)) =>
            {
                *pa = t.physical
            }
            Outcome::Mapped(_) => return Ok(false),
            _ => return Err((va, outcome)),
        }
    }

    for (&pa, &reg) in physical[..count].iter().zip(&regs) {
        let n = usize::from(bytes);
        match transfer {
            MemoryTransfer::Store => {
                let value = read(&board.cpu, reg).to_le_bytes();
                assert!(board.host.write_ram(pa, &value[..n]));
            }
            MemoryTransfer::Load { signed, width } => {
                let mut raw = [0; 8];
                assert!(board.host.read_ram(pa, &mut raw[..n]));
                if signed && raw[n - 1] & 0x80 != 0 {
                    raw[n..].fill(0xff);
                }
                let value = u64::from_le_bytes(raw);
                write(
                    &mut board.cpu,
                    reg,
                    if width == Width::W32 {
                        u64::from(value as u32)
                    } else {
                        value
                    },
                );
            }
        }
    }
    if mode != AddressMode::Offset {
        write(&mut board.cpu, base, updated);
    }
    board.cpu.pc = pc.wrapping_add(4);
    board.cpu.pstate.btype = 0;
    board.cpu.retired += 1;
    Ok(true)
}
