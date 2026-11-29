use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    os::fd::AsFd,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use object::{
    LittleEndian,
    macho::{MH_FILESET, MachHeader64, N_SECT, N_TYPE},
    read::macho::{MachHeader, Nlist},
};
use stela_compiler::GuestState;
use stela_contracts::{Chip, identity::Identity};
use stela_engine::machine::{
    Cpu, CpuProfile, Host, Machine, NoDevices, Stop,
    cpu::HCR_API,
    exception::{self, Pstate},
    registers::encodings::{DCZID_EL0, MPIDR_EL1},
    system::Register,
};
use stela_loader::{
    apple_device_tree::{DeviceTree, Node},
    boot_args::{self, BootArgs, Video},
    kernel_collection::KernelCollection,
};

use crate::{
    abi,
    console::Console,
    disk::Disk,
    host::{CLOCK, PosixHost, native_target},
    rebase,
    serial::{Board, End, Execution, fetch_word},
};

const RAM_BASE: u64 = 0x8_0000_0000;
const RAM_BYTES: usize = 128 * 1024 * 1024;
const BOOT_MPIDR: u64 = 0x8000_0000;
const PAGE: u64 = 0x4000;
const NVRAM_BANK_BYTES: u32 = 0x10000;
const XNU_ZERO_BLOCK_BYTES: u64 = 64;
const MSR: u32 = 0xd510_109f;
const PACIBSP: u32 = 0xd503_237f;
const ARM_INIT_VA: u64 = 0xffff_fff0_0a73_b064;

struct ConsoleHook<'a> {
    activate_at: u64,
    slot: u64,
    thread_starts: Option<&'a [u8]>,
    fault_handler: Option<(u64, u64)>,
    el0_entry: Option<u64>,
}

pub(crate) struct DeferredFault {
    state: GuestState,
    spsr: u64,
    pc: u64,
    far: u64,
    esr: u64,
}

fn current_stack(board: &Board) -> (u64, u64) {
    (board.cpu.read(Register::TPIDRRO_EL0), board.cpu.state.sp)
}

pub(crate) fn prepare_fault(
    board: &mut Board,
    vectors: u64,
    handler: u64,
    return_pc: u64,
) -> Option<DeferredFault> {
    let pc = board.cpu.read(Register::ELR_EL1);
    let far = board.cpu.read(Register::FAR_EL1);
    let esr = board.cpu.read(Register::ESR_EL1);
    let spsr = board.cpu.read(Register::SPSR_EL1);
    let (el, sp) = exception::spsr_target(spsr).ok()?;
    let in_kernel = |va| (0xffff_ffe0_0000_0000..0xffff_fffc_0000_0000).contains(&va);
    if esr >> 26 != 0x25
        || !matches!(esr & 0x3f, 4..=15)
        || el != 1
        || board.cpu.pstate.el != 1
        || board.cpu.pstate.guarded
        || board.cpu.read(Register::VBAR_EL1) & !0x7ff != vectors
        || board.cpu.pc != vectors + if sp { 0x200 } else { 0 }
        || !in_kernel(pc)
        || !(in_kernel(far) || (1..1 << 48).contains(&far))
    {
        return None;
    }
    let (mut pstate, nzcv) = exception::restore(board.cpu.pstate, spsr, false, board.cpu.mte());
    pstate.pan = true;
    pstate.btype = 0;
    board.cpu.set_pstate(pstate);
    board.host.set_requester(board.cpu.requester());
    board.cpu.state.nzcv = nzcv;
    let fault = DeferredFault {
        state: board.cpu.state.clone(),
        spsr,
        pc,
        far,
        esr,
    };
    board.cpu.state.x[0] = far;
    board.cpu.state.x[1] = esr;
    board.cpu.state.x[30] = return_pc;
    board.cpu.pc = handler;
    Some(fault)
}

