use embed_manifest::manifest::{DpiAwareness, HeapType};
use embed_manifest::{embed_manifest, new_manifest};
use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let target = env::var("TARGET").unwrap_or_default();
        if !target.starts_with("x86_64-pc-windows-gnu") {
            let manifest = new_manifest("MacDock.FileExplorer")
                .heap_type(HeapType::SegmentHeap)
                .dpi_awareness(DpiAwareness::PerMonitorV2);
            embed_manifest(manifest).expect("embed PerMonitorV2 manifest");
        }
    }
}
