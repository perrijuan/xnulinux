#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("xnu-host requires Linux x86-64");

mod abi;
pub mod console;
mod disk;
mod host;
pub mod kernel;
mod rebase;
mod serial;
pub mod smoke;
