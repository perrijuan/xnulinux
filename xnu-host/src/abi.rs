use std::{
    fs::File,
    io::Read,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use stela_engine::machine::{
    Host,
    mmu::{self, Access, MemoryType, Outcome, alignment::MemoryCheck},
};

use crate::{disk::MAX_TRANSFER, serial::Board};

const KERNEL_TABLES: u64 = 210;
const IDLE: u64 = 810;
const PREEMPTED: u64 = 811;
const WALLCLOCK: u64 = 812;
const DISK_RW: u64 = 820;
const DISK_SIZE: u64 = 821;
const RANDOM: u64 = 822;
const IPI: u64 = 841;
const HALT: u64 = 992;
const CONSOLE_READ: u64 = 993;
const RAMDISK_SIZE: u64 = 995;
const CONSOLE_WRITE: u64 = 996;
const ASSERT: u64 = 997;
const KPRINTF: u64 = 998;
const PANIC: u64 = 999;
const USER_ENTER: u64 = 9100;
const MAX_LINE: usize = 4096;
const MAX_WRITE: usize = 64 * 1024;
const PAGE: u64 = 4096;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Call {
    Returned,
    Idle(Duration),
    Kprintf { line: Vec<u8>, return_pc: u64 },
    ConsoleWrite(Vec<u8>),
    Assert(Vec<u8>),
    Panic { line: Vec<u8>, caller: u64 },
    UserEnter(u64),
    Halt { restart: bool },
}

pub(crate) fn dispatch(board: &mut Board, hook: u64) -> Result<Call> {
    ensure!(
        board.cpu.pc == hook && board.cpu.pstate.el == 1,
        "not an EL1 hook exit"
    );
    let [id, arg, arg2, ..] = board.cpu.state.x;
    let lr = board.cpu.state.x[30];
    let caller = lr.checked_sub(4).context("invalid BLR return address")?;
    let mut bytes = [0; 4];
    ensure!(
        lr.is_multiple_of(4)
            && board.read_virtual(caller, &mut bytes)
            && u32::from_le_bytes(bytes) & 0xffff_fc1f == 0xd63f_0000,
        "hook entry without a plain BLR caller"
    );
    match id {
        KERNEL_TABLES => {
            install_kernel_tables(board, arg)?;
            resume(board, lr);
            Ok(Call::Returned)
        }
        PREEMPTED => {
            thread::yield_now();
            resume(board, lr);
            Ok(Call::Returned)
        }
        IPI => {
            // The only PE is already awake; XNU has set its pending word.
            resume(board, lr);
            Ok(Call::Returned)
        }
        IDLE => {
            let wait = if arg == 0 {
                thread::yield_now();
                Duration::ZERO
            } else {
                let mut pending = [0; 4];
                if arg2 != 0 {
                    read_bytes(board, arg2, &mut pending)?;
                }
                if u32::from_le_bytes(pending) != 0 {
                    Duration::ZERO
                } else {
                    Duration::from_nanos(arg.min(20_000_000))
                }
            };
            resume(board, lr);
            Ok(Call::Idle(wait))
        }
        WALLCLOCK => {
            if arg != 0 {
                let utc = SystemTime::now().duration_since(UNIX_EPOCH)?;
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&utc.as_secs().to_le_bytes());
                bytes[8..].copy_from_slice(&u64::from(utc.subsec_nanos()).to_le_bytes());
                write_bytes(board, arg, &bytes)?;
            }
            resume(board, lr);
            Ok(Call::Returned)
        }
        DISK_SIZE | RAMDISK_SIZE => {
            if arg != 0 {
                let size = if id == DISK_SIZE {
                    board.host.disk.as_ref().map_or(0, |disk| disk.size)
                } else {
                    0
                };
                write_bytes(board, arg, &size.to_le_bytes())?;
            }
            resume(board, lr);
            Ok(Call::Returned)
        }
        DISK_RW => {
            if arg != 0 {
                disk_io(board, arg)?;
            }
            resume(board, lr);
            Ok(Call::Returned)
        }
        CONSOLE_READ => {
            if arg != 0 {
                console_input(board, arg)?;
            }
            resume(board, lr);
            Ok(Call::Returned)
        }
        RANDOM => {
            if arg != 0 && arg2 != 0 {
                let count = usize::try_from(arg2)?;
                ensure!(count <= MAX_WRITE, "RANDOM exceeds {MAX_WRITE} bytes");
                let spans = writable_spans(board, arg, count)?;
                let mut bytes = vec![0; count];
                File::open("/dev/urandom")?.read_exact(&mut bytes)?;
                write_spans(board, spans, &bytes)?;
            }
            resume(board, lr);
            Ok(Call::Returned)
        }
        KPRINTF => {
            let line = read_line(board, arg)?;
            resume(board, lr);
            Ok(Call::Kprintf {
                line,
                return_pc: lr,
            })
        }
        HALT => {
            ensure!(arg <= 1, "invalid HALT restart flag: {arg}");
            Ok(Call::Halt { restart: arg == 1 })
        }
        CONSOLE_WRITE => {
            let count = usize::try_from(arg2)?;
            ensure!(
                count <= MAX_WRITE,
                "CONSOLE_WRITE exceeds {MAX_WRITE} bytes"
            );
            let mut bytes = vec![0; count];
            read_bytes(board, arg, &mut bytes)?;
            resume(board, lr);
            Ok(Call::ConsoleWrite(bytes))
        }
        ASSERT => {
            let mut info = [0; 24];
            read_bytes(board, arg, &mut info)?;
            let file = read_line(board, u64::from_le_bytes(info[..8].try_into().unwrap()))?;
            let line = i64::from_le_bytes(info[8..16].try_into().unwrap());
            let expr = read_line(board, u64::from_le_bytes(info[16..].try_into().unwrap()))?;
            let message = format!(
                "{}:{line}: {}",
                String::from_utf8_lossy(&file),
                String::from_utf8_lossy(&expr)
            );
            resume(board, lr);
            Ok(Call::Assert(message.into_bytes()))
        }
        PANIC => Ok(Call::Panic {
            line: read_line(board, arg)?,
            caller: arg2,
        }),
        USER_ENTER => {
            resume(board, lr);
            Ok(Call::UserEnter(arg))
        }
        _ => bail!("unsupported Linux64 call {id}"),
    }
}

