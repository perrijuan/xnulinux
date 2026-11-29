use stela_contracts::{Chip, identity::Identity};
use stela_engine::machine::{
    Cpu, CpuProfile, Host, Machine, NoDevices, Stop, exception::Pstate, system::Register,
};

use crate::{
    abi::{Call, dispatch},
    console::Console,
    host::{CLOCK, PosixHost, native_target},
    serial::{Board, End, Execution},
};

const VA: u64 = 0xffff_fff0_1000_0000;
const HOOK: u64 = VA + 0x100;
const VBAR: u64 = VA + 0x800;
const DATA: u64 = VA + 0x1000;
const RAM: u64 = 0x8_1000_0000;
const CODE_PA: u64 = RAM + 0x3000;
const DATA_PA: u64 = RAM + 0x5000;
#[cfg(test)]
const NEXT_DATA_PA: u64 = RAM + 0x8000;
const AF: u64 = 1 << 10;
const RO: u64 = 1 << 7;
const XN: u64 = (1 << 53) | (1 << 54);
const KPRINTF_RETURN: u64 = VA + 6 * 4;

#[cfg(test)]
static TEST_RAM: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture(readonly: bool) -> Board {
    fixture_with_ttbr0(readonly, 0)
}

fn fixture_with_ttbr0(readonly: bool, ttbr0: u64) -> Board {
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
        (Register::TTBR0_EL1, ttbr0),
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
    let mut board = Machine::new(cpu, host, NoDevices, profile, native_target());
    board.set_breakpoints(&[HOOK, VBAR + 0x200]);
    board
}

fn cell(board: &mut Board) -> u64 {
    let mut bytes = [0; 8];
    assert!(board.read_physical(DATA_PA, &mut bytes));
    u64::from_le_bytes(bytes)
}

pub fn run(console: &mut Console) -> anyhow::Result<()> {
    let mut board = fixture(false);
    let mut run = Execution::bounded(100, std::time::Duration::from_secs(5));
    console.state("running", Some(&board), None)?;
    match run.until_stop_with(&mut board, |_| false, |_| Ok(()))? {
        End::Engine(Stop::Breakpoint(HOOK)) => {}
        stop => panic!(
            "before KPRINTF: {stop:?}, pc={:#x}, first exception={:?}",
            board.cpu.pc, board.host.first_exception
        ),
    }
    assert_eq!(cell(&mut board), 34);
    assert_eq!(board.cpu.state.x[9], 34);
    assert_eq!(run.completions, 2);
    console.host_line("EL1 high-VA read/write OK")?;
    let Call::Kprintf { line, return_pc } = dispatch(&mut board, HOOK).unwrap() else {
        panic!("expected KPRINTF")
    };
    assert_eq!(line, b"xnu-host abi5 smoke");
    assert_eq!(return_pc, KPRINTF_RETURN);
    assert_eq!(board.cpu.pc, KPRINTF_RETURN);
    assert_eq!(board.cpu.state.x[0], 0);
    console.call(Call::Kprintf { line, return_pc })?;
    let stop = run.until_stop_with(&mut board, |_| false, |_| Ok(()))?;
    assert!(
        matches!(stop, End::Engine(Stop::Breakpoint(HOOK))),
        "{stop:?}"
    );
    assert_eq!(board.cpu.state.x[30], VA + 10 * 4);
    let call = dispatch(&mut board, HOOK).unwrap();
    assert_eq!(call, Call::Halt { restart: false });
    let reason = console.call(call)?.unwrap();
    console.stop(&board, &reason)
}

#[test]
fn ttbr1_read_write_kprintf_halt() {
    let _ram = TEST_RAM.lock().unwrap();
    let dir = std::env::temp_dir().join(format!("xnu-host-smoke-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("console.log");
    run(&mut Console::open(Some(path.clone()), "--synthetic").unwrap()).unwrap();
    let log = std::fs::read_to_string(path).unwrap();
    assert!(log.contains("KPRINTF: xnu-host abi5 smoke\nHALT: 0\nSTOP "));
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("xnu-host-state.json")).unwrap()).unwrap();
    assert_eq!(state["phase"], "stopped");
    assert_eq!(state["last_console_line"], "KPRINTF: xnu-host abi5 smoke");
    assert_eq!(state["stop_reason"], "HALT: 0");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ttbr1_store_to_readonly_page_is_refused() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(true);
    let mut run = Execution::new(100);
    let stop = run.until_stop(&mut board);
    assert!(
        matches!(stop, End::Engine(Stop::Breakpoint(pc)) if pc == VBAR + 0x200),
        "{stop:?}, pc={:#x}",
        board.cpu.pc
    );
    assert_eq!(board.cpu.read(Register::ELR_EL1), VA + 8);
    assert_eq!(board.cpu.read(Register::FAR_EL1), DATA);
    assert_eq!(board.cpu.read(Register::ESR_EL1), 0x9600_004f);
    assert_eq!(run.completions, 1);
    assert_eq!(cell(&mut board), 33);

    let descriptor = RAM + 0x2000 + ((DATA >> 12) & 511) * 8;
    assert!(
        board
            .host
            .write_ram(descriptor, &(DATA_PA | AF | XN | 3).to_le_bytes())
    );
    assert!(
        board
            .host
            .write_ram(CODE_PA + VBAR - VA + 0x200, &0xd69f_03e0u32.to_le_bytes())
    );
    board.set_breakpoints(&[VA + 12]);
    let stop = run.until_stop(&mut board);
    assert!(
        matches!(stop, End::Engine(Stop::Breakpoint(pc)) if pc == VA + 12),
        "{stop:?}"
    );
    assert_eq!(run.completions, 2);
    assert_eq!(cell(&mut board), 34);
}