pub(crate) fn retry_fault(board: &mut Board, fault: DeferredFault) -> Option<String> {
    let result = board.cpu.state.x[0];
    board.cpu.state = fault.state;
    let (pstate, nzcv) = exception::restore(board.cpu.pstate, fault.spsr, false, board.cpu.mte());
    board.cpu.set_pstate(pstate);
    board.host.set_requester(board.cpu.requester());
    board.cpu.state.nzcv = nzcv;
    board.cpu.pc = fault.pc;
    (result != 0).then(|| {
        format!(
            "XNU kernel fault unresolved: far={:#x} esr={:#x} kern_return={result:#x}",
            fault.far, fault.esr
        )
    })
}

pub(crate) fn wake_hosted_wfe(board: &mut Board, stop: &End) -> bool {
    const WFE: [u8; 4] = 0xd503_205fu32.to_le_bytes();
    let mut instruction = [0; 4];
    if !matches!(stop, End::Engine(Stop::Waiting))
        || board.cpu.pstate.el != 1
        || board.waits_for_interrupt()
        || !board.read_virtual(board.cpu.pc, &mut instruction)
        || instruction != WFE
    {
        return false;
    }
    board.cpu.signal_event();
    true
}

pub(crate) fn select_hosted_kernel_stack(cpu: &mut Cpu) {
    if cpu.pstate.el == 1 && !cpu.pstate.guarded && !cpu.pstate.sp {
        let sp = cpu.state.sp;
        cpu.set_pstate(Pstate {
            sp: true,
            ..cpu.pstate
        });
        cpu.state.sp = sp;
    }
}

fn boot_cpu_profile() -> CpuProfile {
    CpuProfile {
        name: "bounded XNU smoke, one Apple M2 PE",
        chip: Chip::AppleM2,
        counter_frequency: CLOCK,
        fixed: vec![
            (MPIDR_EL1, BOOT_MPIDR),
            (DCZID_EL0, u64::from((XNU_ZERO_BLOCK_BYTES / 4).ilog2())),
        ],
        processors: vec![Identity {
            midr: 0x611f_0320,
            mpidr: BOOT_MPIDR,
            clock: None,
            caches: None,
        }],
    }
}

#[cfg(test)]
#[test]
fn boot_cpu_profile_matches_the_xnu_bzero_stride() -> Result<()> {
    let cpu = Cpu::of(Chip::AppleM2, RAM_BASE, Pstate::reset(1));
    let host = PosixHost::new(RAM_BASE + RAM_BYTES as u64, PAGE as usize)?;
    let board = Machine::new(cpu, host, NoDevices, boot_cpu_profile(), native_target());
    assert_eq!(4 << (board.cpu.read(Register::DCZID_EL0) & 0xf), 64);
    Ok(())
}

