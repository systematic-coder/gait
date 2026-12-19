//! The one wasmtime engine configuration shared by the runtime (`quickjs.rs`)
//! and the build script (`build.rs`, which `#[path]`-includes this file). Keep
//! this file self-contained: its only import is `wasmtime::Config`.

use wasmtime::Config;

/// Build the wasmtime engine config for this process.
pub(crate) fn engine_config() -> Config {
    // Unix signals, not Mach ports, for guest traps on macOS: wasmtime's Mach-port
    // handler thread aborts the whole process when any signal (e.g. SIGCHLD from a
    // shell step) interrupts it, and Mach ports do not survive fork().
    let mut config = Config::new();
    config.macos_use_mach_ports(false);
    config
}