fn resume(board: &mut Board, lr: u64) {
    board.cpu.state.x[0] = 0;
    board.cpu.pc = lr;
    board.cpu.pstate.btype = 0;
}

fn console_input(board: &mut Board, request: u64) -> Result<()> {
    let mut args = [0; 16];
    read_bytes(board, request, &mut args)?;
    let buffer = u64::from_le_bytes(args[..8].try_into().unwrap());
    let len = u64::from_le_bytes(args[8..].try_into().unwrap()).min(MAX_WRITE as u64) as usize;
    let result = writable_spans(
        board,
        request
            .checked_add(16)
            .context("console result address overflow")?,
        8,
    )?;
    let mut count = 0;
    if len != 0 && buffer != 0 && board.host.console_input.is_some() {
        let spans = writable_spans(board, buffer, len)?;
        let mut bytes = vec![0; len];
        count = read_available(
            board.host.console_input.as_ref().unwrap().as_fd(),
            &mut bytes,
        );
        write_spans(board, spans, &bytes[..count])?;
    }
    write_spans(board, result, &(count as i64).to_le_bytes())
}

fn read_available(fd: BorrowedFd<'_>, bytes: &mut [u8]) -> usize {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // A zero timeout leaves a console poll non-blocking when there is no input.
    if unsafe { libc::poll(&mut poll, 1, 0) } <= 0 || poll.revents & libc::POLLIN == 0 {
        return 0;
    }
    let count = unsafe { libc::read(poll.fd, bytes.as_mut_ptr().cast(), bytes.len()) };
    count.max(0) as usize
}

fn disk_io(board: &mut Board, request: u64) -> Result<()> {
    let mut args = [0; 32];
    read_bytes(board, request, &mut args)?;
    let field = |offset| u64::from_le_bytes(args[offset..offset + 8].try_into().unwrap());
    let (write, offset, len, buffer) = (field(0), field(8), field(16), field(24));
    let result = writable_spans(
        board,
        request
            .checked_add(32)
            .context("disk result address overflow")?,
        8,
    )?;
    let moved = transfer_disk(board, write, offset, len, buffer)
        .map_or_else(|errno| -i64::from(errno), |count| count as i64);
    write_spans(board, result, &moved.to_le_bytes())
}

fn transfer_disk(
    board: &mut Board,
    write: u64,
    offset: u64,
    len: u64,
    buffer: u64,
) -> std::result::Result<usize, i32> {
    let disk = board.host.disk.as_ref().ok_or(libc::ENXIO)?;
    if write > 1 || len > MAX_TRANSFER || offset > i64::MAX as u64 {
        return Err(libc::EINVAL);
    }
    if write != 0 && !disk.writable {
        return Err(libc::EROFS);
    }
    if len == 0 {
        return Ok(0);
    }
    if buffer == 0 {
        return Err(libc::EFAULT);
    }
    let host_errno = |err: std::io::Error| err.raw_os_error().unwrap_or(libc::EIO);
    if write == 0 {
        let len = len.min(disk.size.saturating_sub(offset)) as usize;
        let spans = writable_spans(board, buffer, len).map_err(|_| libc::EFAULT)?;
        let mut bytes = vec![0; len];
        let count = board
            .host
            .disk
            .as_ref()
            .unwrap()
            .read(offset, &mut bytes)
            .map_err(host_errno)?;
        write_spans(board, spans, &bytes[..count]).map_err(|_| libc::EFAULT)?;
        Ok(count)
    } else {
        let mut bytes = vec![0; len as usize];
        read_bytes(board, buffer, &mut bytes).map_err(|_| libc::EFAULT)?;
        board
            .host
            .disk
            .as_ref()
            .unwrap()
            .write(offset, &bytes)
            .map_err(host_errno)
    }
}