fn console_hook<'a>(bytes: &'a [u8], image: &KernelCollection) -> Result<Option<ConsoleHook<'a>>> {
    let offset = if image.file_type == MH_FILESET {
        let Some(inner) = image.fileset_entry("com.apple.kernel") else {
            return Ok(None);
        };
        inner.file_offset
    } else {
        0
    };
    type Header = MachHeader64<LittleEndian>;
    let parsed = (|| -> object::read::Result<_> {
        let header = Header::parse(bytes, offset)?;
        let mut cmds = header.load_commands(LittleEndian, bytes, offset)?;
        while let Some(cmd) = cmds.next()? {
            if let Some(symtab) = cmd.symtab()? {
                let symbols = symtab.symbols::<Header, _>(LittleEndian, bytes)?;
                let mut found = [None; 8];
                for symbol in symbols.iter().filter(|s| s.n_type() & N_TYPE == N_SECT) {
                    let name = symbol
                        .name(LittleEndian, symbols.strings())
                        .unwrap_or_default();
                    if let Some(i) = [
                        b"_linux64_abi_version".as_slice(),
                        b"_linux64_hook",
                        b"_PE_init_platform",
                        b"_arm_init",
                        b"_linux64_slide",
                        b"_linux64_kernel_fault",
                        b"_ExceptionVectorsBase",
                        b"_linux64_el0_run",
                    ]
                    .iter()
                    .position(|&wanted| name == wanted)
                    {
                        found[i] = Some(symbol.n_value(LittleEndian));
                    }
                }
                return Ok(found);
            }
        }
        Ok([None; 8])
    })()
    .map_err(|e| anyhow!("read kernel symbols: {e}"))?;
    let [
        Some(abi),
        Some(slot),
        platform_init,
        arm_init,
        slide,
        kernel_fault,
        vectors,
        el0_entry,
    ] = parsed
    else {
        return Ok(None);
    };
    let Some(segment) = image.segment_containing(abi) else {
        return Ok(None);
    };
    let offset = abi - segment.vm_address;
    if offset.saturating_add(4) > segment.file_size {
        return Ok(None);
    }
    let start = (segment.file_offset + offset) as usize;
    if bytes.get(start..start + 4) != Some(&5u32.to_le_bytes()) {
        return Ok(None);
    }
    let thread_starts = if image.file_type == MH_FILESET {
        None
    } else {
        rebase::thread_starts(bytes)?.filter(|starts| !starts.is_empty())
    };
    let activate_at = if thread_starts.is_some() {
        ensure!(
            slide.is_some(),
            "threaded Linux64 boot requires _linux64_slide"
        );
        arm_init.ok_or_else(|| anyhow!("threaded Linux64 boot requires _arm_init"))?
    } else {
        let Some(pc) = platform_init else {
            return Ok(None);
        };
        pc
    };
    ensure!(
        slot.is_multiple_of(8)
            && activate_at.is_multiple_of(4)
            && image
                .segment_containing(slot)
                .is_some_and(|seg| slot.saturating_add(8) <= seg.vm_end())
            && image
                .segment_containing(activate_at)
                .is_some_and(|seg| seg.initial_protection & 4 != 0),
        "invalid Linux64 hook symbols"
    );
    let fault_handler = kernel_fault.zip(vectors).and_then(|(handler, vectors)| {
        if !vectors.is_multiple_of(0x800) {
            return None;
        }
        let vector = vectors.checked_add(0x200)?;
        [handler, vectors, vector]
            .iter()
            .all(|&pc| {
                pc.is_multiple_of(4)
                    && image
                        .segment_containing(pc)
                        .is_some_and(|s| s.initial_protection & 4 != 0)
            })
            .then_some((handler, vectors))
    });
    Ok(Some(ConsoleHook {
        activate_at,
        slot,
        thread_starts,
        fault_handler,
        el0_entry: el0_entry.filter(|&pc| {
            pc.is_multiple_of(4)
                && image
                    .segment_containing(pc)
                    .is_some_and(|s| s.initial_protection & 4 != 0)
        }),
    }))
}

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

struct RootSelection {
    root_uuid: String,
    boot_uuid: String,
}

impl RootSelection {
    fn parse(config: &str) -> Result<Self> {
        let mut root_uuid = None;
        let mut boot_uuid = None;
        for line in config
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            let (name, value) = line
                .split_once('=')
                .context("expected a UUID assignment in disk config")?;
            let slot = match name {
                "ROOT_UUID" => &mut root_uuid,
                "BOOT_UUID" => &mut boot_uuid,
                _ => anyhow::bail!("unknown disk config key {name:?}"),
            };
            ensure!(slot.is_none(), "duplicate {name} in disk config");
            ensure!(
                value.len() == 36
                    && value.bytes().enumerate().all(|(i, b)| {
                        if [8, 13, 18, 23].contains(&i) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    }),
                "invalid {name} in disk config"
            );
            *slot = Some(value.to_ascii_uppercase());
        }
        Ok(Self {
            root_uuid: root_uuid.context("missing ROOT_UUID in disk config")?,
            boot_uuid: boot_uuid.context("missing BOOT_UUID in disk config")?,
        })
    }
}

