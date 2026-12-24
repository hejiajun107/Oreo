//! VERA20k — entry point.
//!
//! Runs the CLI-only switches (replay verification, retail data check, language
//! file check, the version, the headless spawn probe and random-map file), then delegates
//! start-up to [`vera20k::entry`], which owns the logging, panic reporting and
//! event-loop work. Android has no `main`; its cdylib (the `vera20k-android` crate in
//! `android/`) reaches the same start-up through `entry::run_with_loop`.
//!
//! Module declarations live in lib.rs so integration tests can import them.

// Release games are GUI applications. Keep the console for development builds;
// the file logger below retains diagnostics when Windows supplies no console.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use anyhow::Result;
use std::process::ExitCode;

// On Windows the game allocates through mimalloc instead of the process heap
// (Cargo.toml, "Windows memory allocator"). Only this program: the tools and
// the tests keep the system allocator.
#[cfg(windows)]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<ExitCode> {
    // Return through the platform runtime so Windows runs the C runtime's
    // shutdown hooks, including LLVM's profile writer.
    let status = u8::try_from(run()?)?;
    Ok(ExitCode::from(status))
}

fn run() -> Result<i32> {
    // Integrated-checkout canonical read-model provider (RFC 0002 S2): install
    // the extension-layer adapter once before any runtime host table is built.
    // The core crate has no dependency on this adapter; stock builds without a
    // loaded extension never invoke the appended callback.
    oreo_ext_readmodel_host::install();
    #[cfg(vera20k_pgo_train)]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--pgo-train") {
        vera20k_core::run_pgo_training(std::env::args().skip(2)).map_err(anyhow::Error::msg)?;
        return Ok(0);
    }
    // Before any switch below simulates: the pool's workers take simulation
    // items and need the game's stack (`sim::parallel::worker_pool`).
    #[cfg(not(target_arch = "wasm32"))]
    vera20k::entry::start_game_workers();
    if let Some(result) =
        vera20k::app::frontend::launch::try_replay_verify(std::env::args_os().skip(1))
    {
        return result;
    }
    if let Some(result) =
        vera20k::app::frontend::launch::try_game_data_check(std::env::args_os().skip(1))
    {
        return result;
    }
    if let Some(result) =
        vera20k::app::frontend::launch::try_language_check(std::env::args_os().skip(1))
    {
        return result;
    }
    // docs/en/spawn.md "Version": this build's version; JSON on stdout.
    if let Some(result) = vera20k::app::frontend::launch::try_version(std::env::args_os().skip(1)) {
        return result;
    }
    // docs/en/spawn.md: headless launch compatibility probe; JSON on stdout.
    if let Some(result) = vera20k::app::frontend::launch::try_probe(std::env::args_os().skip(1)) {
        return result;
    }
    // docs/en/spawn.md "Random maps": headless random-map file; JSON on stdout.
    if let Some(result) =
        vera20k::app::frontend::launch::try_generate_map(std::env::args_os().skip(1))
    {
        return result;
    }
    // A launch from the macOS app bundle or the Linux AppImage works in the
    // app's data folder. Enter it before the logger opens logs/ there.
    let app_bundle = vera20k::app::app_bundle::enter_data_folder();
    let log_path = vera20k::entry::init_logging();
    vera20k::entry::log_banner(log_path.as_deref());

    vera20k::entry::finish(vera20k::entry::run(app_bundle))
}
