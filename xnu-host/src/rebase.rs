use std::collections::HashSet;

use anyhow::{Result, anyhow, ensure};
use object::{LittleEndian, Object, ObjectSection, read::macho::MachOFile64};
use stela_contracts::{Feature, pauth::Key};
use stela_engine::{
    machine::{Cpu, Host, system::Register},
    pauth::{Context, Keys, Version},
};
use stela_loader::kernel_collection::KernelCollection;

use crate::serial::Board;

pub(crate) fn thread_starts(bytes: &[u8]) -> Result<Option<&[u8]>> {
    let macho = MachOFile64::<LittleEndian>::parse(bytes)?;
    macho
        .section_by_name("__thread_starts")
        .map(|section| section.data().map_err(Into::into))
        .transpose()
}

fn sign_context(cpu: &Cpu) -> Result<Context> {
    let has = |feature| {
        cpu.registers
            .implemented(feature)
            .map_err(|error| anyhow!(error.reason()))
    };
    let version = if has(Feature::FEAT_FPACCOMBINE)? {
        Version::FaultingCombined
    } else if has(Feature::FEAT_FPAC)? {
        Version::Faulting
    } else if has(Feature::FEAT_PAuth2)? {
        Version::Enhanced
    } else {
        Version::Classic
    };
    let pair = |lo, hi| [cpu.read(lo), cpu.read(hi)];
    let keys = Keys::from_words(
        pair(Register::APIAKeyLo_EL1, Register::APIAKeyHi_EL1),
        pair(Register::APIBKeyLo_EL1, Register::APIBKeyHi_EL1),
        pair(Register::APDAKeyLo_EL1, Register::APDAKeyHi_EL1),
        pair(Register::APDBKeyLo_EL1, Register::APDBKeyHi_EL1),
    );
    Ok(Context::new_with_version(0, keys, version)
        .with_translation_regime(cpu.regime_tcr())
        .with_implementation_defined_cipher())
}

fn rebase_target(raw: u64, slot: u64, base: u64) -> Option<(u64, Option<(Key, u64)>)> {
    if raw & (1 << 62) != 0 {
        return None;
    }
    if raw & (1 << 63) == 0 {
        let low = (((raw << 21) as i64 >> 21) as u64) & 0x00ff_ffff_ffff_ffff;
        let high = (raw >> 43) & 0xff;
        return Some(((high << 56) | low, None));
    }
    let key = [Key::Ia, Key::Ib, Key::Da, Key::Db][((raw >> 49) & 3) as usize];
    let diversity = (raw >> 32) & 0xffff;
    let modifier = if raw & (1 << 48) == 0 {
        diversity
    } else if diversity == 0 {
        slot
    } else {
        (slot & 0x0000_ffff_ffff_ffff) | (diversity << 48)
    };
    Some((
        base.wrapping_add(u64::from(raw as u32)),
        Some((key, modifier)),
    ))
}

pub(crate) fn apply(
    board: &mut Board,
    image: &KernelCollection,
    load: u64,
    starts: &[u8],
) -> Result<()> {
    ensure!(
        board.cpu.pstate.el == 1,
        "threaded rebases require guest EL1 keys"
    );
    let mut words = starts.chunks_exact(4);
    ensure!(words.remainder().is_empty(), "unaligned __thread_starts");
    let flags = words
        .next()
        .ok_or_else(|| anyhow!("empty __thread_starts"))?;
    let stride = if flags[0] & 1 != 0 { 8 } else { 4 };
    let text = image
        .segment("__TEXT")
        .ok_or_else(|| anyhow!("no __TEXT for threaded rebases"))?;
    let base = text.vm_address;
    let context = sign_context(&board.cpu)?;
    let sctlr = if board.cpu.apple.apctl[0] & (1 << 4) != 0 {
        u64::MAX
    } else {
        board.cpu.regime_sctlr()
    };
    let mut slots = HashSet::new();
    let mut writes = Vec::new();
    for word in words {
        let start = u32::from_le_bytes(word.try_into().unwrap());
        if start == u32::MAX {
            break;
        }
        let mut address = base
            .checked_add(u64::from(start))
            .ok_or_else(|| anyhow!("threaded rebase address overflow"))?;
        loop {
            ensure!(
                image
                    .segment_containing(address)
                    .is_some_and(|segment| (address - segment.vm_address).saturating_add(8)
                        <= segment.file_size)
                    && slots.insert(address),
                "invalid threaded rebase slot {address:#x}"
            );
            let physical = image.physical_address(load, address)?;
            let mut value = [0; 8];
            ensure!(
                board.host.read_ram(physical, &mut value),
                "threaded rebase slot outside RAM"
            );
            let raw = u64::from_le_bytes(value);
            if let Some((target, authentication)) = rebase_target(raw, address, base) {
                let target = if let Some((key, modifier)) = authentication {
                    let enable = [31, 30, 27, 13][key.index()];
                    if sctlr & (1 << enable) != 0 {
                        context.sign(key, target, modifier)?
                    } else {
                        target
                    }
                } else {
                    target
                };
                writes.push((physical, target));
            }
            let delta = ((raw >> 51) & 0x7ff) * stride;
            if delta == 0 {
                break;
            }
            address = address
                .checked_add(delta)
                .ok_or_else(|| anyhow!("threaded rebase address overflow"))?;
        }
    }
    for (physical, target) in writes {
        ensure!(
            board.host.write_ram(physical, &target.to_le_bytes()),
            "threaded rebase write outside RAM"
        );
    }
    Ok(())
}

#[test]
fn threaded_targets_use_unslid_addresses_and_pac_metadata() {
    let base = 0xffff_fff0_0700_8000;
    let slot = 0xffff_fff0_0784_4280;
    assert_eq!(
        rebase_target(0x00d7_fff0_0784_41c0, slot, base),
        Some((0xffff_fff0_0784_41c0, None))
    );
    assert_eq!(
        rebase_target(0x8005_1234_0000_4000, slot, base),
        Some((base + 0x4000, Some((Key::Da, 0x1234_fff0_0784_4280))))
    );
    assert_eq!(
        rebase_target(0x8001_0000_0000_4000, slot, base),
        Some((base + 0x4000, Some((Key::Ia, slot))))
    );
    assert_eq!(rebase_target(1 << 62, slot, base), None);
}