fn boot_device_tree(seed: [u8; 256], root: Option<&RootSelection>) -> Result<DeviceTree> {
    let mut tree = DeviceTree {
        root: Node::named("device-tree")?,
    };
    tree.ensure_child("/", "chosen")?;
    if let Some(root) = root {
        let matching = format!(
            "<dict><key>IOProviderClass</key><string>IOMedia</string><key>IOPropertyMatch</key><dict><key>UUID</key><string>{}</string></dict></dict>",
            root.root_uuid
        );
        for (name, value) in [
            ("root-matching", matching.as_str()),
            ("boot-uuid", root.boot_uuid.as_str()),
            ("apfs-preboot-uuid", root.boot_uuid.as_str()),
        ] {
            let mut bytes = value.as_bytes().to_vec();
            bytes.push(0);
            tree.set_property("/chosen", name, bytes)?;
        }
    }
    tree.ensure_child("/chosen", "memory-map")?;
    tree.set_property("/chosen", "dram-base", RAM_BASE.to_le_bytes().to_vec())?;
    tree.set_property(
        "/chosen",
        "dram-size",
        (RAM_BYTES as u64).to_le_bytes().to_vec(),
    )?;
    tree.set_property("/chosen", "random-seed", seed.to_vec())?;
    for (property, value) in [
        ("nvram-bank-size", NVRAM_BANK_BYTES),
        ("nvram-bank-count", 1),
        ("nvram-current-bank", 0),
    ] {
        tree.set_property("/chosen", property, value.to_le_bytes().to_vec())?;
    }
    tree.set_property(
        "/chosen",
        "nvram-proxy-data",
        vec![0; NVRAM_BANK_BYTES as usize],
    )?;
    tree.ensure_child("/", "defaults")?;
    tree.ensure_child("/", "options")?;
    tree.ensure_child("/", "cpus")?;
    tree.ensure_child("/cpus", "cpu0")?;
    let cpu = tree.node_mut("/cpus/cpu0").unwrap();
    cpu.set_property("compatible", b"xnulinux,cpu\0".to_vec())?;
    cpu.set_property("state", b"running\0".to_vec())?;
    cpu.set_property("reg", ((BOOT_MPIDR & 0xffff) as u32).to_le_bytes().to_vec())?;
    cpu.set_property("timebase-frequency", CLOCK.to_le_bytes().to_vec())?;
    cpu.set_property("cluster-type", u32::from(b'P').to_le_bytes().to_vec())?;
    tree.ensure_child("/", "arm-io")?;
    tree.set_property("/arm-io", "device_type", b"linux64-io\0".to_vec())?;
    tree.set_property(
        "/arm-io",
        "ranges",
        [0u64, 0x70_0000_0000, 0x1000_0000]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect(),
    )?;
    Ok(tree)
}

#[cfg(test)]
#[test]
fn boot_adt_describes_one_linux64_performance_core() {
    let tree = DeviceTree::parse(&boot_device_tree([0; 256], None).unwrap().serialize()).unwrap();
    let cpus = tree.node("/cpus").unwrap();
    assert_eq!(cpus.children.len(), 1);
    let cpu = cpus.child("cpu0").unwrap();
    assert_eq!(cpu.property("reg").unwrap().as_u32(), Some(0));
    assert_eq!(cpu.property("cluster-type").unwrap().as_u32(), Some(80));
    assert_eq!(
        cpu.property("timebase-frequency").unwrap().as_u64(),
        Some(CLOCK)
    );
    assert_eq!(cpu.property("state").unwrap().as_str(), Some("running"));
    assert_eq!(
        cpu.property("compatible").unwrap().as_str(),
        Some("xnulinux,cpu")
    );
    assert!(cpu.property("device_type").is_none());
}

#[cfg(test)]
#[test]
fn boot_adt_passes_dram_and_seed() {
    let seed = std::array::from_fn(|i| i as u8);
    let tree = DeviceTree::parse(&boot_device_tree(seed, None).unwrap().serialize()).unwrap();
    let chosen = tree.node("/chosen").unwrap();
    assert_eq!(
        chosen.property("dram-base").unwrap().as_u64(),
        Some(RAM_BASE)
    );
    assert_eq!(
        chosen.property("dram-size").unwrap().as_u64(),
        Some(RAM_BYTES as u64)
    );
    assert_eq!(chosen.property("random-seed").unwrap().value, seed);
    assert!(tree.node("/defaults").is_some());
}