#[test]
fn ttbr1_guest_fault_handler_can_retry_a_store() {
    use crate::kernel::{prepare_fault, retry_fault};

    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(true);
    let mut run = Execution::new(100);
    let handler = VA + 0x200;
    let return_pc = VA + 0x300;
    let old_pstate = board.cpu.pstate;
    board.cpu.state.sp = DATA + 0x800;
    board.cpu.state.nzcv = 0xa000_0000;
    let table = RAM + 0x2000;
    let table_va = DATA + 0x1000;
    assert!(board.host.write_ram(
        table + ((table_va >> 12) & 511) * 8,
        &(table | AF | XN | 3).to_le_bytes(),
    ));
    board.cpu.state.x[3] = table_va + ((DATA >> 12) & 511) * 8;
    board.cpu.state.x[4] = DATA_PA | AF | XN | 3;
    board.cpu.state.x[30] = 0x1234;

    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(pc)) if pc == VBAR + 0x200
    ));
    assert_eq!(cell(&mut board), 33);
    let fault = prepare_fault(&mut board, VBAR, handler, return_pc).unwrap();
    assert_eq!(board.cpu.state.x[0], DATA);
    assert_eq!(board.cpu.state.x[1], 0x9600_004f);
    assert!(board.cpu.pstate.pan);

    let words = [0xf900_0064u32, 0xd280_0000, 0xd65f_03c0]; // str x4, [x3]; mov x0, #0; ret
    let code: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert!(board.host.write_ram(CODE_PA + handler - VA, &code));
    board.set_breakpoints(&[return_pc]);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(pc)) if pc == return_pc
    ));
    assert!(retry_fault(&mut board, fault).is_none());
    assert_eq!(board.cpu.pstate, old_pstate);
    assert_eq!(board.cpu.state.sp, DATA + 0x800);
    assert_eq!(board.cpu.state.nzcv, 0xa000_0000);
    assert_eq!(board.cpu.state.x[30], 0x1234);
    assert_eq!(board.cpu.pc, VA + 8);
    board.set_breakpoints(&[VA + 12]);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(pc)) if pc == VA + 12
    ));
    assert_eq!(cell(&mut board), 34);
}

#[test]
fn ttbr1_split_load_and_non_temporal_store() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let index = ((DATA + 4096) >> 12) & 511;
    assert!(board.host.write_ram(
        RAM + 0x2000 + index * 8,
        &(NEXT_DATA_PA | AF | XN | 3).to_le_bytes()
    ));
    assert!(board.host.write_ram(DATA_PA + 4092, &[1, 2, 3, 4]));
    assert!(board.host.write_ram(NEXT_DATA_PA, &[5, 6, 7, 8]));
    // ldr x9, [x2]; stnp x9, x10, [x3]
    assert!(
        board
            .host
            .write_ram(CODE_PA + 4, &0xa800_2869u32.to_le_bytes())
    );
    board.cpu.state.x[2] = DATA + 4092;
    board.cpu.state.x[3] = DATA;
    board.cpu.state.x[10] = 42;
    board.set_breakpoints(&[VA + 8]);
    let mut run = Execution::new(100);
    assert!(matches!(run.until_stop(&mut board), End::Engine(Stop::Breakpoint(pc)) if pc == VA+8));
    assert_eq!(run.completions, 2);
    assert_eq!(cell(&mut board), 0x0807_0605_0403_0201);
    let mut second = [0; 8];
    assert!(board.read_physical(DATA_PA + 8, &mut second));
    assert_eq!(u64::from_le_bytes(second), 42);
}

#[test]
fn batches_known_adjacent_high_va_accesses_but_not_breakpoints() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let code: Vec<_> = [
        0xf940_0049u32, // ldr x9, [x2]
        0xf900_0049,    // str x9, [x2]
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    assert!(board.host.write_ram(CODE_PA, &code));
    let mut run = Execution::new(100);
    for (breakpoint, expected_batched, expected_x9) in
        [(VA + 8, 0, 33), (VA + 8, 1, 34), (VA + 4, 1, 35)]
    {
        board.cpu.pc = VA;
        board.set_breakpoints(&[breakpoint]);
        assert!(
            board
                .host
                .write_ram(DATA_PA, &u64::to_le_bytes(expected_x9))
        );
        let stop = run
            .until_stop_with(&mut board, |pc| pc != breakpoint, |_| Ok(()))
            .unwrap();
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(pc)) if pc == breakpoint));
        assert_eq!(board.cpu.state.x[9], expected_x9);
        assert_eq!(run.batched, expected_batched);
    }
    assert_eq!(run.completions, 5);
}

#[test]
fn indexed_pairs_and_singles_write_back_in_both_address_halves() {
    let _ram = TEST_RAM.lock().unwrap();
    let root = RAM + 0x9000;
    let mut board = fixture_with_ttbr0(false, root);
    for (slot, desc) in [
        (root, (root + 0x1000) | 3),
        (root + 0x1000, (root + 0x2000) | 3),
        (root + 0x2008, DATA_PA | AF | XN | 3),
    ] {
        assert!(board.host.write_ram(slot, &desc.to_le_bytes()));
    }
    for base in [DATA, 0x1000] {
        board.cpu.state.x[1] = base;
        board.cpu.state.x[2] = base + 32;
        board.cpu.state.x[3] = 0x1234;
        board.cpu.state.x[4] = 0x5678;
        board.cpu.state.x[5..8].fill(0);
        let run = run_words(
            &mut board,
            &[
                0xa8811023, // stp x3, x4, [x1], #16
                0xa9ff1825, // ldp x5, x6, [x1, #-16]!
                0xf81f8c43, // str x3, [x2, #-8]!
                0xf8408447, // ldr x7, [x2], #8
            ],
        );
        assert_eq!(run.completions, 4);
        assert_eq!(
            board.cpu.state.x[1..8],
            [base, base + 32, 0x1234, 0x5678, 0x1234, 0x5678, 0x1234]
        );
    }
}

