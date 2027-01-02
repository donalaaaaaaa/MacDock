//! Shared multi-process runtime primitives for the MacDock suite:
//! - Single-instance Named Pipe IPC (`pipe`)
//! - Safe-Mode (`SM_CLEANBOOT`) & crash-loop `BootGuard` (`safety`)
//! - Write-ahead atomic registry `RestoreManifest` (`restore`)
//! - Safe L2 Task Manager IFEO takeover & atomic recovery (`ifeo`)
//! - Safe HKCU Directory/Drive L2 Explorer takeover & atomic recovery (`explorer_l2`)

pub mod explorer_l2;
pub mod ifeo;
pub mod pipe;
pub mod restore;
pub mod safety;

pub use explorer_l2::{ExplorerL2DisableReport, ExplorerL2Error};