fn install_kernel_tables(board: &mut Board, source: u64) -> Result<()> {
    const FIRST: usize = 384;
    const END: usize = 496;
    const TABLE_ADDRESS: u64 = 0x0000_ffff_ffff_f000;
    let controls = board.cpu.controls(board.cpu.regime());
    ensure!(
        controls.regime == mmu::Regime::El10
            && !controls.stage2
            && controls.sctlr & 1 != 0
            && (controls.tcr >> 16) & 63 == 25
            && (controls.tcr >> 30) & 3 == 2,
        "KERNEL_TABLES requires a 39-bit, 4 KiB TTBR1 with no stage 2"
    );
    ensure!(
        source.is_multiple_of(PAGE),
        "unaligned KERNEL_TABLES source"
    );
    let root = controls.ttbr1 & TABLE_ADDRESS;
    let mut new = [0; PAGE as usize];
    read_bytes(board, source, &mut new)?;
    let mut active = [0; PAGE as usize];
    ensure!(
        board.host.read_ram(root, &mut active),
        "TTBR1 root outside RAM"
    );
    for i in FIRST..END {
        let range = i * 8..(i + 1) * 8;
        let descriptor = u64::from_le_bytes(new[range.clone()].try_into().unwrap());
        if descriptor & 1 != 0 {
            ensure!(
                descriptor & 3 == 3
                    && board
                        .host
                        .contains(descriptor & TABLE_ADDRESS, PAGE as usize),
                "invalid KERNEL_TABLES descriptor in slot {i}"
            );
            active[range.clone()].copy_from_slice(&new[range]);
        }
    }
    ensure!(
        board.host.write_ram(root, &active),
        "TTBR1 root write outside RAM"
    );
    board.fetch_permissions_changed();
    board.host.invalidate_translations();
    Ok(())
}

fn writable_spans(board: &mut Board, mut va: u64, mut left: usize) -> Result<Vec<(u64, usize)>> {
    let controls = board.cpu.controls(board.cpu.regime());
    let requester = board.cpu.requester();
    let mut spans = Vec::new();
    while left != 0 {
        let len = left.min((PAGE - va % PAGE) as usize);
        let outcome = mmu::translate_checked_part(
            &controls,
            va,
            Access::Write,
            requester,
            MemoryCheck::aligned(),
            &mut board.host,
        );
        let Outcome::Mapped(t) = outcome else {
            bail!("unwritable guest buffer at {va:#x}: {outcome:?}");
        };
        ensure!(
            t.memory == MemoryType::Normal
                && t.attributes != mmu::attributes::TAGGED
                && board.host.contains(t.physical, len),
            "guest buffer at {va:#x} is not normal RAM"
        );
        spans.push((t.physical, len));
        left -= len;
        if left != 0 {
            va = va
                .checked_add(len as u64)
                .context("guest buffer crosses the address limit")?;
        }
    }
    Ok(spans)
}

fn write_bytes(board: &mut Board, va: u64, bytes: &[u8]) -> Result<()> {
    let spans = writable_spans(board, va, bytes.len())?;
    write_spans(board, spans, bytes)
}

fn write_spans(board: &mut Board, spans: Vec<(u64, usize)>, mut bytes: &[u8]) -> Result<()> {
    for (pa, len) in spans {
        let len = len.min(bytes.len());
        if len == 0 {
            break;
        }
        ensure!(
            board.host.write_ram(pa, &bytes[..len]),
            "guest buffer write outside RAM"
        );
        bytes = &bytes[len..];
    }
    ensure!(bytes.is_empty(), "guest buffer shorter than write");
    Ok(())
}

fn read_bytes(board: &mut Board, mut va: u64, mut out: &mut [u8]) -> Result<()> {
    while !out.is_empty() {
        ensure!(va != 0, "null guest buffer");
        let count = out.len().min((PAGE - va % PAGE) as usize);
        ensure!(
            board.read_virtual(va, &mut out[..count]),
            "unreadable guest buffer at {va:#x}"
        );
        out = &mut out[count..];
        if !out.is_empty() {
            va = va
                .checked_add(count as u64)
                .context("guest buffer crosses the address limit")?;
        }
    }
    Ok(())
}

fn read_line(board: &mut Board, mut va: u64) -> Result<Vec<u8>> {
    ensure!(va != 0, "null KPRINTF string");
    let mut line = Vec::new();
    let mut page = [0; PAGE as usize];
    while line.len() < MAX_LINE {
        let count = ((PAGE - va % PAGE) as usize).min(MAX_LINE - line.len());
        ensure!(
            board.read_virtual(va, &mut page[..count]),
            "unreadable KPRINTF string at {va:#x}"
        );
        if let Some(end) = page[..count].iter().position(|&b| b == 0) {
            line.extend_from_slice(&page[..end]);
            return Ok(line);
        }
        line.extend_from_slice(&page[..count]);
        va = va
            .checked_add(count as u64)
            .context("KPRINTF string crosses the address limit")?;
    }
    bail!("KPRINTF string has no NUL in {MAX_LINE} bytes")
}
