use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};

pub(crate) const MAX_TRANSFER: u64 = 1024 * 1024;

pub(crate) struct Disk {
    file: File,
    pub size: u64,
    pub writable: bool,
}

impl Disk {
    pub(crate) fn open(path: &Path, writable: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("open disk image {}", path.display()))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() >= 512 && metadata.len().is_multiple_of(512),
            "disk image must be a regular file of whole 512-byte sectors"
        );
        Ok(Self {
            file,
            size: metadata.len(),
            writable,
        })
    }

    pub(crate) fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<usize> {
        let len = (bytes.len() as u64).min(self.size.saturating_sub(offset)) as usize;
        if len == 0 {
            return Ok(0);
        }
        self.file.read_at(&mut bytes[..len], offset)
    }

    pub(crate) fn write(&self, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if offset > self.size || bytes.len() as u64 > self.size - offset {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let count = self.file.write_at(bytes, offset)?;
        if count != 0 {
            self.file.sync_data()?;
        }
        Ok(count)
    }
}