#[test]
fn lower_address_fault_reaches_xnu_before_indexed_store_writes_back() {
    use crate::kernel::{prepare_fault, retry_fault};

    let _ram = TEST_RAM.lock().unwrap();
    let root = RAM + 0x9000;
    let far = 0x1000;
    let mut board = fixture_with_ttbr0(false, root);
    board.cpu.state.x[1] = far;
    board.cpu.state.x[3] = 123;
    board.cpu.state.x[4] = 456;
    assert!(board.host.write_ram(CODE_PA, &0xa8811023u32.to_le_bytes()));
    let mut run = Execution::new(100);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(pc)) if pc == VBAR + 0x200
    ));
    assert_eq!(board.cpu.state.x[1], far);
    assert_eq!(cell(&mut board), 33);
    let fault = prepare_fault(&mut board, VBAR, VA + 0x200, VA + 0x300).unwrap_or_else(|| {
        panic!(
            "ESR={:#x} FAR={:#x} SPSR={:#x} ELR={:#x}",
            board.cpu.read(Register::ESR_EL1),
            board.cpu.read(Register::FAR_EL1),
            board.cpu.read(Register::SPSR_EL1),
            board.cpu.read(Register::ELR_EL1),
        )
    });
    assert_eq!(board.cpu.state.x[0], far);
    assert_eq!(board.cpu.state.x[1], 0x9600_0045);
    assert!(board.cpu.pstate.pan);

    for (slot, desc) in [
        (root, (root + 0x1000) | 3),
        (root + 0x1000, (root + 0x2000) | 3),
        (root + 0x2008, DATA_PA | AF | XN | (1 << 6) | 3),
    ] {
        assert!(board.host.write_ram(slot, &desc.to_le_bytes()));
    }
    board.cpu.state.x[0] = 0;
    assert!(retry_fault(&mut board, fault).is_none());
    assert!(!board.cpu.pstate.pan);
    assert_eq!(board.cpu.state.x[1], far);
    board.set_breakpoints(&[VA + 4]);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(pc)) if pc == VA + 4
    ));
    assert_eq!(board.cpu.state.x[1], far + 16);
    assert_eq!(cell(&mut board), 123);
}

#[test]
fn hosted_el0_entry_can_save_and_restore_the_user_stack() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board
        .cpu
        .set_pstate(stela_engine::machine::exception::Pstate {
            sp: false,
            ..board.cpu.pstate
        });
    let kernel_sp = DATA + 128;
    let user_sp = 0x2000;
    board.cpu.state.sp = kernel_sp;
    crate::kernel::select_hosted_kernel_stack(&mut board.cpu);
    board.cpu.state.x[1] = user_sp;
    run_words(&mut board, &[0xd538410a, 0xd5184101]); // mrs x10, sp_el0; msr sp_el0, x1
    assert_eq!(board.cpu.state.x[10], kernel_sp);
    assert_eq!(board.cpu.state.sp, kernel_sp);
    assert_eq!(board.cpu.sp(0), user_sp);
}

#[test]
fn el0_stack_pair_respects_user_write_permissions() {
    let _ram = TEST_RAM.lock().unwrap();
    let root = RAM + 0x9000;
    let mut board = fixture_with_ttbr0(false, root);
    let user = 1 << 6;
    for (slot, desc) in [
        (root, (root + 0x1000) | 3),
        (root + 0x1000, (root + 0x2000) | 3),
        (root + 0x2008, CODE_PA | AF | RO | user | 3),
        (root + 0x2010, DATA_PA | AF | XN | user | 3),
        (root + 0x2018, DATA_PA | AF | XN | user | RO | 3),
    ] {
        assert!(board.host.write_ram(slot, &desc.to_le_bytes()));
    }
    assert!(board.host.write_ram(CODE_PA, &0xa9bf03e1u32.to_le_bytes())); // stp x1, x0, [sp, #-16]!
    board.cpu.set_pstate(Pstate {
        sp: false,
        el: 0,
        ..board.cpu.pstate
    });
    board.cpu.pc = 0x1000;
    board.cpu.state.sp = 0x2010;
    board.cpu.state.x[1] = 123;
    board.set_breakpoints(&[0x1004, VBAR + 0x400]);
    let mut run = Execution::new(100);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(0x1004))
    ));
    assert_eq!(run.completions, 1);
    assert_eq!(board.cpu.state.sp, 0x2000);
    assert_eq!(cell(&mut board), 123);

    board.cpu.pc = 0x1000;
    board.cpu.state.sp = 0x3010;
    board.cpu.state.x[1] = 456;
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(pc)) if pc == VBAR + 0x400
    ));
    assert_eq!(run.completions, 1);
    assert_eq!(board.cpu.sp(0), 0x3010);
    assert_eq!(cell(&mut board), 123);
}

#[test]
fn el0_data_fallback_fetches_execute_only_instructions() {
    let _ram = TEST_RAM.lock().unwrap();
    let root = RAM + 0x9000;
    let mut board = fixture_with_ttbr0(false, root);
    for (slot, desc) in [
        (root, (root + 0x1000) | 3),
        (root + 0x1000, (root + 0x2000) | 3),
        (root + 0x2008, CODE_PA | AF | 3),
        (root + 0x2010, DATA_PA | AF | XN | (1 << 6) | 3),
    ] {
        assert!(board.host.write_ram(slot, &desc.to_le_bytes()));
    }
    let instruction = 0xa9bf03e1u32; // stp x1, x0, [sp, #-16]!
    assert!(board.host.write_ram(CODE_PA, &instruction.to_le_bytes()));
    board.cpu.set_pstate(Pstate {
        sp: false,
        el: 0,
        ..board.cpu.pstate
    });
    board.cpu.pc = 0x1000;
    board.cpu.state.sp = 0x2010;
    board.cpu.state.x[1] = 123;
    assert!(!board.read_virtual(0x1000, &mut [0; 4]));
    assert!(crate::serial::fetch_word(&mut board, 0x2000).is_err());
    board.set_breakpoints(&[0x1004]);
    let mut run = Execution::new(100);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(0x1004))
    ));
    assert_eq!(run.completions, 1);
    assert_eq!(board.cpu.state.sp, 0x2000);
    assert_eq!(cell(&mut board), 123);
}

