use stela_compiler::TargetCpu;
use stela_contracts::{Chip, identity::Identity};
use stela_engine::machine::{
    Cpu, CpuProfile, Host, Machine, NoDevices, Stop, exception::Pstate, system::Register,
};

use crate::{
    abi::{Call, dispatch},
    host::{CLOCK, PosixHost},
    serial::{Board, End, Execution},
};

const VA: u64 = 0xffff_fff0_1000_0000;
const HOOK: u64 = VA + 0x100;
const VBAR: u64 = VA + 0x800;
const DATA: u64 = VA + 0x1000;
const RAM: u64 = 0x8_1000_0000;
const CODE_PA: u64 = RAM + 0x3000;
const DATA_PA: u64 = RAM + 0x5000;
const AF: u64 = 1 << 10;
const RO: u64 = 1 << 7;
const XN: u64 = (1 << 53) | (1 << 54);
const KPRINTF_RETURN: u64 = VA + 6 * 4;

#[cfg(test)]
static TEST_RAM: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture(readonly: bool) -> Board {
    let mut host = PosixHost::new(RAM, 2 * 1024 * 1024).unwrap();
    let mut table = |base: u64, index: u64, entry: u64| {
        assert!(host.write_ram(base + 8 * index, &entry.to_le_bytes()));
    };
    table(RAM, (VA >> 30) & 511, (RAM + 0x1000) | 3);
    table(RAM + 0x1000, (VA >> 21) & 511, (RAM + 0x2000) | 3);
    table(RAM + 0x2000, (VA >> 12) & 511, CODE_PA | AF | RO | 3);
    table(
        RAM + 0x2000,
        (DATA >> 12) & 511,
        DATA_PA | AF | XN | if readonly { RO | 3 } else { 3 },
    );

    let words = [
        0xf940_0049u32, // ldr x9, [x2]
        0x9100_0529,    // add x9, x9, #1
        0xf900_0049,    // str x9, [x2]
        0xd280_7cc0,    // mov x0, #998
        0x9100_2041,    // add x1, x2, #8
        0xd63f_0200,    // blr x16
        0xb500_0080,    // cbnz x0, failure
        0xd280_7c00,    // mov x0, #992
        0xd280_0001,    // mov x1, #0
        0xd63f_0200,    // blr x16
        0x1400_0000,    // failure: b failure
    ];
    let code: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert!(host.write_ram(CODE_PA, &code));
    assert!(host.write_ram(CODE_PA + (HOOK - VA), &0xd65f_03c0u32.to_le_bytes())); // ret
    assert!(host.write_ram(DATA_PA, &33u64.to_le_bytes()));
    assert!(host.write_ram(DATA_PA + 8, b"xnu-host abi5 smoke\0"));

    let chip = Chip::AppleM2;
    let mut cpu = Cpu::of(chip, VA, Pstate::reset(1));
    cpu.state.x[2] = DATA;
    cpu.state.x[16] = HOOK;
    let sctlr = cpu.read(Register::SCTLR_EL1) | 1;
    for (register, value) in [
        (Register::SCTLR_EL1, sctlr),
        (Register::TTBR1_EL1, RAM),
        (Register::TCR_EL1, 25 | (25 << 16) | (2 << 30) | (2 << 32)),
        (Register::MAIR_EL1, 0xff),
        (Register::VBAR_EL1, VBAR),
    ] {
        cpu.registers.set_raw(register, 0, value);
    }
    let profile = CpuProfile {
        name: "Linux64 ABI 5 smoke",
        chip,
        counter_frequency: CLOCK,
        fixed: vec![],
        processors: vec![Identity {
            midr: 0x611f_0320,
            mpidr: 0x8000_0000,
            clock: None,
            caches: None,
        }],
    };
    let mut board = Machine::new(cpu, host, NoDevices, profile, TargetCpu::Baseline);
    board.set_breakpoints(&[HOOK, VBAR + 0x200]);
    board
}

fn cell(board: &mut Board) -> u64 {
    let mut bytes = [0; 8];
    assert!(board.read_physical(DATA_PA, &mut bytes));
    u64::from_le_bytes(bytes)
}

pub fn run() {
    let mut board = fixture(false);
    let mut run = Execution::new(100);
    match run.until_stop(&mut board) {
        End::Engine(Stop::Breakpoint(HOOK)) => {}
        stop => panic!(
            "before KPRINTF: {stop:?}, pc={:#x}, first exception={:?}",
            board.cpu.pc, board.host.first_exception
        ),
    }
    assert_eq!(cell(&mut board), 34);
    assert_eq!(board.cpu.state.x[9], 34);
    assert_eq!(run.completions, 2);
    println!("EL1 high-VA read/write OK");
    let Call::Kprintf { line, return_pc } = dispatch(&mut board, HOOK).unwrap() else {
        panic!("expected KPRINTF")
    };
    assert_eq!(line, b"xnu-host abi5 smoke");
    assert_eq!(return_pc, KPRINTF_RETURN);
    assert_eq!(board.cpu.pc, KPRINTF_RETURN);
    assert_eq!(board.cpu.state.x[0], 0);
    println!("KPRINTF: {}", String::from_utf8(line).unwrap());
    let stop = run.until_stop(&mut board);
    assert!(
        matches!(stop, End::Engine(Stop::Breakpoint(HOOK))),
        "{stop:?}"
    );
    assert_eq!(board.cpu.state.x[30], VA + 10 * 4);
    assert_eq!(
        dispatch(&mut board, HOOK).unwrap(),
        Call::Halt { restart: false }
    );
    println!("HALT: 0");
}

#[test]
fn ttbr1_read_write_kprintf_halt() {
    let _ram = TEST_RAM.lock().unwrap();
    run();
}

#[test]
fn ttbr1_store_to_readonly_page_is_refused() {
    use stela_engine::machine::mmu::{FaultKind, Outcome};
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(true);
    let mut run = Execution::new(100);
    let stop = run.until_stop(&mut board);
    assert!(
        matches!(stop, End::Data { address: DATA, outcome: Outcome::Fault(f) } if f.kind == FaultKind::Permission),
        "{stop:?}, pc={:#x}",
        board.cpu.pc
    );
    assert_eq!(board.cpu.pc, VA + 8);
    assert_eq!(run.completions, 1);
    assert_eq!(cell(&mut board), 33);
}
