use std::{env, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use xnu_host::kernel::BootOptions;

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mut kernel = None;
    let mut log = None;
    let mut blocks = None;
    let mut seconds = 5;
    let mut disk = None;
    let mut disk_rw = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--disk") => {
                ensure!(disk.is_none(), "duplicate --disk");
                disk = Some(PathBuf::from(args.next().context("missing --disk image")?));
            }
            Some("--disk-rw") => disk_rw = true,
            Some("--console-log") => {
                log = Some(PathBuf::from(
                    args.next().context("missing --console-log path")?,
                ));
            }
            Some("--blocks") => {
                ensure!(blocks.is_none(), "duplicate block budget");
                blocks = Some(
                    args.next()
                        .context("missing --blocks value")?
                        .to_string_lossy()
                        .parse()?,
                );
            }
            Some("--seconds") => {
                seconds = args
                    .next()
                    .context("missing --seconds value")?
                    .to_string_lossy()
                    .parse()?;
            }
            Some("--synthetic") if kernel.is_none() => kernel = Some(arg),
            Some(value) if value.starts_with('-') => anyhow::bail!("unknown option: {value}"),
            _ if kernel.is_none() => kernel = Some(arg),
            _ if blocks.is_none() => blocks = Some(arg.to_string_lossy().parse()?),
            _ => anyhow::bail!("unexpected argument: {arg:?}"),
        }
    }
    let kernel = kernel.context(
        "usage: xnu-host [--disk IMG [--disk-rw]] [--console-log PATH] [--blocks N] [--seconds N] (--synthetic | KERNEL)",
    )?;
    let blocks = blocks.unwrap_or(100_000);
    ensure!(
        blocks > 0 && (1..=3600).contains(&seconds),
        "expected positive blocks and 1..=3600 seconds"
    );
    ensure!(!disk_rw || disk.is_some(), "--disk-rw requires --disk");
    ensure!(
        kernel != "--synthetic" || disk.is_none(),
        "--disk requires a kernel image"
    );
    let mut console = xnu_host::console::Console::open(log, &kernel.to_string_lossy())?;
    let result = if kernel == "--synthetic" {
        xnu_host::smoke::run(&mut console)
    } else {
        xnu_host::kernel::run(
            &PathBuf::from(kernel),
            blocks,
            Duration::from_secs(seconds),
            &BootOptions {
                disk: disk.as_deref(),
                disk_rw,
            },
            &mut console,
        )
    };
    if let Err(error) = &result {
        console.startup_error(error)?;
    }
    result
}
