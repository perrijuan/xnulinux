use anyhow::{Context, Result, bail, ensure};

use crate::serial::Board;

const HALT: u64 = 992;
const KPRINTF: u64 = 998;
const MAX_LINE: usize = 4096;
const PAGE: u64 = 4096;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Call {
    Kprintf { line: Vec<u8>, return_pc: u64 },
    Halt { restart: bool },
}

pub(crate) fn dispatch(board: &mut Board, hook: u64) -> Result<Call> {
    ensure!(
        board.cpu.pc == hook && board.cpu.pstate.el == 1,
        "not an EL1 hook exit"
    );
    let [id, arg, ..] = board.cpu.state.x;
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
        KPRINTF => {
            let line = read_line(board, arg)?;
            board.cpu.state.x[0] = 0;
            board.cpu.pc = lr;
            board.cpu.pstate.btype = 0;
            Ok(Call::Kprintf {
                line,
                return_pc: lr,
            })
        }
        HALT => {
            ensure!(arg <= 1, "invalid HALT restart flag: {arg}");
            Ok(Call::Halt { restart: arg == 1 })
        }
        _ => bail!("unsupported Linux64 call {id}"),
    }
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
