use std::{
    fmt,
    time::{Duration, Instant},
};

use stela_compiler::{
    GuestAddress, Lifter,
    aarch64::{AddressMode, Decoder, MemoryTransfer, Operation, Register, Width, simd},
};
use stela_engine::machine::{
    Cpu, Host, Machine, NoDevices, RequirementKind, Stop,
    engine::RunBudget,
    mmu::{
        self, Access, MemoryType, Outcome, TableMemory,
        alignment::{Kind, MemoryCheck, Shape},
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
    #[cfg(test)]
    pub(crate) fn new(limit: u64) -> Self {
        Self::bounded(limit, Duration::from_secs(5))
    }

    pub(crate) fn bounded(limit: u64, timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            limit,
            completions: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn until_stop(&mut self, board: &mut Board) -> End {
        self.until_stop_with(board, |_| Ok(())).unwrap()
    }

    pub(crate) fn until_stop_with(
        &mut self,
        board: &mut Board,
        mut progress: impl FnMut(&Board) -> anyhow::Result<()>,
    ) -> anyhow::Result<End> {
        let interval = Duration::from_secs(1);
        let mut next = Instant::now() + interval;
        loop {
            let now = Instant::now();
            let remaining = self.deadline.saturating_duration_since(now);
            let Some(blocks) = self.limit.checked_sub(self.completions) else {
                return Ok(End::Budget);
            };
            if blocks <= board.statistics.blocks || remaining.is_zero() {
                return Ok(End::Budget);
            }
            if now >= next {
                progress(board)?;
                next = now + interval;
            }
            let slice = remaining.min(next.saturating_duration_since(now));
            board.host.last_native_fault = None;
            let stop = board.run_with_budget(RunBudget {
                blocks,
                host_ticks: Some(
                    (((slice.as_nanos() * u128::from(CLOCK)) / 1_000_000_000) as u64).max(1),
                ),
            });
            if matches!(stop, Stop::Budget) {
                continue;
            }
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
                _ => return Ok(End::Engine(stop)),
            };
            match complete(board, fault, write) {
                Ok(true) => self.completions += 1,
                Ok(false) => return Ok(End::Engine(stop)),
                Err((address, outcome)) => return Ok(End::Data { address, outcome }),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Data {
    Int(Register),
    Vector(u8),
}

fn vector_transfer(load: bool) -> MemoryTransfer {
    if load {
        MemoryTransfer::Load {
            signed: false,
            width: Width::X64,
        }
    } else {
        MemoryTransfer::Store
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
            [Data::Int(data), Data::Int(Register::Zero)],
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
            data.map(Data::Int),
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
                [Data::Int(op.data), Data::Int(Register::Zero)],
                1,
                op.base,
                index.wrapping_shl(u32::from(op.shift)),
                AddressMode::Offset,
            )
        }
        Operation::MemoryNonTemporal(op) => {
            use stela_compiler::aarch64::non_temporal;
            let non_temporal::Data::Integer(regs) = op.data else {
                return Ok(false);
            };
            let transfer = if op.load {
                MemoryTransfer::Load {
                    signed: false,
                    width: if op.bytes == 8 {
                        Width::X64
                    } else {
                        Width::W32
                    },
                }
            } else {
                MemoryTransfer::Store
            };
            (
                transfer,
                op.bytes,
                regs.map(Data::Int),
                2,
                op.base,
                i64::from(op.displacement),
                AddressMode::Offset,
            )
        }
        Operation::Simd(simd::Operand::Memory {
            load,
            bytes,
            vector,
            base,
            displacement,
            mode,
        }) => (
            vector_transfer(load),
            bytes,
            [Data::Vector(vector), Data::Vector(0)],
            1,
            base,
            i64::from(displacement),
            mode,
        ),
        Operation::Simd(simd::Operand::MemoryPair {
            load,
            bytes,
            vectors,
            base,
            displacement,
            mode,
        }) => (
            vector_transfer(load),
            bytes,
            vectors.map(Data::Vector),
            2,
            base,
            i64::from(displacement),
            mode,
        ),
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
        || !matches!(bytes, 1 | 2 | 4 | 8 | 16)
        || (mode != AddressMode::Offset && regs[..count].contains(&Data::Int(base)))
        || (base == Register::Sp && controls.sctlr & (1 << 3) != 0 && !original.is_multiple_of(16))
        || (!store && count == 2 && regs[0] == regs[1])
        || (count == 2 && bytes == 16 && !address.is_multiple_of(8))
    {
        return Ok(false);
    }
    let size = u64::from(bytes);
    let split_vector_pair = count == 2 && bytes == 16 && !address.is_multiple_of(16);
    let mut physical = [[(0, 0); 2]; 2];
    let shape = Shape {
        kind: Kind::Plain,
        bytes: size,
        pair: false,
    };
    let access = if store { Access::Write } else { Access::Read };
    for (i, parts) in physical[..count].iter_mut().enumerate() {
        let Some(va) = address.checked_add(i as u64 * size) else {
            return Ok(false);
        };
        let first = if split_vector_pair {
            8
        } else {
            size.min(PAGE - va % PAGE)
        };
        for (slot, (offset, len)) in parts.iter_mut().zip([(0, first), (first, size - first)]) {
            if len == 0 {
                break;
            }
            let Some(part) = va.checked_add(offset) else {
                return Ok(false);
            };
            let outcome = if split_vector_pair {
                mmu::translate_checked_part(
                    &controls,
                    part,
                    access,
                    board.cpu.requester(),
                    MemoryCheck::aligned(),
                    &mut board.host,
                )
            } else if offset == 0 {
                mmu::translate_checked(
                    &controls,
                    part,
                    access,
                    board.cpu.requester(),
                    shape,
                    &mut board.host,
                )
            } else {
                mmu::translate_checked_part(
                    &controls,
                    part,
                    access,
                    board.cpu.requester(),
                    MemoryCheck::new(shape, va),
                    &mut board.host,
                )
            };
            match outcome {
                Outcome::Mapped(t)
                    if t.memory == MemoryType::Normal
                        && t.attributes != mmu::attributes::TAGGED
                        && board.host.contains(t.physical, len as usize) =>
                {
                    *slot = (t.physical, len as usize)
                }
                Outcome::Mapped(_) => return Ok(false),
                _ => return Err((part, outcome)),
            }
        }
    }

    for (parts, &reg) in physical[..count].iter().zip(&regs) {
        let n = usize::from(bytes);
        match transfer {
            MemoryTransfer::Store => {
                let value = match reg {
                    Data::Int(reg) => u128::from(read(&board.cpu, reg)),
                    Data::Vector(reg) => {
                        let [low, high] = board.cpu.state.v[usize::from(reg)];
                        u128::from(low) | (u128::from(high) << 64)
                    }
                }
                .to_le_bytes();
                let split = parts[0].1;
                assert!(board.host.write_ram(parts[0].0, &value[..split]));
                if split != n {
                    assert!(board.host.write_ram(parts[1].0, &value[split..n]));
                }
            }
            MemoryTransfer::Load { signed, width } => {
                let mut raw = [0; 16];
                let split = parts[0].1;
                assert!(board.host.read_ram(parts[0].0, &mut raw[..split]));
                if split != n {
                    assert!(board.host.read_ram(parts[1].0, &mut raw[split..n]));
                }
                if signed && raw[n - 1] & 0x80 != 0 {
                    raw[n..].fill(0xff);
                }
                let value = u128::from_le_bytes(raw);
                match reg {
                    Data::Int(reg) => write(
                        &mut board.cpu,
                        reg,
                        if width == Width::W32 {
                            u64::from(value as u32)
                        } else {
                            value as u64
                        },
                    ),
                    Data::Vector(reg) => {
                        board.cpu.state.v[usize::from(reg)] = [value as u64, (value >> 64) as u64]
                    }
                }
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
