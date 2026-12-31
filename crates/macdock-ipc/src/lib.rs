//! Shared multi-process runtime primitives for the MacDock suite:
//! - Single-instance Named Pipe IPC (`pipe`)
//! - Safe-Mode (`SM_CLEANBOOT`) & crash-loop `BootGuard` (`safety`)
//! - Write-ahead atomic registry `RestoreManifest` (`restore`)

pub mod pipe;
pub mod restore;
pub mod safety;