#[test]
fn el0_fallback_vectors_when_a_cached_instruction_loses_its_access_flag() {
    let _ram = TEST_RAM.lock().unwrap();
    let root = RAM + 0x9000;
    let leaf = root + 0x2008;
    let code = CODE_PA | (1 << 6) | RO | 3;
    let mut board = fixture_with_ttbr0(false, root);
    for (slot, desc) in [
        (root, (root + 0x1000) | 3),
        (root + 0x1000, (root + 0x2000) | 3),
        (leaf, code | AF),
        (root + 0x2010, DATA_PA | AF | XN | (1 << 6) | 3),
    ] {
        assert!(board.host.write_ram(slot, &desc.to_le_bytes()));
    }
    for (pa, word) in [
        (CODE_PA, 0xd503201fu32),                    // nop
        (CODE_PA + 4, 0xa9bf03e1),                   // stp x1, x0, [sp, #-16]!
        (CODE_PA + (VBAR + 0x400 - VA), 0xd69f03e0), // eret
    ] {
        assert!(board.host.write_ram(pa, &word.to_le_bytes()));
    }
    board.cpu.set_pstate(Pstate {
        sp: false,
        el: 0,
        ..board.cpu.pstate
    });
    board.cpu.pc = 0x1000;
    board.cpu.state.sp = 0x2010;
    board.cpu.state.x[1] = 123;
    let vector = VBAR + 0x400;
    board.set_breakpoints(&[0x1004, vector]);
    let mut run = Execution::new(100);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(0x1004))
    ));

    assert!(board.host.write_ram(leaf, &code.to_le_bytes()));
    board.set_breakpoints(&[vector, 0x1008]);
    let end = run.until_stop(&mut board);
    assert!(
        matches!(end, End::Engine(Stop::Breakpoint(pc)) if pc == vector),
        "{end:?}"
    );
    assert_eq!(run.fetch_aborts, 1);
    assert_eq!(run.completions, 0);
    assert_eq!(board.cpu.read(Register::ESR_EL1), 0x8200000b);
    assert_eq!(board.cpu.read(Register::FAR_EL1), 0x1004);
    assert_eq!(board.cpu.read(Register::ELR_EL1), 0x1004);
    assert_eq!(board.cpu.sp(0), 0x2010);
    assert_eq!(cell(&mut board), 33);

    assert!(board.host.write_ram(leaf, &(code | AF).to_le_bytes()));
    board.set_breakpoints(&[0x1008]);
    assert!(matches!(
        run.until_stop(&mut board),
        End::Engine(Stop::Breakpoint(0x1008))
    ));
    assert_eq!(run.completions, 1);
    assert_eq!(board.cpu.state.sp, 0x2000);
    assert_eq!(cell(&mut board), 123);
}

#[test]
fn ttbr1_simd_store_and_load() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let code: Vec<_> = [0x3d80_0040u32, 0x3dc0_0041, 0xad00_0060]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(board.host.write_ram(CODE_PA, &code));
    board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
    board.cpu.state.v[0] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    board.cpu.state.x[3] = DATA + 24;
    board.set_breakpoints(&[VA + 12]);
    let mut run = Execution::new(100);
    let stop = run.until_stop(&mut board);
    assert!(
        matches!(stop, End::Engine(Stop::Breakpoint(pc)) if pc == VA + 12),
        "{stop:?}"
    );
    assert_eq!(run.completions, 3);
    assert_eq!(board.cpu.state.v[1], board.cpu.state.v[0]);
    assert_eq!(cell(&mut board), board.cpu.state.v[0][0]);
    let mut pair = [0; 32];
    assert!(board.read_physical(DATA_PA + 24, &mut pair));
    assert!(
        pair.chunks_exact(16)
            .all(|v| v[..8] == board.cpu.state.v[0][0].to_le_bytes()
                && v[8..] == board.cpu.state.v[0][1].to_le_bytes())
    );
}

#[test]
fn ttbr1_simd_register_offsets_cover_sizes_and_extensions() {
    let _ram = TEST_RAM.lock().unwrap();
    let value = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    for (size, q, bytes) in [(0, 0, 1), (1, 0, 2), (2, 0, 4), (3, 0, 8), (0, 1, 16)] {
        for (option, index, offset) in [
            (2, 0xaabb_ccdd_0000_0020, 32),
            (3, 32, 32),
            (6, 0xaabb_ccdd_ffff_ffe0, -32),
            (7, (-32i64) as u64, -32),
        ] {
            for scaled in [false, true] {
                let mut board = fixture(false);
                board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
                let offset = offset * if scaled { bytes } else { 1 };
                board.cpu.state.x[2] = (DATA + 0x800).wrapping_add_signed(-offset);
                board.cpu.state.x[3] = index;
                board.cpu.state.v[0] = value;
                board.cpu.state.v[1] = [u64::MAX; 2];
                let store =
                    0x3c23_0840 | size << 30 | q << 23 | option << 13 | u32::from(scaled) << 12;
                let load = store | 1 << 22 | 1;
                let run = run_words(&mut board, &[store, load]);
                assert_eq!(run.completions, 2);
                let mut expected = [0; 16];
                expected[..8].copy_from_slice(&value[0].to_le_bytes());
                expected[8..].copy_from_slice(&value[1].to_le_bytes());
                expected[bytes as usize..].fill(0);
                let mut stored = [0; 16];
                assert!(board.read_physical(DATA_PA + 0x800, &mut stored));
                assert_eq!(stored, expected);
                assert_eq!(
                    board.cpu.state.v[1],
                    [
                        u64::from_le_bytes(expected[..8].try_into().unwrap()),
                        u64::from_le_bytes(expected[8..].try_into().unwrap()),
                    ]
                );
            }
        }
    }
}

#[test]
fn ttbr1_simd_non_temporal_pairs_round_trip() {
    let _ram = TEST_RAM.lock().unwrap();
    for (form, bytes) in [(0x2c00_0000, 4), (0x6c00_0000, 8), (0xac00_0000, 16)] {
        let mut board = fixture(false);
        board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
        board.cpu.state.v[0] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
        board.cpu.state.v[1] = [0xfedc_ba98_7654_3210, 0x0123_4567_89ab_cdef];
        board.cpu.state.v[2..4].fill([u64::MAX; 2]);
        let run = run_words(&mut board, &[form | 0x440, form | 0x40_0c42]);
        assert_eq!(run.completions, 2);
        let mut stored = [0; 32];
        assert!(board.read_physical(DATA_PA, &mut stored));
        for i in 0..2 {
            let [lo, hi] = board.cpu.state.v[i];
            let mut expected = [0; 16];
            expected[..8].copy_from_slice(&lo.to_le_bytes());
            expected[8..].copy_from_slice(&hi.to_le_bytes());
            assert_eq!(&stored[i * bytes..(i + 1) * bytes], &expected[..bytes]);
            expected[bytes..].fill(0);
            assert_eq!(
                board.cpu.state.v[i + 2],
                [
                    u64::from_le_bytes(expected[..8].try_into().unwrap()),
                    u64::from_le_bytes(expected[8..].try_into().unwrap()),
                ]
            );
        }
    }
}

