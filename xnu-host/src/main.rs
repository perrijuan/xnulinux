use std::{env, path::Path};

use anyhow::{Context, Result, ensure};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let kernel = args
        .next()
        .context("usage: xnu-host --synthetic | <kernel-k27.macho> [blocks]")?;
    if kernel == "--synthetic" {
        ensure!(args.next().is_none(), "unexpected --synthetic arguments");
        xnu_host::smoke::run();
        return Ok(());
    }
    let blocks = args
        .next()
        .map_or(Ok(100_000), |arg| arg.to_string_lossy().parse())?;
    ensure!(
        (1..=100_000).contains(&blocks) && args.next().is_none(),
        "expected 1..=100000 blocks"
    );
    xnu_host::kernel::run(Path::new(&kernel), blocks)
}
