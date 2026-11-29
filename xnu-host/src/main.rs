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
    let mut disk_config = None;
    let mut boot_args = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--disk") => {
                ensure!(disk.is_none(), "duplicate --disk");
                disk = Some(PathBuf::from(args.next().context("missing --disk image")?));
            }
            Some("--disk-rw") => disk_rw = true,
            Some("--disk-config") => {
                ensure!(disk_config.is_none(), "duplicate --disk-config");
                disk_config = Some(PathBuf::from(
                    args.next().context("missing --disk-config path")?,
                ));
            }
            Some("--boot-args") => {
                ensure!(boot_args.is_none(), "duplicate --boot-args");
                boot_args = Some(
                    args.next()
                        .context("missing --boot-args string")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("--boot-args must be UTF-8"))?,
                );
            }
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
        "usage: xnu-host [--disk IMG [--disk-rw] [--disk-config PATH]] [--boot-args STRING] [--console-log PATH] [--blocks N] [--seconds N] (--synthetic | KERNEL)",
    )?;
    let blocks = blocks.unwrap_or(100_000);
    ensure!(
        blocks > 0 && (1..=3600).contains(&seconds),
        "expected positive blocks and 1..=3600 seconds"
    );
    ensure!(!disk_rw || disk.is_some(), "--disk-rw requires --disk");
    ensure!(
        disk_config.is_none() || disk.is_some(),
        "--disk-config requires --disk"
    );
    ensure!(
        kernel != "--synthetic" || (disk.is_none() && boot_args.is_none()),
        "--disk and --boot-args require a kernel image"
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
                disk_config: disk_config.as_deref(),
                boot_args: boot_args.as_deref().unwrap_or_default(),
            },
            &mut console,
        )
    };
    if let Err(error) = &result {
        console.startup_error(error)?;
    }
    result
}