#[cfg(test)]
#[test]
fn boot_adt_matches_the_root_uuid_and_passes_the_boot_uuid() -> Result<()> {
    let root = RootSelection::parse(
        "ROOT_UUID=00000000-1234-5678-9abc-def012345678\nBOOT_UUID=01234567-89ab-cdef-0000-123456789abc\n",
    )?;
    let tree = DeviceTree::parse(&boot_device_tree([0; 256], Some(&root))?.serialize())?;
    assert_eq!(
        tree.property("/chosen", "root-matching").unwrap().as_str(),
        Some(
            "<dict><key>IOProviderClass</key><string>IOMedia</string><key>IOPropertyMatch</key><dict><key>UUID</key><string>00000000-1234-5678-9ABC-DEF012345678</string></dict></dict>"
        )
    );
    for name in ["boot-uuid", "apfs-preboot-uuid"] {
        assert_eq!(
            tree.property("/chosen", name).unwrap().as_str(),
            Some("01234567-89AB-CDEF-0000-123456789ABC")
        );
    }
    assert!(RootSelection::parse("ROOT_UUID=$(command)").is_err());
    assert!(RootSelection::parse("ROOT_UUID=00000000-1234-5678-9abc-def012345678").is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn boot_adt_passes_a_blank_nvram_bank() {
    let tree = DeviceTree::parse(&boot_device_tree([0; 256], None).unwrap().serialize()).unwrap();
    assert!(tree.node("/options").is_some());
    let chosen = tree.node("/chosen").unwrap();
    for (property, value) in [
        ("nvram-bank-size", NVRAM_BANK_BYTES),
        ("nvram-bank-count", 1),
        ("nvram-current-bank", 0),
    ] {
        assert_eq!(chosen.property(property).unwrap().as_u32(), Some(value));
    }
    let proxy = &chosen.property("nvram-proxy-data").unwrap().value;
    assert_eq!(proxy.len(), NVRAM_BANK_BYTES as usize);
    assert!(proxy.iter().all(|byte| *byte == 0));
}

fn boot_arguments(
    host: &mut PosixHost,
    image: &KernelCollection,
    load: u64,
    root: Option<&RootSelection>,
    extra_args: &str,
) -> Result<(u64, u64)> {
    let args = (load + image.image_bytes()).next_multiple_of(PAGE);
    let adt = args + PAGE;
    let mut seed = [0; 256];
    fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
    let tree = boot_device_tree(seed, root)?.serialize();
    let stack = (adt + tree.len() as u64).next_multiple_of(PAGE) + PAGE;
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
        command_line: format!("-v -noprogress {extra_args}").trim_end().into(),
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

#[cfg(test)]
#[test]
fn boot_arguments_disable_progress_for_headless_video() -> Result<()> {
    let image = KernelCollection {
        file_type: object::macho::MH_EXECUTE,
        cpu_subtype: 0,
        uuid: None,
        segments: Vec::new(),
        fileset_entries: Vec::new(),
        thread: None,
        vm_base: RAM_BASE,
        vm_end: RAM_BASE + PAGE,
    };
    let mut host = PosixHost::new(RAM_BASE, 8 * PAGE as usize)?;
    let (address, stack) = boot_arguments(&mut host, &image, RAM_BASE, None, "rd=disk0s1")?;
    let mut bytes = [0; boot_args::BYTES];
    assert!(host.read_ram(address, &mut bytes));
    let args = boot_args::decode(&bytes)?;
    assert!(
        args.command_line
            .split_ascii_whitespace()
            .any(|arg| arg == "-noprogress")
    );
    assert_eq!(args.video, Video::default());
    assert_eq!(args.command_line, "-v -noprogress rd=disk0s1");
    assert_eq!(
        stack,
        (args.device_tree + u64::from(args.device_tree_length)).next_multiple_of(PAGE) + PAGE
    );
    Ok(())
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

#[derive(Default)]
pub struct BootOptions<'a> {
    pub disk: Option<&'a Path>,
    pub disk_rw: bool,
    pub disk_config: Option<&'a Path>,
    pub boot_args: &'a str,
}

pub fn run(
    path: &Path,
    budget: u64,
    timeout: Duration,
    options: &BootOptions<'_>,
    console: &mut Console,
) -> Result<()> {
    let disk = options
        .disk
        .map(|path| Disk::open(path, options.disk_rw))
        .transpose()?;
    let root = options
        .disk_config
        .map(|path| {
            let config = fs::read_to_string(path)
                .with_context(|| format!("read disk config {}", path.display()))?;
            RootSelection::parse(&config)
        })
        .transpose()?;
    let bytes = fs::read(path)?;
    let image = if bytes.get(12..16) == Some(&MH_FILESET.to_le_bytes()) {
        KernelCollection::parse(&bytes)?
    } else {
        KernelCollection::parse_executable(&bytes)?
    };
    let hook = console_hook(&bytes, &image)?;
    let load = RAM_BASE + (image.vm_base & 0x1f_ffff);
    let entry_va = image.entry()?.pc;
    let entry = image.physical_address(load, entry_va)?;
    let chip = Chip::AppleM2;
    let mut host = PosixHost::new(RAM_BASE, RAM_BYTES)?;
    host.disk = disk;
    host.console_input = io::stdin().as_fd().try_clone_to_owned().ok();
    load_image(&mut host, &image, &bytes, load)?;
    let (boot_args, sp) =
        boot_arguments(&mut host, &image, load, root.as_ref(), options.boot_args)?;
    let mut cpu = Cpu::of(chip, entry, Pstate::reset(1));
    let hcr = cpu.read(Register::HCR_EL2) | (1 << HCR_API);
    cpu.registers.set_raw(Register::HCR_EL2, 0, hcr);
    cpu.state.x[0] = boot_args;
    cpu.state.sp = sp;
    let oslsr_before = cpu.read(Register::OSLSR_EL1);
    let mut machine = Machine::new(cpu, host, NoDevices, boot_cpu_profile(), native_target());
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
    let mut active_points = vec![0x200, 0x400];
    if let Some(hook) = &hook {
        active_points.push(hook.activate_at);
    }
    machine.set_breakpoints(&active_points);
    println!(
        "XNU vm_base={:#x} load={load:#x} entry_va={entry_va:#x} entry_pa={entry:#x} image_bytes={:#x} segments={} boot_args={boot_args:#x} sp={sp:#x} EL={} SCTLR_EL1={:#x} HCR_EL2={hcr:#x} budget={budget}",
        image.vm_base,
        image.image_bytes(),
        image.segments.len(),
        machine.cpu.pstate.el,
        machine.cpu.read(Register::SCTLR_EL1)
    );
    console.state("running", Some(&machine), None)?;
    let mut run = Execution::bounded(budget, timeout);
    let mut installed = false;
    let mut faults = BTreeMap::new();
    let mut recovered_faults = 0u64;
    let stop = loop {
        let end = run.until_stop_with(
            &mut machine,
            |pc| !active_points.contains(&pc) && !trace.contains(&pc),
            |board| console.state("running", Some(board), None),
        )?;
        if installed && wake_hosted_wfe(&mut machine, &end) {
            continue;
        }
        if let (End::Engine(Stop::Breakpoint(pc)), Some(hook)) = (&end, &hook) {
            if !installed && *pc == hook.activate_at {
                if let Some(starts) = hook.thread_starts {
                    rebase::apply(&mut machine, &image, load, starts)?;
                }
                let pa = image.physical_address(load, hook.slot)?;
                let mut previous = [0; 8];
                ensure!(
                    machine.read_virtual(hook.slot, &mut previous) && previous == [0; 8],
                    "Linux64 hook slot is not mapped and zero after fixups"
                );
                ensure!(
                    machine.host.write_ram(pa, &hook.slot.to_le_bytes()),
                    "write Linux64 hook slot"
                );
                active_points.retain(|&point| point != hook.activate_at);
                active_points.push(hook.slot);
                active_points.extend(hook.el0_entry);
                if let Some((_, vectors)) = hook.fault_handler {
                    active_points.extend([vectors, vectors + 0x200, hook.slot + 4]);
                }
                machine.set_breakpoints(&active_points);
                installed = true;
                console.host_line(&format!("HOOK abi=5 pc={:#x}", hook.slot))?;
                continue;
            }
            if installed && hook.el0_entry == Some(*pc) {
                select_hosted_kernel_stack(&mut machine.cpu);
                let mut points = active_points.clone();
                points.retain(|&point| point != *pc);
                machine.set_breakpoints(&points);
                let step = machine.run(machine.statistics.blocks + 1);
                machine.set_breakpoints(&active_points);
                if !matches!(step, Stop::Budget) {
                    break format!("{step:?}");
                }
                continue;
            }
            if installed && let Some((handler, vectors)) = hook.fault_handler {
                let return_pc = hook.slot + 4;
                if *pc == vectors || *pc == vectors + 0x200 {
                    if let Some(fault) = prepare_fault(&mut machine, vectors, handler, return_pc) {
                        let key = current_stack(&machine);
                        if faults.insert(key, fault).is_some() {
                            break "nested XNU kernel fault on the same stack".into();
                        }
                    } else {
                        let mut points = active_points.clone();
                        points.retain(|&point| point != *pc);
                        machine.set_breakpoints(&points);
                        let step = machine.run(machine.statistics.blocks + 1);
                        machine.set_breakpoints(&active_points);
                        if !matches!(step, Stop::Budget) {
                            break format!("{step:?}");
                        }
                    }
                    continue;
                }
                if *pc == return_pc
                    && let Some(fault) = faults.remove(&current_stack(&machine))
                {
                    let (pc, far, esr) = (fault.pc, fault.far, fault.esr);
                    if let Some(reason) = retry_fault(&mut machine, fault) {
                        break reason;
                    }
                    if recovered_faults == 0 {
                        println!(
                            "first_xnu_kernel_fault_recovered: pc={pc:#x} far={far:#x} esr={esr:#x}"
                        );
                    }
                    recovered_faults += 1;
                    continue;
                }
            }
            if installed && *pc == hook.slot {
                let call = match abi::dispatch(&mut machine, hook.slot) {
                    Ok(call) => call,
                    Err(error) => break format!("{error:#}"),
                };
                if let abi::Call::Idle(wait) = call {
                    run.idle_for(wait);
                }
                if let Some(reason) = console.call(call)? {
                    break reason;
                }
                console.state("running", Some(&machine), None)?;
                continue;
            }
        }
        break end.to_string();
    };
    println!("serial_data_completions={}", run.completions);
    println!("serial_batched_completions={}", run.batched);
    println!("serial_instruction_access_flag_aborts={}", run.fetch_aborts);
    println!("xnu_kernel_faults_recovered={recovered_faults}");
    let pc = machine.cpu.pc;
    let pc_as_va = pc
        .checked_sub(load)
        .filter(|offset| *offset < image.image_bytes())
        .map_or(pc, |offset| image.vm_base + offset);
    let word = fetch_word(&mut machine, pc).ok().flatten();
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
    if let Some((trap, address, write)) = machine.host.last_native_fault {
        let registers = machine.cpu.state.x;
        println!(
            "last_native_fault: x86_trap={trap} addr={address:#x} write={write}; x8={:#x} x11={:#x} x12={:#x} x16={:#x} x21={:#x}",
            registers[8], registers[11], registers[12], registers[16], registers[21]
        );
    }
    if let Some((trap, address, write)) = machine.host.first_native_fault {
        let mut data = [0; 16];
        let readable = machine.read_virtual(address, &mut data);
        println!(
            "first_native_fault: x86_trap={trap} addr={address:#x} write={write}; guest_walk_can_read={readable}"
        );
    }
    console.stop(&machine, &stop)
}