#[test]
fn ttbr1_structure_accesses_interleave_lanes_and_update_base() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
    board.cpu.state.x[14] = DATA;
    board.cpu.state.v[0] = [1, 2];
    board.cpu.state.v[1] = [3, 4];
    board.cpu.state.x[10] = DATA;
    let run = run_words(&mut board, &[0x4c9f8dc0, 0x4c408d42]);
    assert_eq!(run.completions, 2);
    assert_eq!(board.cpu.state.x[14], DATA + 32);
    let mut bytes = [0; 32];
    assert!(board.read_physical(DATA_PA, &mut bytes));
    let lanes = bytes
        .chunks_exact(8)
        .map(|lane| u64::from_le_bytes(lane.try_into().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(lanes, [1, 3, 2, 4]);
    assert_eq!(&board.cpu.state.v[2..4], &[[1, 2], [3, 4]]);
}

#[test]
fn ttbr1_structure_accesses_cross_a_page_without_partial_stores() {
    use stela_engine::machine::mmu::{FaultKind, Outcome};

    let _ram = TEST_RAM.lock().unwrap();
    let next = DATA + 4096;
    let descriptor = RAM + 0x2000 + ((next >> 12) & 511) * 8;
    for readonly in [false, true] {
        let mut board = fixture(false);
        let flags = if readonly { RO } else { 0 };
        assert!(board.host.write_ram(
            descriptor,
            &(NEXT_DATA_PA | AF | XN | flags | 3).to_le_bytes()
        ));
        board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
        board.cpu.state.x[10] = next - 8;
        board.cpu.state.v[0] = [1, 2];
        board.cpu.state.v[1] = [3, 4];
        if readonly {
            assert!(board.host.write_ram(CODE_PA, &0x4c008d40u32.to_le_bytes()));
            let stop = Execution::new(100).until_stop(&mut board);
            assert!(
                matches!(stop, End::Data { address, outcome: Outcome::Fault(f) }
                    if address == next && f.kind == FaultKind::Permission),
                "{stop:?}"
            );
            let mut bytes = [0; 8];
            assert!(board.read_physical(DATA_PA + 4088, &mut bytes));
            assert_eq!(bytes, [0; 8]);
        } else {
            let run = run_words(&mut board, &[0x4c008d40, 0x4c408d42]);
            assert_eq!(run.completions, 2);
            let mut bytes = [0; 32];
            assert!(board.read_physical(DATA_PA + 4088, &mut bytes[..8]));
            assert!(board.read_physical(NEXT_DATA_PA, &mut bytes[8..]));
            assert_eq!(
                bytes.as_slice(),
                [1u64, 3, 2, 4].map(u64::to_le_bytes).as_flattened()
            );
            assert_eq!(&board.cpu.state.v[2..4], &[[1, 2], [3, 4]]);
        }
    }
}

#[test]
fn ttbr1_load_literals_from_guest_text() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
    let literal = 0x1234_5678_9abc_def0_1122_3344_8877_6655u128;
    assert!(board.host.write_ram(CODE_PA + 0x40, &literal.to_le_bytes()));
    let run = run_words(&mut board, &[0x9c000200, 0x980001e1]);
    assert_eq!(run.completions, 2);
    assert_eq!(
        board.cpu.state.v[0],
        [literal as u64, (literal >> 64) as u64]
    );
    assert_eq!(board.cpu.state.x[1], 0xffff_ffff_8877_6655);
}

#[test]
fn ttbr1_unaligned_simd_pair_round_trips() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board.cpu.registers.set_raw(Register::CPACR_EL1, 0, 3 << 20);
    board.cpu.state.x[0] = DATA + 1;
    board.cpu.state.v[0] = [1, 2];
    board.cpu.state.v[1] = [3, 4];
    let run = run_words(&mut board, &[0xad000400, 0xad400c02]);
    assert_eq!(run.completions, 2);
    assert_eq!(&board.cpu.state.v[2..4], &[[1, 2], [3, 4]]);
}

#[test]
fn linux64_kernel_tables_copy_only_kernel_slots_into_guest_ttbr1() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let index = (VA >> 30) & 511;
    let table = RAM + 0xb000;
    let leaf = RAM + 0xc000;
    assert!(
        board
            .host
            .write_ram(table + 8 * ((VA >> 21) & 511), &(leaf | 3).to_le_bytes())
    );
    assert!(board.host.write_ram(
        leaf + 8 * ((VA >> 12) & 511),
        &(CODE_PA | AF | RO | 3).to_le_bytes()
    ));
    assert!(board.host.write_ram(
        leaf + 8 * ((DATA >> 12) & 511),
        &(NEXT_DATA_PA | AF | XN | 3).to_le_bytes()
    ));
    assert!(
        board
            .host
            .write_ram(DATA_PA + 8 * index, &(table | 3).to_le_bytes())
    );
    assert!(board.host.write_ram(DATA_PA, &(table | 3).to_le_bytes()));
    assert!(board.host.write_ram(NEXT_DATA_PA, &42u64.to_le_bytes()));
    board.cpu.pc = KPRINTF_RETURN - 4;
    board.cpu.state.x[..2].copy_from_slice(&[210, DATA]);
    let ttbr0 = board.cpu.read(Register::TTBR0_EL1);
    let stop = Execution::new(100).until_stop(&mut board);
    assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
    assert_eq!(dispatch(&mut board, HOOK).unwrap(), Call::Returned);
    assert_eq!(board.cpu.pc, KPRINTF_RETURN);
    assert_eq!(board.cpu.read(Register::TTBR0_EL1), ttbr0);
    let mut bytes = [0; 8];
    assert!(board.read_virtual(DATA, &mut bytes));
    assert_eq!(u64::from_le_bytes(bytes), 42);
    assert!(board.read_physical(RAM, &mut bytes));
    assert_eq!(bytes, [0; 8]);
}

