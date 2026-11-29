use std::{io, ptr, slice, time::Instant};

use anyhow::Result;
use stela_compiler::{GuestState, TargetCpu, x86_64::pinned};
use stela_engine::{
    execution::reference::NativeRunner,
    machine::{Event, FaultCause, Host, InstallError, NativeCode, NativeExit, Regime},
};

pub(crate) const CLOCK: u64 = 24_000_000;
const MAX_CODE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn native_target() -> TargetCpu {
    let host = TargetCpu::detect();
    let mut target = TargetCpu::Baseline;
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

    fn protect(&self, extra: libc::c_int) {
        let result = unsafe { libc::mprotect(self.base.cast(), self.len, libc::PROT_READ | extra) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    fn executable(code: &[u8]) -> io::Result<Self> {
        let mapping = Self::rw(None, code.len())?;
        mapping.patch(0, code);
        Ok(mapping)
    }

    fn patch(&self, offset: usize, bytes: &[u8]) {
        self.protect(libc::PROT_WRITE);
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.base.add(offset), bytes.len()) };
        self.protect(libc::PROT_EXEC);
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

pub(crate) struct PosixHost {
    ram: Mapping,
    code: Vec<Mapping>,
    code_bytes: usize,
    thunk: Mapping,
    runner: NativeRunner,
    clock: Instant,
    pub(crate) native_runs: u64,
    pub(crate) exceptions: u64,
    pub(crate) first_exception: Option<Event>,
    pub(crate) first_native_fault: Option<(u16, u64, bool)>,
    pub(crate) last_native_fault: Option<(u16, u64, bool)>,
}

impl PosixHost {
    pub(crate) fn new(ram_base: u64, ram_bytes: usize) -> Result<Self> {
        Ok(Self {
            ram: Mapping::rw(Some(ram_base), ram_bytes)?,
            code: Vec::new(),
            code_bytes: 0,
            thunk: Mapping::executable(&pinned::entry())?,
            runner: NativeRunner::new(Vec::new())?,
            clock: Instant::now(),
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

    fn refresh_ranges(&mut self) {
        self.runner.set_ranges(
            self.code
                .iter()
                .map(|m| (m.address(), m.address() + m.len as u64))
                .collect(),
        );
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
        if self.code_bytes.saturating_add(code.len()) > MAX_CODE_BYTES {
            return Err(InstallError::Full);
        }
        let mapping = Mapping::executable(code).map_err(|_| InstallError::Full)?;
        let entry = NativeCode(mapping.address() as usize);
        self.code.push(mapping);
        self.code_bytes += code.len();
        self.refresh_ranges();
        Ok(entry)
    }

    fn patch(&mut self, code: NativeCode, bytes: &[u8]) {
        let (mapping, offset) = self
            .code
            .iter()
            .find_map(|mapping| {
                mapping
                    .offset(code.0 as u64, bytes.len())
                    .map(|offset| (mapping, offset))
            })
            .expect("patch outside live native image");
        mapping.patch(offset, bytes);
    }

    fn read_native(&mut self, code: NativeCode, out: &mut [u8]) -> bool {
        if !self
            .code
            .iter()
            .any(|m| m.offset(code.0 as u64, out.len()).is_some())
        {
            return false;
        }
        out.copy_from_slice(unsafe { slice::from_raw_parts(code.0 as *const u8, out.len()) });
        true
    }

    fn discard_code(&mut self) {
        self.code.clear();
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
                let cause = fault.check_cause().unwrap_or(FaultCause::NonCanonical);
                NativeExit::Fault(
                    fault.native(fault.rip.wrapping_sub(code.0 as u64) as usize, cause),
                )
            }
        }
    }

    fn set_regime(&mut self, _: &Regime) {}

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
