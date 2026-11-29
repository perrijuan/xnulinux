use std::{fs, path::Path};

use anyhow::{Result, ensure};
use stela_compiler::TargetCpu;
use stela_contracts::{Chip, identity::Identity};
use stela_engine::machine::{
    Cpu, CpuProfile, Host, Machine, NoDevices, cpu::HCR_API, exception::Pstate,
    registers::encodings::MPIDR_EL1, system::Register,
};
use stela_loader::{
    apple_device_tree::{DeviceTree, Node},
    boot_args::{self, BootArgs, Video},
    kernel_collection::KernelCollection,
};

use crate::{
    host::{CLOCK, PosixHost},
    serial::Execution,
};

const RAM_BASE: u64 = 0x8_0000_0000;
const RAM_BYTES: usize = 128 * 1024 * 1024;
const PAGE: u64 = 0x4000;
const MSR: u32 = 0xd510_109f;
const PACIBSP: u32 = 0xd503_237f;
const ARM_INIT_VA: u64 = 0xffff_fff0_0a73_b064;

fn load_image(
    host: &mut PosixHost,
    image: &KernelCollection,
    bytes: &[u8],
    load: u64,
) -> Result<()> {
    ensure!(
        host.contains(load, usize::try_from(image.image_bytes())?),
        "image exceeds fixture RAM"
    );
    for segment in image.segments.iter().filter(|s| s.file_size != 0) {
        let first = segment.file_offset as usize;
        let count = segment.file_size as usize;
        let physical = image.physical_address(load, segment.vm_address)?;
        ensure!(
            host.write_ram(physical, &bytes[first..first + count]),
            "image segment exceeds RAM"
        );
    }
    Ok(())
}

fn boot_arguments(host: &mut PosixHost, image: &KernelCollection, load: u64) -> Result<(u64, u64)> {
    let next = (load + image.image_bytes()).next_multiple_of(PAGE);
    let args = next;
    let adt = args + PAGE;
    let stack = adt + 2 * PAGE;
    let mut tree = DeviceTree {
        root: Node::named("device-tree")?,
    };
    tree.ensure_child("/", "chosen")?;
    tree.ensure_child("/chosen", "memory-map")?;
    tree.ensure_child("/", "cpus")?;
    let tree = tree.serialize();
    let args_bytes = boot_args::encode(&BootArgs {
        revision: boot_args::REVISION,
        version: boot_args::VERSION,
        virt_base: image.vm_base - (load - RAM_BASE),
        phys_base: RAM_BASE,
        mem_size: RAM_BYTES as u64,
        top_of_kernel_data: stack,
        video: Video::default(),
        machine_type: 0,
        device_tree: image.vm_base + (adt - load),
        device_tree_length: tree.len().try_into()?,
        command_line: "-v".into(),
        boot_flags: 0,
        mem_size_actual: RAM_BYTES as u64,
    })?;
    ensure!(
        host.write_ram(args, &args_bytes) && host.write_ram(adt, &tree),
        "boot data exceeds RAM"
    );
    ensure!(host.contains(stack, 0), "stack exceeds RAM");
    Ok((args, stack))
}

fn known_pcs(image: &KernelCollection, bytes: &[u8], load: u64, wanted: u32) -> Vec<(u64, u64)> {
    image
        .segments
        .iter()
        .filter(|s| s.initial_protection & 4 != 0)
        .flat_map(|segment| {
            let first = segment.file_offset as usize;
            let end = first + segment.file_size as usize;
            bytes[first..end]
                .chunks_exact(4)
                .enumerate()
                .filter_map(move |(i, word)| {
                    let va = segment.vm_address + (4 * i) as u64;
                    (u32::from_le_bytes(word.try_into().unwrap()) == wanted)
                        .then(|| (load + (va - image.vm_base), va))
                })
        })
        .collect()
}

