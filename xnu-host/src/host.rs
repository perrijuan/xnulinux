use std::{io, os::fd::OwnedFd, ptr, slice, time::Instant};

use anyhow::Result;
use stela_compiler::{GuestState, TargetCpu, x86_64::pinned};
use stela_engine::{
    execution::reference::NativeRunner,
    machine::{
        Event, FaultCause, Host, InstallError, NativeCode, NativeExit, Regime,
        mmu::{self, Access, Outcome},
    },
};

use crate::disk::Disk;

pub(crate) const CLOCK: u64 = 24_000_000;
const MAX_CODE_BYTES: usize = 8 * 1024 * 1024;
const CODE_ALIGN: usize = 8;
const HOST_PAGE_BYTES: usize = 4096;

pub(crate) fn native_target() -> TargetCpu {
    let host = TargetCpu::detect();
    let mut target = if host.supports(TargetCpu::Sse41) {
        TargetCpu::Sse41
    } else {
        TargetCpu::Baseline
    };
    if host.supports(TargetCpu::Cx16) {
        target = target.with_cx16();
    }
    if host.supports(TargetCpu::LineAtomic) {
        target = target.with_line_atomic();
    }
    if host.supports(TargetCpu::AtomicLoad16) {
        target = target.with_atomic_load16();
    }
    target
}

struct Mapping {
    base: *mut u8,
    len: usize,
}

