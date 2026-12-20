//! Precompiles the pinned QuickJS guest to a wasmtime `.cwasm` artifact at
//! build time, so the runtime can deserialize it instead of compiling it.
//!
//! The output is always written to `$OUT_DIR/guest.cwasm`. On failure it is
//! written empty and a cargo warning is emitted, so the build still succeeds.

#[path = "src/engine_config.rs"]
mod engine_config;

use std::path::PathBuf;

const GUEST_WASM: &str = "guest/gait_codemode_js.wasm";

fn main() {
    println!("cargo:rerun-if-changed={GUEST_WASM}");
    println!("cargo:rerun-if-changed=src/engine_config.rs");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let bytes = match precompile() {
        Ok(bytes) => bytes,
        Err(message) => {
            println!("cargo:warning=failed to precompile {GUEST_WASM}: {message}");
            Vec::new()
        }
    };
    std::fs::write(out_dir.join("guest.cwasm"), bytes).expect("write guest.cwasm");
}

fn precompile() -> Result<Vec<u8>, String> {
    let wasm = std::fs::read(GUEST_WASM).map_err(|e| e.to_string())?;
    let engine =
        wasmtime::Engine::new(&engine_config::engine_config()).map_err(|e| e.to_string())?;
    engine.precompile_module(&wasm).map_err(|e| e.to_string())
}