pub fn run(path: &Path, budget: u64) -> Result<()> {
    let bytes = fs::read(path)?;
    let image = KernelCollection::parse_executable(&bytes)?;
    let load = RAM_BASE + (image.vm_base & 0x1f_ffff);
    let entry_va = image.entry()?.pc;
    let entry = image.physical_address(load, entry_va)?;
    let chip = Chip::AppleM2;
    let mut host = PosixHost::new(RAM_BASE, RAM_BYTES)?;
    load_image(&mut host, &image, &bytes, load)?;
    let (boot_args, sp) = boot_arguments(&mut host, &image, load)?;
    let mut cpu = Cpu::of(chip, entry, Pstate::reset(1));
    let hcr = cpu.read(Register::HCR_EL2) | (1 << HCR_API);
    cpu.registers.set_raw(Register::HCR_EL2, 0, hcr);
    cpu.state.x[0] = boot_args;
    cpu.state.sp = sp;
    let oslsr_before = cpu.read(Register::OSLSR_EL1);
    let profile = CpuProfile {
        name: "bounded XNU smoke, one Apple M2 PE",
        chip,
        counter_frequency: CLOCK,
        fixed: vec![(MPIDR_EL1, 0x8000_0000)],
        processors: vec![Identity {
            midr: 0x611f_0320,
            mpidr: 0x8000_0000,
            clock: None,
            caches: None,
        }],
    };
    let mut machine = Machine::new(cpu, host, NoDevices, profile, TargetCpu::Baseline);
    let mut trace = known_pcs(&image, &bytes, load, MSR)
        .into_iter()
        .filter(|(_, va)| va.abs_diff(entry_va) < 0x1_0000)
        .flat_map(|(pa, _)| [pa, pa + 4])
        .collect::<Vec<_>>();
    if let Some(segment) = image.segment_containing(ARM_INIT_VA) {
        let offset = (ARM_INIT_VA - segment.vm_address) as usize;
        let first = segment.file_offset as usize + offset;
        if offset + 4 <= segment.file_size as usize
            && bytes[first..first + 4] == PACIBSP.to_le_bytes()
        {
            trace.extend([ARM_INIT_VA, ARM_INIT_VA + 4, ARM_INIT_VA + 8]);
        }
    }
    machine.set_traces(&trace);
    machine.set_breakpoints(&[0x200, 0x400]);
    println!(
        "XNU vm_base={:#x} load={load:#x} entry_va={entry_va:#x} entry_pa={entry:#x} image_bytes={:#x} segments={} boot_args={boot_args:#x} sp={sp:#x} EL={} SCTLR_EL1={:#x} HCR_EL2={hcr:#x} budget={budget}",
        image.vm_base,
        image.image_bytes(),
        image.segments.len(),
        machine.cpu.pstate.el,
        machine.cpu.read(Register::SCTLR_EL1)
    );
    let mut run = Execution::new(budget);
    let stop = run.until_stop(&mut machine);
    println!("serial_data_completions={}", run.completions);
    let pc = machine.cpu.pc;
    let pc_as_va = pc
        .checked_sub(load)
        .filter(|offset| *offset < image.image_bytes())
        .map_or(pc, |offset| image.vm_base + offset);
    let mut instruction = [0; 4];
    let word = if machine.read_virtual(pc, &mut instruction) {
        Some(u32::from_le_bytes(instruction))
    } else {
        None
    };
    println!(
        "stop={stop} pc={pc:#x} linked_va={pc_as_va:#x} word={} el={} retired={} blocks={} native_runs={} exceptions={}",
        word.map_or("unavailable".to_owned(), |word| format!("{word:#010x}")),
        machine.cpu.pstate.el,
        machine.retired_instructions(),
        machine.statistics.blocks,
        machine.host.native_runs,
        machine.host.exceptions
    );
    for trace in machine.take_trace_hits() {
        println!(
            "trace pc={:#x} el={} lr={:#x}",
            trace.pc, trace.el, trace.lr
        );
    }
    println!(
        "OSLSR_EL1: {oslsr_before:#x} -> {:#x}",
        machine.cpu.read(Register::OSLSR_EL1),
    );
    println!(
        "SCTLR_EL1={:#x} TCR_EL1={:#x} TTBR0_EL1={:#x} TTBR1_EL1={:#x} lr={:#x}",
        machine.cpu.read(Register::SCTLR_EL1),
        machine.cpu.read(Register::TCR_EL1),
        machine.cpu.read(Register::TTBR0_EL1),
        machine.cpu.read(Register::TTBR1_EL1),
        machine.cpu.state.x[30]
    );
    println!("first_exception={:?}", machine.host.first_exception);
    if let Some((trap, address, write)) = machine.host.first_native_fault {
        let mut data = [0; 16];
        let readable = machine.read_virtual(address, &mut data);
        println!(
            "first_native_fault: x86_trap={trap} addr={address:#x} write={write}; guest_walk_can_read={readable}"
        );
    }
    Ok(())
}