impl Mapping {
    fn rw(address: Option<u64>, len: usize) -> io::Result<Self> {
        let (base, flags) = address.map_or((ptr::null_mut(), 0), |address| {
            (address as *mut libc::c_void, libc::MAP_FIXED_NOREPLACE)
        });
        let mapped = unsafe {
            libc::mmap(
                base,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | flags,
                -1,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mapping = Self {
            base: mapped.cast(),
            len,
        };
        if address.is_some() && mapped != base {
            return Err(io::Error::other("kernel ignored MAP_FIXED_NOREPLACE"));
        }
        Ok(mapping)
    }

    fn address(&self) -> u64 {
        self.base as u64
    }

    fn offset(&self, addr: u64, len: usize) -> Option<usize> {
        let offset = usize::try_from(addr.checked_sub(self.address())?).ok()?;
        (offset.checked_add(len)? <= self.len).then_some(offset)
    }

    fn protect_range(&self, start: usize, len: usize, prot: libc::c_int) {
        let result = unsafe { libc::mprotect(self.base.add(start).cast(), len, prot) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    fn executable(code: &[u8]) -> io::Result<Self> {
        let mapping = Self::rw(None, code.len())?;
        mapping.patch(0, code);
        Ok(mapping)
    }

    fn patch(&self, offset: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let start = offset / HOST_PAGE_BYTES * HOST_PAGE_BYTES;
        let len = offset + bytes.len() - start;
        self.protect_range(start, len, libc::PROT_READ | libc::PROT_WRITE);
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.base.add(offset), bytes.len()) };
        self.protect_range(start, len, libc::PROT_READ | libc::PROT_EXEC);
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

pub(crate) struct PosixHost {
    ram: Mapping,
    code: Mapping,
    code_extents: Vec<(usize, usize)>,
    code_bytes: usize,
    thunk: Mapping,
    runner: NativeRunner,
    clock: Instant,
    regime: Option<Regime>,
    pub(crate) disk: Option<Disk>,
    pub(crate) console_input: Option<OwnedFd>,
    pub(crate) native_runs: u64,
    pub(crate) exceptions: u64,
    pub(crate) first_exception: Option<Event>,
    pub(crate) first_native_fault: Option<(u16, u64, bool)>,
    pub(crate) last_native_fault: Option<(u16, u64, bool)>,
}

impl PosixHost {
    pub(crate) fn new(ram_base: u64, ram_bytes: usize) -> Result<Self> {
        let code = Mapping::rw(None, MAX_CODE_BYTES)?;
        code.protect_range(0, MAX_CODE_BYTES, libc::PROT_NONE);
        Ok(Self {
            ram: Mapping::rw(Some(ram_base), ram_bytes)?,
            code,
            code_extents: Vec::new(),
            code_bytes: 0,
            thunk: Mapping::executable(&pinned::entry())?,
            runner: NativeRunner::new(Vec::new())?,
            clock: Instant::now(),
            regime: None,
            disk: None,
            console_input: None,
            native_runs: 0,
            exceptions: 0,
            first_exception: None,
            first_native_fault: None,
            last_native_fault: None,
        })
    }

    pub(crate) fn contains(&self, pa: u64, bytes: usize) -> bool {
        self.ram.offset(pa, bytes).is_some()
    }

    pub(crate) fn set_requester(&mut self, requester: mmu::Requester) {
        if let Some(regime) = &mut self.regime {
            regime.requester = requester;
        }
    }

    fn refresh_ranges(&mut self) {
        let base = self.code.address();
        let ranges = if self.code_bytes == 0 {
            Vec::new()
        } else {
            vec![(base, base + self.code_bytes as u64)]
        };
        self.runner.set_ranges(ranges);
    }

    fn installed_offset(&self, code: NativeCode, len: usize) -> Option<usize> {
        let start = self.code.offset(code.0 as u64, len)?;
        let i = self
            .code_extents
            .partition_point(|&(offset, _)| offset <= start);
        let &(_, end) = self.code_extents.get(i.checked_sub(1)?)?;
        (start < end && start + len <= end).then_some(start)
    }

    fn guest_fault(&mut self, address: u64, write: bool) -> Option<FaultCause> {
        let regime = self.regime?;
        if regime.requester.el != 1
            || regime.controls.regime != mmu::Regime::El10
            || regime.controls.sctlr & 1 == 0
            || regime.controls.stage2
        {
            return None;
        }
        let access = if write { Access::Write } else { Access::Read };
        match mmu::translate(&regime.controls, address, access, regime.requester, self) {
            Outcome::Fault(fault) => Some(FaultCause::Guest(fault)),
            _ => None,
        }
    }
}

impl Host for PosixHost {
    fn read_ram(&mut self, pa: u64, out: &mut [u8]) -> bool {
        let Some(offset) = self.ram.offset(pa, out.len()) else {
            return false;
        };
        let ram = unsafe { slice::from_raw_parts(self.ram.base.add(offset), out.len()) };
        out.copy_from_slice(ram);
        true
    }

    fn write_ram(&mut self, pa: u64, bytes: &[u8]) -> bool {
        let Some(offset) = self.ram.offset(pa, bytes.len()) else {
            return false;
        };
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.ram.base.add(offset), bytes.len()) };
        true
    }

    fn install(&mut self, code: &[u8]) -> Result<NativeCode, InstallError> {
        let start = self.code_bytes.next_multiple_of(CODE_ALIGN);
        let end = start.saturating_add(code.len());
        if code.is_empty() || end > MAX_CODE_BYTES {
            return Err(InstallError::Full);
        }
        self.code.patch(start, code);
        self.code_extents.push((start, end));
        self.code_bytes = end;
        self.refresh_ranges();
        Ok(NativeCode(self.code.address() as usize + start))
    }

    fn patch(&mut self, code: NativeCode, bytes: &[u8]) {
        let offset = self
            .installed_offset(code, bytes.len())
            .expect("patch outside live native image");
        self.code.patch(offset, bytes);
    }

    fn read_native(&mut self, code: NativeCode, out: &mut [u8]) -> bool {
        if self.installed_offset(code, out.len()).is_none() {
            return false;
        }
        out.copy_from_slice(unsafe { slice::from_raw_parts(code.0 as *const u8, out.len()) });
        true
    }

    fn discard_code(&mut self) {
        if self.code_bytes == 0 {
            return;
        }
        self.code.protect_range(0, self.code_bytes, libc::PROT_NONE);
        self.code_extents.clear();
        self.code_bytes = 0;
        self.refresh_ranges();
    }

    unsafe fn execute(&mut self, code: NativeCode, state: &mut GuestState) -> NativeExit {
        self.native_runs += 1;
        self.last_native_fault = None;
        match unsafe {
            self.runner
                .run_through(self.thunk.address() as usize, code.0, state)
        } {
            Ok(exit) => NativeExit::Exit {
                next_pc: exit.next_pc,
                kind: exit.kind,
            },
            Err(fault) => {
                self.first_native_fault
                    .get_or_insert((fault.trap, fault.address, fault.write));
                self.last_native_fault = Some((fault.trap, fault.address, fault.write));
                let guest = if fault.trap == 14 {
                    self.guest_fault(fault.address, fault.write)
                } else {
                    None
                };
                let cause = guest
                    .or_else(|| fault.check_cause())
                    .unwrap_or(FaultCause::NonCanonical);
                NativeExit::Fault(
                    fault.native(fault.rip.wrapping_sub(code.0 as u64) as usize, cause),
                )
            }
        }
    }

    fn set_regime(&mut self, regime: &Regime) {
        self.regime = Some(*regime);
    }

    fn invalidate_translations(&mut self) {}
    fn counter(&mut self) -> u64 {
        (self.clock.elapsed().as_nanos() * u128::from(CLOCK) / 1_000_000_000) as u64
    }
    fn arm_timer(&mut self, _: Option<u64>) {}
    fn wait_for_interrupt(&mut self) {}
    fn host_work_due(&mut self) -> bool {
        true
    }

    fn report(&mut self, event: &Event) {
        if matches!(event, Event::Exception { .. }) {
            self.exceptions += 1;
            self.first_exception.get_or_insert(*event);
        }
    }
}

#[cfg(test)]
#[test]
fn code_arena_checks_live_extents_and_patches_across_pages() -> Result<()> {
    let mut host = PosixHost::new(0x8_2000_0000, HOST_PAGE_BYTES)?;
    let first = host.install(&vec![0x90; HOST_PAGE_BYTES + 1]).unwrap();
    let second = host.install(&[0xc3]).unwrap();
    assert_eq!(second.0 - first.0, HOST_PAGE_BYTES + CODE_ALIGN);
    let across = NativeCode(first.0 + HOST_PAGE_BYTES - 1);
    host.patch(across, &[0x66, 0x90]);
    let mut word = [0; 2];
    assert!(host.read_native(across, &mut word));
    assert_eq!(word, [0x66, 0x90]);
    assert!(!host.read_native(NativeCode(across.0 + 1), &mut word));
    assert!(!host.read_native(NativeCode(second.0 - 1), &mut word[..1]));
    assert!(host.read_native(second, &mut word[..1]));
    assert_eq!(word[0], 0xc3);
    host.discard_code();
    assert!(!host.read_native(first, &mut word));
    assert_eq!(host.install(&[0xc3]).unwrap(), first);
    assert!(!host.read_native(second, &mut word[..1]));
    Ok(())
}