#[test]
fn linux64_scheduler_calls_resume_and_honor_idle_deadlines() {
    use std::time::Duration;

    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let pending = DATA + 128;
    assert!(board.host.write_ram(DATA_PA + 128, &1u32.to_le_bytes()));
    for (args, expected) in [
        ([811, 1, 0], Call::Returned),
        ([811, 0, 0], Call::Returned),
        ([841, 0x8000_0000, 0], Call::Returned),
        ([810, 0, 1], Call::Idle(Duration::ZERO)),
        ([810, u64::MAX, pending], Call::Idle(Duration::ZERO)),
        ([810, 250_000, 0], Call::Idle(Duration::from_micros(250))),
        (
            [810, u64::MAX, pending + 4],
            Call::Idle(Duration::from_millis(20)),
        ),
        ([812, DATA + 144, 0], Call::Returned),
    ] {
        board.cpu.pc = KPRINTF_RETURN - 4;
        board.cpu.state.x[..3].copy_from_slice(&args);
        let stop = Execution::new(board.statistics.blocks + 100).until_stop(&mut board);
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
        assert_eq!(dispatch(&mut board, HOOK).unwrap(), expected);
        assert_eq!(board.cpu.pc, KPRINTF_RETURN);
        assert_eq!(board.cpu.state.x[0], 0);
        assert_eq!(board.cpu.pstate.btype, 0);
    }
    let mut utc = [0; 16];
    assert!(board.read_physical(DATA_PA + 144, &mut utc));
    assert!(u64::from_le_bytes(utc[..8].try_into().unwrap()) > 0);
    assert!(u64::from_le_bytes(utc[8..].try_into().unwrap()) < 1_000_000_000);
}

#[test]
fn linux64_disk_size_reports_no_attached_disk() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    for (id, address) in [(821, DATA), (995, DATA), (821, 0), (995, 0)] {
        assert!(board.host.write_ram(DATA_PA, &33u64.to_le_bytes()));
        board.cpu.pc = KPRINTF_RETURN - 4;
        board.cpu.state.x[..3].copy_from_slice(&[id, address, 0]);
        let stop = Execution::new(board.statistics.blocks + 100).until_stop(&mut board);
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
        assert_eq!(dispatch(&mut board, HOOK).unwrap(), Call::Returned);
        assert_eq!(board.cpu.pc, KPRINTF_RETURN);
        assert_eq!(board.cpu.state.x[0], 0);
        assert_eq!(cell(&mut board), if address == 0 { 33 } else { 0 });
    }
}

#[test]
fn linux64_disk_moves_bytes_and_requires_explicit_writes() {
    use crate::disk::Disk;

    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    assert!(board.host.write_ram(
        RAM + 0x2000 + 8 * (((DATA + 0x1000) >> 12) & 511),
        &(NEXT_DATA_PA | AF | XN | 3).to_le_bytes(),
    ));
    let file = std::env::temp_dir().join(format!("xnu-host-disk-{}", std::process::id()));
    let mut initial = [0; 1024];
    initial[510..514].copy_from_slice(b"disk");
    std::fs::write(&file, initial).unwrap();
    let call = |board: &mut Board, id, arg| {
        board.cpu.pc = KPRINTF_RETURN - 4;
        board.cpu.state.x[..3].copy_from_slice(&[id, arg, 0]);
        let stop = Execution::new(board.statistics.blocks + 100).until_stop(board);
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
        assert_eq!(dispatch(board, HOOK).unwrap(), Call::Returned);
        assert_eq!(board.cpu.pc, KPRINTF_RETURN);
        assert_eq!(board.cpu.state.x[0], 0);
    };
    let transfer = |board: &mut Board, write, off, len, buf| {
        for (index, word) in [write, off, len, buf, u64::MAX].iter().enumerate() {
            assert!(
                board
                    .host
                    .write_ram(DATA_PA + 8 * index as u64, &word.to_le_bytes())
            );
        }
        call(board, 820, DATA);
        let mut result = [0; 8];
        assert!(board.read_physical(DATA_PA + 32, &mut result));
        i64::from_le_bytes(result)
    };
    let buf = DATA + 0xffe;
    assert_eq!(
        transfer(&mut board, 0, 510, 4, buf),
        -i64::from(libc::ENXIO)
    );
    board.host.disk = Some(Disk::open(&file, false).unwrap());
    call(&mut board, 821, DATA);
    assert_eq!(cell(&mut board), 1024);
    assert_eq!(transfer(&mut board, 0, 510, 4, buf), 4);
    let mut first = [0; 2];
    let mut second = [0; 2];
    assert!(board.read_physical(DATA_PA + 0xffe, &mut first));
    assert!(board.read_physical(NEXT_DATA_PA, &mut second));
    assert_eq!((&first, &second), (b"di", b"sk"));
    assert_eq!(transfer(&mut board, 0, 1023, 4, buf), 1);
    assert_eq!(
        transfer(&mut board, 0, 510, 4, VA),
        -i64::from(libc::EFAULT)
    );
    assert_eq!(
        transfer(&mut board, 1, 100, 4, buf),
        -i64::from(libc::EROFS)
    );
    assert_eq!(std::fs::read(&file).unwrap(), initial);
    board.host.disk = Some(Disk::open(&file, true).unwrap());
    assert_eq!(
        transfer(&mut board, 1, 1023, 4, buf),
        -i64::from(libc::ENOSPC)
    );
    assert!(board.host.write_ram(DATA_PA + 0xffe, b"da"));
    assert!(board.host.write_ram(NEXT_DATA_PA, b"ta"));
    assert_eq!(transfer(&mut board, 1, 100, 4, buf), 4);
    assert_eq!(&std::fs::read(&file).unwrap()[100..104], b"data");
    std::fs::remove_file(file).unwrap();
}

