use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde_json::json;

use crate::{abi::Call, serial::Board};

const LIVE: &str = "/mnt/c/Users/perri/xnulinux-emu/live";
const LOG: &str = "xnu-host-console.log";
const STATE: &str = "xnu-host-state.json";
const MAX_CONSOLE_LINE: usize = 4096;
const STATE_INTERVAL: Duration = Duration::from_secs(1);

pub struct Console {
    log: File,
    state: PathBuf,
    kernel: String,
    last: Option<String>,
    pending: Vec<u8>,
    last_state_write: Instant,
}

impl Console {
    pub fn open(path: Option<PathBuf>, kernel: &str) -> Result<Self> {
        let path = path
            .or_else(|| env::var_os("XNU_HOST_CONSOLE_LOG").map(PathBuf::from))
            .unwrap_or_else(|| {
                let live = Path::new(LIVE);
                if live.is_dir() {
                    live.join(LOG)
                } else {
                    PathBuf::from(LOG)
                }
            });
        ensure!(
            path.file_name().is_some_and(|name| name != STATE),
            "invalid console log filename"
        );
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open console log {}", path.display()))?;
        let mut this = Self {
            log,
            state: path.with_file_name(STATE),
            kernel: kernel.to_owned(),
            last: None,
            pending: Vec::new(),
            last_state_write: Instant::now(),
        };
        this.host_line(&format!("START ts={} kernel={:?}", timestamp(), kernel))?;
        this.state("starting", None, None)?;
        Ok(this)
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        writeln!(self.log, "{line}")?;
        self.log.flush()
    }

    pub(crate) fn host_line(&mut self, line: &str) -> Result<()> {
        self.append(line)?;
        println!("{line}");
        Ok(())
    }

    pub(crate) fn guest(&mut self, kind: &str, bytes: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(bytes);
        for line in text.lines().chain(text.is_empty().then_some("")) {
            let sanitized: String = line
                .chars()
                .map(|c| {
                    if c.is_control() && c != '\t' {
                        '�'
                    } else {
                        c
                    }
                })
                .collect();
            let line = format!("{kind}: {sanitized}");
            self.host_line(&line)?;
            self.last = Some(line);
        }
        Ok(())
    }

    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        for &byte in bytes {
            if byte == b'\n' || self.pending.len() == MAX_CONSOLE_LINE {
                let line = std::mem::take(&mut self.pending);
                self.guest("CONSOLE_WRITE", &line)?;
            }
            if !matches!(byte, b'\n' | b'\r') {
                self.pending.push(byte);
            }
        }
        if [b"# ", b"$ ", b"> "]
            .iter()
            .any(|prompt| self.pending.ends_with(*prompt))
        {
            self.finish_console()?;
        }
        Ok(())
    }

    pub(crate) fn finish_console(&mut self) -> Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.guest("CONSOLE_WRITE", &line)?;
        }
        Ok(())
    }

    pub(crate) fn call(&mut self, call: Call) -> Result<Option<String>> {
        match call {
            Call::Returned | Call::Idle(_) => {}
            Call::Kprintf { line, .. } => self.guest("KPRINTF", &line)?,
            Call::ConsoleWrite(bytes) => self.write_bytes(&bytes)?,
            Call::Assert(line) => self.guest("ASSERT", &line)?,
            Call::UserEnter(pc) => self.guest("USER_ENTER", format!("pc={pc:#x}").as_bytes())?,
            Call::Panic { line, caller } => {
                self.finish_console()?;
                self.guest("PANIC", &line)?;
                return Ok(Some(format!("PANIC caller={caller:#x}")));
            }
            Call::Halt { restart } => {
                self.finish_console()?;
                let reason = format!("HALT: {}", u8::from(restart));
                self.host_line(&reason)?;
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }

    pub(crate) fn stop(&mut self, board: &Board, reason: &str) -> Result<()> {
        self.finish_console()?;
        self.host_line(&format!(
            "STOP reason={reason:?} pc={:#x} el={} retired={} blocks={}",
            board.cpu.pc,
            board.cpu.pstate.el,
            board.retired_instructions(),
            board.statistics.blocks
        ))?;
        self.state("stopped", Some(board), Some(reason))
    }

    pub(crate) fn state(
        &mut self,
        phase: &str,
        board: Option<&Board>,
        reason: Option<&str>,
    ) -> Result<()> {
        if phase == "running" && self.last_state_write.elapsed() < STATE_INTERVAL {
            return Ok(());
        }
        let value = json!({
            "ts": timestamp(),
            "phase": phase,
            "pc": board.map(|b| format!("{:#x}", b.cpu.pc)),
            "el": board.map(|b| b.cpu.pstate.el),
            "retired": board.map_or(0, Board::retired_instructions),
            "blocks": board.map_or(0, |b| b.statistics.blocks),
            "stop_reason": reason,
            "last_console_line": self.last,
            "kernel": self.kernel,
        });
        let temp = self
            .state
            .with_file_name(format!(".{STATE}.{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = (|| -> Result<()> {
            serde_json::to_writer(&mut file, &value)?;
            writeln!(file)?;
            file.flush()?;
            drop(file);
            fs::rename(&temp, &self.state)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result.with_context(|| format!("publish state {}", self.state.display()))?;
        self.last_state_write = Instant::now();
        Ok(())
    }

    pub fn startup_error(&mut self, error: &anyhow::Error) -> Result<()> {
        let reason = format!("{error:#}");
        self.finish_console()?;
        self.host_line(&format!("STOP reason={reason:?}"))?;
        self.state("stopped", None, Some(&reason))
    }
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_updates_are_throttled_but_stop_is_immediate() -> Result<()> {
        let dir = env::temp_dir().join(format!("xnu-host-state-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let mut console = Console::open(Some(dir.join("custom.log")), "test")?;
        let state = dir.join(STATE);
        let phase = || -> Result<String> {
            let value: serde_json::Value = serde_json::from_slice(&fs::read(&state)?)?;
            Ok(value["phase"].as_str().unwrap().to_owned())
        };
        console.state("running", None, None)?;
        assert_eq!(phase()?, "starting");
        console.last_state_write -= STATE_INTERVAL;
        console.state("running", None, None)?;
        assert_eq!(phase()?, "running");
        console.state("running", None, Some("not published"))?;
        assert!(!fs::read_to_string(&state)?.contains("not published"));
        console.state("stopped", None, Some("done"))?;
        assert_eq!(phase()?, "stopped");
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
