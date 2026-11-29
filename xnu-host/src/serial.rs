use std::{
    fmt,
    time::{Duration, Instant},
};

use stela_compiler::{
    GuestAddress, Lifter,
    aarch64::{
        AddressMode, Decoder, MemoryTransfer, Operation, Register, Width, atomic, literal,
        non_temporal, ordered, register_offset::IndexExtend, simd,
    },
};
use stela_engine::machine::{
    Cpu, Exception, Host, Machine, NoDevices, RequirementKind, Stop,
    engine::{Event, RunBudget},
    exception::Class,
    mmu::{
        self, Access, MemoryType, Outcome, TableMemory,
        alignment::{Kind, MemoryCheck, Shape},
    },
};

use crate::host::{CLOCK, PosixHost};

pub(crate) type Board = Machine<PosixHost, NoDevices>;
const PAGE: u64 = 4096;
const HOT_SLOTS: usize = 1024;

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
    pub fetch_aborts: u64,
    hot: [u64; HOT_SLOTS],
    pub batched: u64,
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
            fetch_aborts: 0,
            hot: [0; HOT_SLOTS],
            batched: 0,
        }
    }

    pub(crate) fn idle_for(&self, requested: Duration) {
        let wait = requested.min(self.deadline.saturating_duration_since(Instant::now()));
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }

    #[cfg(test)]
    pub(crate) fn until_stop(&mut self, board: &mut Board) -> End {
        self.until_stop_with(board, |_| false, |_| Ok(())).unwrap()
    }

    pub(crate) fn until_stop_with(
        &mut self,
        board: &mut Board,
        may_batch: impl Fn(u64) -> bool,
        mut progress: impl FnMut(&Board) -> anyhow::Result<()>,
    ) -> anyhow::Result<End> {
        let interval = Duration::from_secs(1);
        let mut next = Instant::now() + interval;
        let mut after_native_fault = false;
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
            let pc = board.cpu.pc;
            let pstate = board.cpu.pstate;
            if after_native_fault
                && self.hot[(pc as usize / 4) % HOT_SLOTS] == pc
                && pstate.el == 1
                && pstate.daif == stela_engine::machine::exception::DAIF_ALL
                && pstate.btype == 0
                && !pstate.il
                && !pstate.guarded
                && may_batch(pc)
                && !stela_engine::machine::debug::enabled(&board.cpu)
                && matches!(complete(board, None, &mut false), Ok(true))
            {
                self.completions += 1;
                self.batched += 1;
                continue;
            }
            after_native_fault = false;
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
            let mut batchable = false;
            let pc = board.cpu.pc;
            let completed = complete(board, Some((fault, write)), &mut batchable);
            match completed {
                Ok(true) => {
                    self.completions += 1;
                    after_native_fault = true;
                    if batchable {
                        self.hot[(pc as usize / 4) % HOT_SLOTS] = pc;
                    }
                }
                Ok(false) if take_el0_fetch_abort(board) => self.fetch_aborts += 1,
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

fn indexed_offset(cpu: &Cpu, index: Register, extend: IndexExtend, shift: u8) -> i64 {
    let index = read(cpu, index);
    let extended = match extend {
        IndexExtend::Uxtw => index as u32 as i64,
        IndexExtend::Sxtw => index as u32 as i32 as i64,
        IndexExtend::Lsl | IndexExtend::Sxtx => index as i64,
    };
    extended.wrapping_shl(u32::from(shift))
}

type Completion = Result<bool, (u64, Outcome)>;

fn misaligned_sp(cpu: &Cpu, sctlr: u64, base: Register, address: u64) -> bool {
    let sa = if cpu.pstate.el == 0 { 1 << 4 } else { 1 << 3 };
    base == Register::Sp && sctlr & sa != 0 && !address.is_multiple_of(16)
}

fn serial_address(
    board: &mut Board,
    base: Register,
    fault: u64,
    access: Access,
    shape: Shape,
) -> Result<Option<u64>, (u64, Outcome)> {
    let address = read(&board.cpu, base);
    let controls = board.cpu.controls(board.cpu.regime());
    if address != fault || misaligned_sp(&board.cpu, controls.sctlr, base, address) {
        return Ok(None);
    }
    let requester = board.cpu.requester();
    let physical = match mmu::translate_checked(
        &controls,
        address,
        access,
        requester,
        shape,
        &mut board.host,
    ) {
        Outcome::Mapped(t)
            if t.memory == MemoryType::Normal && t.attributes != mmu::attributes::TAGGED =>
        {
            t.physical
        }
        Outcome::Mapped(_) => return Ok(None),
        outcome => return Err((address, outcome)),
    };
    if shape.bytes > PAGE - address % PAGE || !board.host.contains(physical, shape.bytes as usize) {
        return Ok(None);
    }
    Ok(Some(physical))
}

fn read_elements(cpu: &Cpu, registers: &[Register], bytes: usize) -> u128 {
    let mut raw = [0; 16];
    for (part, &reg) in raw.chunks_exact_mut(bytes).zip(registers) {
        part.copy_from_slice(&read(cpu, reg).to_le_bytes()[..bytes]);
    }
    u128::from_le_bytes(raw)
}

fn write_elements(cpu: &mut Cpu, registers: &[Register], bytes: usize, value: u128) {
    for (part, &reg) in value.to_le_bytes().chunks_exact(bytes).zip(registers) {
        let mut raw = [0; 8];
        raw[..bytes].copy_from_slice(part);
        write(cpu, reg, u64::from_le_bytes(raw));
    }
}

fn rmw(op: atomic::Rmw, old: u128, source: u128, bytes: usize) -> u128 {
    use atomic::Rmw::*;
    let shift = 128 - 8 * bytes;
    let signed = |value: u128| (value << shift) as i128;
    match op {
        Add => old.wrapping_add(source),
        Clear => old & !source,
        Xor => old ^ source,
        Set => old | source,
        SignedMax if signed(old) >= signed(source) => old,
        SignedMin if signed(old) <= signed(source) => old,
        UnsignedMax => old.max(source),
        UnsignedMin => old.min(source),
        SignedMax | SignedMin | Swap => source,
    }
}

fn complete_atomic(board: &mut Board, fault: u64, op: atomic::Operand) -> Completion {
    let (compare, source, rmw_op, count) = match op.kind {
        atomic::Kind::ReadModifyWrite {
            operation,
            source,
            destination,
        } => (
            [destination, Register::Zero],
            [source, Register::Zero],
            Some(operation),
            1,
        ),
        atomic::Kind::CompareExchange { compare, source } => {
            ([compare, Register::Zero], [source, Register::Zero], None, 1)
        }
        atomic::Kind::CompareExchangePair { compare, source } => (compare, source, None, 2),
    };
    let size = usize::from(op.bytes);
    let bytes = size / count;
    let shape = Shape {
        kind: Kind::Atomic,
        bytes: size as u64,
        pair: false,
    };
    let Some(physical) = serial_address(board, op.base, fault, Access::Write, shape)? else {
        return Ok(false);
    };
    let compare = &compare[..count];
    let source = read_elements(&board.cpu, &source[..count], bytes);
    let mut old = [0; 16];
    assert!(board.host.read_ram(physical, &mut old[..size]));
    let old = u128::from_le_bytes(old);
    let stored = if let Some(op) = rmw_op {
        Some(rmw(op, old, source, bytes))
    } else {
        (old == read_elements(&board.cpu, compare, bytes)).then_some(source)
    };
    if let Some(stored) = stored {
        assert!(
            board
                .host
                .write_ram(physical, &stored.to_le_bytes()[..size])
        );
    }
    write_elements(&mut board.cpu, compare, bytes, old);
    Ok(true)
}

fn retire_data(cpu: &mut Cpu) {
    cpu.pc = cpu.pc.wrapping_add(4);
    cpu.pstate.btype = 0;
    cpu.retired += 1;
}

pub(crate) fn fetch_word(board: &mut Board, pc: u64) -> Result<Option<u32>, mmu::Fault> {
    if !pc.is_multiple_of(4) || !board.host.fetch_permitted(pc) {
        return Ok(None);
    }
    let controls = board.cpu.controls(board.cpu.regime());
    let requester = board.cpu.requester();
    let physical = match mmu::translate(&controls, pc, Access::Execute, requester, &mut board.host)
    {
        Outcome::Mapped(translation) => translation.physical,
        Outcome::Fault(fault) => return Err(fault),
        _ => return Ok(None),
    };
    let mut bytes = [0; 4];
    Ok(board
        .host
        .read_ram(physical, &mut bytes)
        .then(|| u32::from_le_bytes(bytes)))
}

fn take_el0_fetch_abort(board: &mut Board) -> bool {
    let pstate = board.cpu.pstate;
    if pstate.el != 0 || pstate.guarded || pstate.ss || pstate.pacm || board.cpu.route() != 1 {
        return false;
    }
    let pc = board.cpu.pc;
    let Err(fault) = fetch_word(board, pc) else {
        return false;
    };
    if fault.kind != mmu::FaultKind::AccessFlag || fault.second_stage.is_some() {
        return false;
    }
    let mut exception = Exception::synchronous(
        Class::InstructionAbortLower,
        fault.instruction_syndrome(),
        pc,
    );
    exception.fault_address = Some(pc);
    board.cpu.take(exception);
    board.host.set_requester(board.cpu.requester());
    board.statistics.exceptions += 1;
    board.host.report(&Event::Exception {
        vector: exception.vector,
        from_el: pstate.el,
        from_guarded: pstate.guarded,
        syndrome: exception.syndrome,
        return_address: pc,
        fault_address: Some(pc),
    });
    true
}

fn complete_structure(
    board: &mut Board,
    fault: u64,
    failed_write: bool,
    op: simd::structure_memory::Operand,
) -> Completion {
    use simd::structure_memory::{Direction, LoadCommit, PostIndex};
    let size = usize::from(op.transferred_bytes());
    let store = op.direction == Direction::Store;
    let base = read(&board.cpu, op.base);
    if store != failed_write
        || fault
            .checked_sub(base)
            .is_none_or(|offset| offset >= size as u64)
    {
        return Ok(false);
    }
    let shape = Shape {
        kind: Kind::Plain,
        bytes: u64::from(op.element_bytes),
        pair: false,
    };
    let access = if store { Access::Write } else { Access::Read };
    let controls = board.cpu.controls(board.cpu.regime());
    if misaligned_sp(&board.cpu, controls.sctlr, op.base, base) {
        return Ok(false);
    }
    let first = size.min((PAGE - base % PAGE) as usize);
    let mut physical = [(0, 0); 2];
    for (span, (offset, length)) in physical.iter_mut().zip([(0, first), (first, size - first)]) {
        if length == 0 {
            break;
        }
        let Some(va) = base.checked_add(offset as u64) else {
            return Ok(false);
        };
        let requester = board.cpu.requester();
        let outcome = if offset == 0 {
            mmu::translate_checked(&controls, va, access, requester, shape, &mut board.host)
        } else {
            let element = va - (offset % usize::from(op.element_bytes)) as u64;
            mmu::translate_checked_part(
                &controls,
                va,
                access,
                requester,
                MemoryCheck::new(shape, element),
                &mut board.host,
            )
        };
        match outcome {
            Outcome::Mapped(t)
                if t.memory == MemoryType::Normal
                    && t.attributes != mmu::attributes::TAGGED
                    && board.host.contains(t.physical, length) =>
            {
                *span = (t.physical, length);
            }
            Outcome::Mapped(_) => return Ok(false),
            _ => return Err((va, outcome)),
        }
    }
    let mut data = [0; 64];
    if !store {
        assert!(board.host.read_ram(physical[0].0, &mut data[..first]));
        if first != size {
            assert!(board.host.read_ram(physical[1].0, &mut data[first..size]));
        }
    }
    let len = usize::from(op.element_bytes);
    for access in op.accesses() {
        let vector_reg = &mut board.cpu.state.v[usize::from(access.vector)];
        let [lo, hi] = *vector_reg;
        let mut vector = (u128::from(lo) | (u128::from(hi) << 64)).to_le_bytes();
        let offset = usize::from(access.byte_offset);
        let element = &mut data[offset..offset + len];
        match access.commit {
            LoadCommit::Lane { index, clear_upper } => {
                let lane = usize::from(index) * len;
                if store {
                    element.copy_from_slice(&vector[lane..lane + len]);
                } else {
                    vector[lane..lane + len].copy_from_slice(element);
                    if clear_upper {
                        vector[8..].fill(0);
                    }
                }
            }
            LoadCommit::Replicate { vector_bytes } => {
                vector.fill(0);
                for lane in vector[..usize::from(vector_bytes)].chunks_exact_mut(len) {
                    lane.copy_from_slice(element);
                }
            }
        }
        if !store {
            let value = u128::from_le_bytes(vector);
            *vector_reg = [value as u64, (value >> 64) as u64];
        }
    }
    if store {
        assert!(board.host.write_ram(physical[0].0, &data[..first]));
        if first != size {
            assert!(board.host.write_ram(physical[1].0, &data[first..size]));
        }
    }
    let displacement = match op.post_index {
        PostIndex::None => return Ok(true),
        PostIndex::TransferredBytes => size as u64,
        PostIndex::Register(index) => read(&board.cpu, Register::X(index)),
    };
    write(&mut board.cpu, op.base, base.wrapping_add(displacement));
    Ok(true)
}

fn complete(
    board: &mut Board,
    native_fault: Option<(u64, bool)>,
    batchable: &mut bool,
) -> Completion {
    let pc = board.cpu.pc;
    let controls = board.cpu.controls(board.cpu.regime());
    let endian = if board.cpu.pstate.el == 0 {
        1 << 24
    } else {
        1 << 25
    };
    if board.cpu.pstate.el > 1
        || controls.regime != mmu::Regime::El10
        || controls.sctlr & 1 == 0
        || controls.sctlr & endian != 0
        || board.cpu.pstate.ss
        || board.cpu.pstate.pacm
    {
        return Ok(false);
    }
    let Ok(Some(word)) = fetch_word(board, pc) else {
        return Ok(false);
    };
    let Ok(inst) = Decoder.lift(GuestAddress(pc), word) else {
        return Ok(false);
    };
    let ordinary = matches!(
        inst.operation,
        Operation::Memory { .. } | Operation::MemoryPair { .. }
    );
    if native_fault.is_none() && (!ordinary || controls.stage2) {
        return Ok(false);
    }
    if let Operation::Atomic(op) = inst.operation {
        let Some((fault, _)) = native_fault else {
            return Ok(false);
        };
        let completed = complete_atomic(board, fault, op)?;
        if completed {
            retire_data(&mut board.cpu);
        }
        return Ok(completed);
    }
    if let Operation::Simd(simd::Operand::StructureMemory(op)) = inst.operation {
        let Some((fault, failed_write)) = native_fault else {
            return Ok(false);
        };
        if !complete_structure(board, fault, failed_write, op)? {
            return Ok(false);
        }
        retire_data(&mut board.cpu);
        return Ok(true);
    }
    let (transfer, bytes, regs, count, base, displacement, mode) = match inst.operation {
        Operation::Literal(op) => {
            let (transfer, bytes, data) = match op.transfer {
                literal::Transfer::Integer {
                    destination,
                    width,
                    signed,
                } => (
                    MemoryTransfer::Load { signed, width },
                    if signed || width == Width::W32 { 4 } else { 8 },
                    Data::Int(destination),
                ),
                literal::Transfer::Simd { destination, bytes } => {
                    (vector_transfer(true), bytes, Data::Vector(destination))
                }
            };
            (
                transfer,
                bytes,
                [data, Data::Int(Register::Zero)],
                1,
                Register::Zero,
                op.address.0 as i64,
                AddressMode::Offset,
            )
        }
        Operation::Ordered(ordered::Operand::Transfer {
            feature: ordered::Feature::Base | ordered::Feature::Rcpc | ordered::Feature::Rcpc2,
            kind,
            bytes,
            data,
            base,
            displacement,
            extension,
        }) => (
            if kind == ordered::Kind::Release {
                MemoryTransfer::Store
            } else {
                MemoryTransfer::Load {
                    signed: matches!(extension, ordered::LoadExtension::Sign(_)),
                    width: match extension {
                        ordered::LoadExtension::Sign(width) => width,
                        ordered::LoadExtension::Zero if bytes == 8 => Width::X64,
                        ordered::LoadExtension::Zero => Width::W32,
                    },
                }
            },
            bytes,
            [Data::Int(data), Data::Int(Register::Zero)],
            1,
            base,
            i64::from(displacement),
            AddressMode::Offset,
        ),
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
        Operation::MemoryRegisterOffset(op) => (
            op.transfer,
            op.bytes,
            [Data::Int(op.data), Data::Int(Register::Zero)],
            1,
            op.base,
            indexed_offset(&board.cpu, op.index, op.extend, op.shift),
            AddressMode::Offset,
        ),
        Operation::MemoryNonTemporal(op) => {
            let (transfer, regs) = match op.data {
                non_temporal::Data::Integer(regs) => {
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
                    (transfer, regs.map(Data::Int))
                }
                non_temporal::Data::Vector(regs) => {
                    (vector_transfer(op.load), regs.map(Data::Vector))
                }
            };
            (
                transfer,
                op.bytes,
                regs,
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
        Operation::Simd(simd::Operand::MemoryRegisterOffset(op)) => (
            vector_transfer(op.load),
            op.bytes,
            [Data::Vector(op.vector), Data::Vector(0)],
            1,
            op.base,
            indexed_offset(&board.cpu, op.index, op.extend, op.shift),
            AddressMode::Offset,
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
    let high = address >= mmu::placement::UPPER_HALF;
    if native_fault.map_or(!high, |(fault, write)| address != fault || store != write)
        || !matches!(bytes, 1 | 2 | 4 | 8 | 16)
        || (mode != AddressMode::Offset && regs[..count].contains(&Data::Int(base)))
        || misaligned_sp(&board.cpu, controls.sctlr, base, original)
        || (!store && count == 2 && regs[0] == regs[1])
    {
        return Ok(false);
    }
    *batchable = ordinary && high;
    let size = u64::from(bytes);
    let split_vector_pair = count == 2 && bytes == 16 && address % 16 == 8;
    let mut physical = [[(0, 0); 2]; 2];
    let shape = Shape {
        kind: if matches!(inst.operation, Operation::Ordered(_)) {
            Kind::Ordered
        } else {
            Kind::Plain
        },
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
    retire_data(&mut board.cpu);
    Ok(true)
}