#[test]
fn hosted_wfe_can_resume_without_waking_wfi() {
    use crate::kernel::wake_hosted_wfe;

    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let words = [0xd503_205fu32, 0xd503_207f]; // wfe; wfi
    let code: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert!(board.host.write_ram(CODE_PA, &code));
    let mut run = Execution::new(100);
    let stop = run.until_stop(&mut board);
    assert_eq!(board.cpu.pc, VA);
    assert!(wake_hosted_wfe(&mut board, &stop));
    let stop = run.until_stop(&mut board);
    assert!(matches!(stop, End::Engine(Stop::Waiting)));
    assert_eq!(board.cpu.pc, VA + 4);
    assert!(!wake_hosted_wfe(&mut board, &stop));
    assert!(!board.cpu.event_is_set());
}

#[test]
fn linux64_console_input_polls_and_reports_user_entry() {
    use std::{io::Write, os::unix::net::UnixStream};

    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let (input, mut writer) = UnixStream::pair().unwrap();
    board.host.console_input = Some(input.into());
    let call = |board: &mut Board, id, arg| {
        board.cpu.pc = KPRINTF_RETURN - 4;
        board.cpu.state.x[..3].copy_from_slice(&[id, arg, 0]);
        let stop = Execution::new(board.statistics.blocks + 100).until_stop(board);
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
        let result = dispatch(board, HOOK).unwrap();
        assert_eq!(board.cpu.pc, KPRINTF_RETURN);
        assert_eq!(board.cpu.state.x[0], 0);
        result
    };
    let read = |board: &mut Board| {
        assert_eq!(call(board, 993, DATA), Call::Returned);
        let mut result = [0; 8];
        assert!(board.read_physical(DATA_PA + 16, &mut result));
        i64::from_le_bytes(result)
    };
    assert!(board.host.write_ram(DATA_PA, &(DATA + 128).to_le_bytes()));
    assert!(board.host.write_ram(DATA_PA + 8, &16u64.to_le_bytes()));
    assert_eq!(read(&mut board), 0);
    writer.write_all(b"echo ready\n").unwrap();
    assert_eq!(read(&mut board), 11);
    let mut bytes = [0; 16];
    assert!(board.read_physical(DATA_PA + 128, &mut bytes));
    assert_eq!(&bytes[..11], b"echo ready\n");
    assert_eq!(&bytes[11..], &[0; 5]);
    drop(writer);
    assert_eq!(read(&mut board), 0);
    assert_eq!(call(&mut board, 9100, 0x1234), Call::UserEnter(0x1234));
}

#[test]
fn linux64_random_writes_only_to_writable_guest_ram() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    assert!(board.host.write_ram(
        RAM + 0x2000 + 8 * (((DATA + 0x1000) >> 12) & 511),
        &(NEXT_DATA_PA | AF | XN | 3).to_le_bytes(),
    ));
    let request = |board: &mut Board, address, count| {
        board.cpu.pc = KPRINTF_RETURN - 4;
        board.cpu.state.x[..3].copy_from_slice(&[822, address, count]);
        let stop = Execution::new(board.statistics.blocks + 100).until_stop(board);
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
        dispatch(board, HOOK)
    };
    assert_eq!(
        request(&mut board, DATA + 0xff0, 32).unwrap(),
        Call::Returned
    );
    assert_eq!(board.cpu.pc, KPRINTF_RETURN);
    assert_eq!(board.cpu.state.x[0], 0);
    let mut bytes = [0; 32];
    assert!(board.read_physical(DATA_PA + 0xff0, &mut bytes[..16]));
    assert!(board.read_physical(NEXT_DATA_PA, &mut bytes[16..]));
    assert_ne!(bytes[..16], [0; 16]);
    assert_ne!(bytes[16..], [0; 16]);
    let error = request(&mut board, VA, 32).unwrap_err();
    assert!(error.to_string().contains("unwritable guest buffer"));
}

#[test]
fn linux64_console_write_assert_and_panic() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    let dir = std::env::temp_dir().join(format!("xnu-host-abi-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("console.log");
    let mut console = Console::open(Some(path.clone()), "--synthetic").unwrap();
    assert!(
        board
            .host
            .write_ram(DATA_PA + 16, b"boot complete\npartial")
    );
    assert!(
        board
            .host
            .write_ram(DATA_PA + 64, b"boot.c\0valid\0panic text\0")
    );
    let info: Vec<_> = [DATA + 64, 17, DATA + 71]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    assert!(board.host.write_ram(DATA_PA + 128, &info));
    for (id, arg, arg2) in [
        (996, DATA + 16, 21),
        (997, DATA + 128, 0),
        (999, DATA + 77, 0x1234),
    ] {
        board.cpu.pc = KPRINTF_RETURN - 4;
        board.cpu.state.x[..3].copy_from_slice(&[id, arg, arg2]);
        let stop = Execution::new(100).until_stop(&mut board);
        assert!(matches!(stop, End::Engine(Stop::Breakpoint(HOOK))));
        let reason = console.call(dispatch(&mut board, HOOK).unwrap()).unwrap();
        if id == 999 {
            assert_eq!(reason.as_deref(), Some("PANIC caller=0x1234"));
            console.stop(&board, &reason.unwrap()).unwrap();
        } else {
            assert_eq!(board.cpu.pc, KPRINTF_RETURN);
            assert_eq!(board.cpu.state.x[0], 0);
            assert!(reason.is_none());
        }
    }
    let log = std::fs::read_to_string(path).unwrap();
    assert!(log.contains("CONSOLE_WRITE: boot complete\nASSERT: boot.c:17: valid\nCONSOLE_WRITE: partial\nPANIC: panic text\nSTOP "));
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(test)]
fn run_words(board: &mut Board, words: &[u32]) -> Execution {
    let code: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert!(board.host.write_ram(CODE_PA, &code));
    board.cpu.pc = VA;
    let stop_pc = VA + code.len() as u64;
    board.set_breakpoints(&[stop_pc]);
    let mut run = Execution::new(board.statistics.blocks + 100);
    let stop = run.until_stop(board);
    assert!(
        matches!(stop, End::Engine(Stop::Breakpoint(pc)) if pc == stop_pc),
        "{stop:?}"
    );
    run
}

#[test]
fn ttbr1_acquire_loads_read_data() {
    let _ram = TEST_RAM.lock().unwrap();
    if !native_target().supports(stela_compiler::TargetCpu::LineAtomic)
        && !native_target().supports(stela_compiler::TargetCpu::AtomicLoad16)
    {
        return;
    }
    let mut board = fixture(false);
    board.cpu.state.x[8] = DATA;
    let run = run_words(&mut board, &[0xb8bfc113, 0xc8dffd14]);
    assert_eq!(run.completions, 2);
    assert_eq!(&board.cpu.state.x[19..21], &[33, 33]);
}

#[test]
fn ttbr1_release_store_writes_data() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board.cpu.state.x[0] = DATA;
    board.cpu.state.x[1] = 0x1122_3344_5566_7788;
    let run = run_words(
        &mut board,
        &[0xc89ffc01, 0xf9400002, 0x089ffc1f, 0x79400003],
    );
    assert_eq!(run.completions, 4);
    assert_eq!(board.cpu.state.x[2], 0x1122_3344_5566_7788);
    assert_eq!(board.cpu.state.x[3], 0x7700);
}

#[test]
fn ttbr1_rcpc2_release_store_writes_displaced_data() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board.cpu.state.x[0] = DATA;
    board.cpu.state.x[8] = 0x8877_6655;
    let run = run_words(&mut board, &[0x99008008, 0xb9400801]);
    assert_eq!(run.completions, 2);
    assert_eq!(board.cpu.state.x[1], 0x8877_6655);
}

#[test]
fn ttbr1_lse_rmw_returns_old_values() {
    let _ram = TEST_RAM.lock().unwrap();
    for (word, old, source, expected) in [
        (0xb8e3_0044, 0xffff_ffff, 2, 1),           // ldaddal
        (0x3823_1044, 0x1234, 0x10, 0x1224),        // ldclrb
        (0x7823_2044, 0x1ffff, 0xff, 0x1ff00),      // ldeorh
        (0xf863_3044, 1, 4, 5),                     // ldsetl
        (0xb8a3_4044, 0xffff_ffff, 1, 1),           // ldsmaxa
        (0xb823_5044, 1, 0xffff_ffff, 0xffff_ffff), // ldsmin
        (0xb823_6044, 0xffff_ffff, 1, 0xffff_ffff), // ldumax
        (0xb823_7044, 0xffff_ffff, 1, 1),           // ldumin
        (0xf8e3_8044, 5, 6, 6),                     // swpal
    ] {
        let mut board = fixture(false);
        assert!(board.host.write_ram(DATA_PA, &u64::to_le_bytes(old)));
        board.cpu.state.x[3] = source;
        assert_eq!(run_words(&mut board, &[word]).completions, 1);
        assert_eq!(cell(&mut board), expected);
        let bits = 8 * (1 << (word >> 30));
        assert_eq!(board.cpu.state.x[4], old & (u64::MAX >> (64 - bits)));
    }
}

#[test]
fn ttbr1_cas_and_casp_compare_the_entire_operand() {
    let _ram = TEST_RAM.lock().unwrap();
    for (word, element_bytes) in [(0x88e4_fc43, 4), (0x0824_7c46, 4), (0x4864_fc46, 8)] {
        if element_bytes == 8 && !native_target().supports(stela_compiler::TargetCpu::Cx16) {
            continue;
        }
        let pair = word != 0x88e4_fc43;
        for equal in [true, false] {
            let mut board = fixture(false);
            let old = [11u64, 22];
            let new = [33u64, 44];
            let pack = |values: [u64; 2]| {
                values
                    .into_iter()
                    .take(if pair { 2 } else { 1 })
                    .flat_map(|v| v.to_le_bytes().into_iter().take(element_bytes))
                    .collect::<Vec<_>>()
            };
            assert!(board.host.write_ram(DATA_PA, &pack(old)));
            board.cpu.state.x[4] = if !pair && !equal { 1 } else { old[0] };
            board.cpu.state.x[5] = if equal { old[1] } else { 1 };
            board.cpu.state.x[3] = new[0];
            board.cpu.state.x[6..=7].copy_from_slice(&new);
            assert_eq!(run_words(&mut board, &[word]).completions, 1);
            let mut data = pack(old);
            assert!(board.host.read_ram(DATA_PA, &mut data));
            assert_eq!(data, pack(if equal { new } else { old }));
            assert_eq!(board.cpu.state.x[4], old[0]);
            if pair {
                assert_eq!(board.cpu.state.x[5], old[1]);
            }
        }
    }
}

#[test]
fn ttbr1_exclusive_pairs_and_clear_share_the_monitor() {
    let _ram = TEST_RAM.lock().unwrap();
    let mut board = fixture(false);
    board.cpu.state.x[3] = 77;
    board.cpu.state.x[6] = 90;
    board.cpu.state.x[7] = 91;
    let run = run_words(
        &mut board,
        &[
            0x885f_fc44, // ldaxr w4, [x2]
            0x8805_fc43, // stlxr w5, w3, [x2]
            0xc87f_1444, // ldxp x4, x5, [x2]
            0xd503_3f5f, // clrex
            0xc828_1c46, // stxp w8, x6, x7, [x2]
            0xc87f_1444, // ldxp x4, x5, [x2]
            0xc829_1c46, // stxp w9, x6, x7, [x2]
        ],
    );
    assert_eq!(run.completions, 0);
    assert_eq!(board.cpu.state.x[4], 77);
    assert_eq!(board.cpu.state.x[8], 1);
    assert_eq!(board.cpu.state.x[9], 0);
    let mut pair = [0; 16];
    assert!(board.host.read_ram(DATA_PA, &mut pair));
    assert_eq!(pair[..8], 90u64.to_le_bytes());
    assert_eq!(pair[8..], 91u64.to_le_bytes());
}
