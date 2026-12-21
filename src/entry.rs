//! Process start-up shared by the desktop binary and the Android library.
//!
//! `main.rs` keeps the CLI-only switches (replay verification, data check and
//! the spawn probe), then hands the rest here. Android never runs `main`: the
//! cdylib's `android_main` reaches the same start-up through [`run_with_loop`],
//! which takes an event loop already bound to the activity (Android builds the
//! event loop from an `AndroidApp`, which only the JNI-facing crate owns).
//!
//! Both paths must stay in step: whatever a platform needs before the first
//! window (working directory, logging, panic reporting) belongs here, not in
//! `main.rs`, or Android silently skips it.

#[cfg(target_os = "android")]
use anyhow::Context;
use anyhow::Result;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use winit::event_loop::EventLoop;

use crate::app::frontend::launch::{AppLaunchMode, parse_launch_args};

/// Open the file logger, fall back to stderr, and install the panic hook.
///
/// Returns the log file path when a file logger opened. A platform without a
/// writable working directory still gets diagnostics on stderr.
pub fn init_logging() -> Option<PathBuf> {
    // A hidden map-picture run, which the menus start while the game is
    // running, keeps its own log beside the game's.
    let name = if crate::app::map_picture::is_invocation(std::env::args_os().skip(1)) {
        "map-picture"
    } else {
        "ra2"
    };
    let log_path = match crate::util::logging::init_file_logger(name) {
        Ok(path) => {
            eprintln!("Logging to {}", path.display());
            Some(path)
        }
        Err(err) => {
            eprintln!("Failed to initialize file logger: {err}");
            let _ = crate::util::logging::init_stderr_logger("info");
            None
        }
    };

    crate::util::logging::install_panic_hook(
        log_path.as_deref(),
        Some(crate::app::system_dialog::report_panic),
    );

    log_path
}

/// The start-up banner: build identity, compiled capabilities, log location.
pub fn log_banner(log_path: Option<&Path>) {
    log::info!(
        "VERA20k {} starting ({}/{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    // The build two games must share to play together. A release's
    // downloads.yml reads this line from its Linux program for latest.json,
    // and the release's Linux test checks it (docs/en/Networking.md, "Build
    // check").
    log::info!(
        "Multiplayer build: {}",
        crate::app::shell_network_setup::agreement::version()
    );
    log::info!(
        "Phobos support compiled in: {}",
        crate::rules::PHOBOS_ENABLED
    );
    log::info!("NPatch support: in every build, from the game's data");
    log::info!("VeraX support compiled in: {}", crate::rules::VERAX_ENABLED);
    if let Some(path) = log_path {
        log::info!("Log file: {}", path.display());
    }
}

/// Adopt the platform's writable data directory and make it the working
/// directory.
///
/// Android starts every process in `/` with no writable home, so its cdylib
/// calls this before logging opens `logs/`. Everything below that resolves a
/// relative or per-user path — the log directory, `config.toml`, `VERA.INI`,
/// saves and replays — then lands somewhere writable, and the settings folder
/// resolves to this same directory rather than to a `HOME` that does not exist.
#[cfg(target_os = "android")]
pub fn adopt_android_data_dir(dir: &Path) -> Result<()> {
    crate::util::platform_dir::set(dir.to_path_buf());
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create the Android data directory {}", dir.display()))?;
    std::env::set_current_dir(dir)
        .with_context(|| format!("enter the Android data directory {}", dir.display()))?;
    Ok(())
}

/// Run one of the launcher's headless commands (`--version`, `--probe ...`,
/// `--generate-map ...`; docs/en/spawn.md) inside an Android process that never
/// ran `android_main`, such as a launcher shell. `args` are the desktop
/// command line without the program name and `work_dir` is the directory the
/// desktop command would run in: `config.toml` and `VERA.INI` are read from it.
///
/// Returns the JSON line the desktop command prints on stdout, or the message
/// it prints on stderr. No window, event loop, logger or `process::exit`.
/// The working directory and the settings folder are process-wide: the first
/// `work_dir` of the process becomes the settings folder for good
/// (`platform_dir::set`), so a caller passes the same directory every time.
/// Calls are serialized because they move the working directory.
#[cfg(target_os = "android")]
pub fn run_headless_android(args: Vec<OsString>, work_dir: &Path) -> Result<String, String> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::sim::parallel::start_worker_pool();
    adopt_android_data_dir(work_dir).map_err(|error| format!("{error:#}"))?;
    match crate::app::frontend::launch::headless_command(args) {
        Some(result) => result.map_err(|error| format!("{error:#}")),
        None => Err("not a headless command: expected --version, --probe or --generate-map".into()),
    }
}

/// How a run ended: the process status and the fresh start it asked for.
pub struct RunEnd {
    /// The process exit status: 0, or a `-SPAWN` launch's result status.
    status: i32,
    /// The fresh start the Mods page or the edition switch asked for
    /// (`app::restart`); [`finish`] starts it once this copy is gone.
    restart: Option<crate::app::restart::Restart>,
}

impl RunEnd {
    /// A run that leaves with `status` and starts nothing after it.
    fn status(status: i32) -> Self {
        Self {
            status,
            restart: None,
        }
    }
}

/// Desktop start-up: parse the process arguments, then drive a fresh event loop.
///
/// Returns how the run ended, for [`finish`].
pub fn run(app_bundle: bool) -> Result<RunEnd> {
    run_with_args(app_bundle, std::env::args_os().skip(1))
}

fn run_with_args(app_bundle: bool, args: impl IntoIterator<Item = OsString>) -> Result<RunEnd> {
    let (mod_switch, args) = crate::app::mods::take_switch(args.into_iter().collect())?;
    let launch_mode = parse_launch_args(args)?;

    // Help and an invalid switch must work without a display server or an OS
    // event loop, including when called from a non-main thread by a headless
    // command-line tool.
    if let AppLaunchMode::Exit(exit) = launch_mode {
        return Ok(RunEnd::status(print_exit(exit)));
    }

    // gamemd's 1 ms Windows timer period, until the event loop returns.
    let _wall_clock_period = crate::app::match_runtime::frame_pacer::WallClockPeriod::hold();

    // Create the OS event loop. This drives the entire application:
    // window events, input, redraws, lifecycle events.
    let mut builder = EventLoop::builder();
    // A `-SPAWN` test run with its opt-in invisible window (tools/spawn/README.md)
    // and a hidden map-picture run also stay out of the Dock and menu bar.
    #[cfg(target_os = "macos")]
    if matches!(&launch_mode, AppLaunchMode::MapPicture(_))
        || matches!(&launch_mode, AppLaunchMode::Spawn(_))
            && crate::app::App::spawn_hidden_window_requested()
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Prohibited);
    }
    #[cfg(all(target_os = "macos", feature = "video"))]
    if matches!(&launch_mode, AppLaunchMode::ReplayVideo(_)) {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Prohibited);
    }
    let event_loop: EventLoop<()> = builder.build()?;
    // No desktop code reads device events (raw input: `DeviceEvent::MouseMotion` and the
    // like; only the browser's Lock Cursor does, src/web.rs). winit's default delivers them
    // while focused, and on Windows that registers raw mouse input: a mouse polling at 1000 Hz
    // then keeps the message queue from ever draining, and the event loop never reaches
    // `about_to_wait`, where frames and ticks run. Moving the mouse over a match dropped it
    // from 62 FPS and 63 ticks a second to 9 and 0. Without raw input it stays at 62 and 63.
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);

    run_with(launch_mode, app_bundle, event_loop, mod_switch)
}

/// Both exits leave through the same WinMain shutdown (`0x006BE0EB`), which
/// returns 1.
fn print_exit(exit: crate::app::frontend::startup_options::StartupExit) -> i32 {
    let text = crate::app::frontend::startup_options::exit_text(exit);
    if exit == crate::app::frontend::startup_options::StartupExit::InvalidSwitch {
        log::warn!(
            "Invalid option switch: an -X switch had something other than Q after it, so the game did not start."
        );
    }
    println!("{text}");
    1
}

/// Shared start-up once an event loop exists.
///
/// Android passes a loop built from its `AndroidApp`; the desktop passes the one
/// [`run`] built. Everything after this point is platform-neutral. Returns the
/// process exit status: Android starts and ends an app by its own rules, so a
/// fresh start the run asked for is not made.
pub fn run_with_loop(
    launch_mode: AppLaunchMode,
    app_bundle: bool,
    event_loop: EventLoop<()>,
) -> Result<i32> {
    run_with(launch_mode, app_bundle, event_loop, None).map(|end| end.status)
}

/// [`run_with_loop`] for a launcher that hands over an entry, such as an
/// Android shortcut's `mod:<folder>` (`app::mods::launch_entry_switch`).
pub fn run_with_loop_and_entry(
    launch_mode: AppLaunchMode,
    app_bundle: bool,
    event_loop: EventLoop<()>,
    entry: Option<&str>,
) -> Result<i32> {
    let mod_switch = entry.and_then(crate::app::mods::launch_entry_switch);
    run_with(launch_mode, app_bundle, event_loop, mod_switch).map(|end| end.status)
}

/// Prepare the native game worker pool before the game or a CLI mode can simulate.
#[cfg(not(target_arch = "wasm32"))]
pub fn start_game_workers() {
    #[cfg(windows)]
    crate::app::diagnostics::core_load::enable_multicore();
    crate::sim::parallel::start_worker_pool();
}

#[cfg(windows)]
fn sync_probe_lock(mode: &AppLaunchMode) -> anyhow::Result<Option<std::fs::File>> {
    if !matches!(mode, AppLaunchMode::Spawn(_))
        || std::env::var_os("OREO_LUA_SYNC_PROBE").is_none_or(|v| v != "1")
    {
        return Ok(None);
    }
    let work = std::env::current_dir()?.canonicalize()?;
    let trace = std::env::var_os("OREO_LUA_SYNC_LOG").map(std::path::PathBuf::from);
    anyhow::ensure!(
        crate::app::App::spawn_hidden_window_requested()
            && std::env::var("VERA20K_SPAWN_LEAVE_AT_FRAME")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|n| n > 0)
            && trace
                .as_deref()
                .and_then(std::path::Path::parent)
                .and_then(|p| p.canonicalize().ok())
                .as_ref()
                == Some(&work)
            && work.join("Mods/SyncProbe/rules.lua").is_file()
            && std::fs::read_to_string(work.join("config.toml"))?
                .lines()
                .any(|l| l == "settings_dir = \".\""),
        "Lua sync tests require a hidden, isolated spawn directory"
    );
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(work.join(".oreo-sync-probe"))?;
    file.try_lock()?;
    Ok(Some(file))
}

/// Round 71 (D6): unload extension runtimes if any actually loaded.
///
/// `shutdown_runtimes()` logs an `oreo_ext` line even for a no-op; stock runs
/// must stay silent on that target, so only invoke it when a runtime set the
/// capability mask in `load_state`. A configured-but-never-used runtime must
/// not be lazily loaded by teardown.
fn shutdown_extension_runtimes() -> usize {
    if crate::sim::ext_native::hook_capability_mask() != 0 {
        crate::sim::ext_native::shutdown_runtimes()
    } else {
        0
    }
}

/// Best-effort teardown for the early event-loop exits. The panic arm still
/// re-raises its original panic and the error arm still returns its original
/// event-loop error, so a teardown panic is logged and contained as zero.
fn teardown_best_effort(context: &str, teardown: impl FnOnce() -> usize) -> usize {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(teardown)) {
        Ok(runtimes_shut_down) => runtimes_shut_down,
        Err(_) => {
            log::warn!(
                target: "oreo_ext",
                "extension runtime teardown panicked during {context}"
            );
            0
        }
    }
}

/// Round 71 (D6): when `event_loop.run_app` returns its own `Err`, that early
/// exit bypasses `finish_run` and its teardown. Unload the loaded runtimes
/// exactly once, write the same entry log line as the normal exit, and return
/// the original result/error unchanged. A successful loop does neither here;
/// its normal path below owns `finish_run`, teardown and the clean-exit line.
fn finish_event_loop<T, E>(
    result: Result<T, E>,
    teardown: impl FnOnce() -> usize,
) -> Result<T, E> {
    if result.is_err() {
        let runtimes_shut_down = teardown();
        log::info!("VERA20k extension runtimes shut down: {runtimes_shut_down}");
    }
    result
}

fn run_with(
    launch_mode: AppLaunchMode,
    app_bundle: bool,
    event_loop: EventLoop<()>,
    mut mod_switch: Option<crate::app::mods::ModSwitch>,
) -> Result<RunEnd> {
    // Android reaches here without `main`; on the desktop `main` started it.
    #[cfg(not(target_arch = "wasm32"))]
    crate::sim::parallel::start_worker_pool();
    // A player started this launch and may have no console: a failure that
    // ends it shows a message box. Spawn, replay and capture launches come
    // from other programs and scripts, which must never wait on a click.
    if matches!(launch_mode, AppLaunchMode::Interactive(_)) {
        crate::app::system_dialog::enable_fatal_messages();
        // Those messages read in the system's language until the settings
        // folder's choice loads (`initialize`).
        crate::i18n::init(None, None);
    }

    // Callers supplying their own loop share the same exit output. Desktop
    // startup handles this before creating its event loop.
    if let AppLaunchMode::Exit(exit) = launch_mode {
        return Ok(RunEnd::status(print_exit(exit)));
    }

    // Native claims its single-instance gate before it creates a window: a
    // second copy raises and restores the running one and exits, so the two
    // never both write VERA.INI on quit. Capture modes are automation-only and
    // are deliberately left ungated so parallel captures still run —
    // VERA-internal exemption, native has no capture mode.
    // The two hidden sync probes have independent settings directories.
    // Hold a per-directory lock until the event loop and exit writes finish.
    #[cfg(windows)]
    let probe = sync_probe_lock(&launch_mode)?;
    let _instance_guard = match &launch_mode {
        #[cfg(windows)]
        AppLaunchMode::Spawn(_) if probe.is_some() => None,
        AppLaunchMode::Interactive(_) | AppLaunchMode::Spawn(_) | AppLaunchMode::Replay(_) => {
            match crate::util::single_instance::acquire(crate::app::WINDOW_TITLE) {
                crate::util::single_instance::SingleInstance::Acquired(guard) => Some(guard),
                crate::util::single_instance::SingleInstance::AlreadyRunning => {
                    if matches!(
                        &launch_mode,
                        AppLaunchMode::Spawn(_) | AppLaunchMode::Replay(_)
                    ) {
                        anyhow::bail!(
                            "cannot start an external session or replay while another VERA20k instance is running"
                        );
                    }
                    // Recorded gap: native also exits with a success status
                    // here, so a live-smoke harness that only checks the exit
                    // code reads "already running" as a clean run. Anything
                    // asserting on a window must assert on the window.
                    log::info!("VERA20k is already running — raised the existing window");
                    return Ok(RunEnd::status(0));
                }
            }
        }
        _ => None,
    };

    // Create the app and hand control to the event loop.
    // This blocks until the window is closed.
    let mut app: crate::app::App = match launch_mode {
        AppLaunchMode::Exit(_) => {
            unreachable!("a startup exit returned above")
        }
        AppLaunchMode::Interactive(options) => {
            // Pass the parsed process policy to its consumers: options,
            // audio and retained asset ownership.
            log::info!("Retail startup switches: {options:?}");
            let mut app = crate::app::App::new(options);
            if app_bundle {
                app.ask_for_game_folder_first();
            }
            app
        }
        AppLaunchMode::Spawn(options) => crate::app::App::new_spawn(options)?,
        AppLaunchMode::Replay(request) => crate::app::App::new_replay(request),
        #[cfg(feature = "video")]
        AppLaunchMode::ReplayVideo(request) => crate::app::App::new_replay_video(request),
        // A hidden map-picture run is desktop automation the menus start; it
        // watches its parent's lifetime and never reaches Android.
        AppLaunchMode::MapPicture(mut request) => {
            mod_switch = request.take_mod_switch(mod_switch.take())?;
            crate::app::map_picture::watch_lifetime();
            crate::app::App::new_map_picture(request)
        }
        AppLaunchMode::ShellCapture(request) => {
            request.validate_runtime_environment()?;
            crate::app::App::new_shell_capture(request)
        }
        AppLaunchMode::TacticalCapture(request) => {
            request.validate_runtime_environment()?;
            crate::app::App::new_tactical_capture(request)
        }
    };
    app.set_mod_switch(mod_switch);
    app.set_sim_wake(event_loop.create_proxy());
    // A panic skips `exiting`, where the match replay is saved. winit stops
    // its loop and hands the panic back here (macOS and Windows catch it in
    // their callbacks; elsewhere it unwinds straight out), with `app` intact.
    // Save the replay, then let the panic end the process as before.
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        event_loop.run_app(&mut app)
    }));
    let loop_result = match ran {
        Ok(result) => result,
        Err(panic) => {
            // Save the replay while extension state is still live, then make
            // a best-effort teardown before flush/report/resume. `app` stays
            // alive until the unwind, as on the normal path.
            app.save_replay_after_panic();
            let runtimes_shut_down =
                teardown_best_effort("panic unwind", shutdown_extension_runtimes);
            log::info!("VERA20k extension runtimes shut down: {runtimes_shut_down}");
            log::logger().flush();
            // resume_unwind skips the hook: a worker's panic gets its box here.
            crate::app::system_dialog::report_reraised_panic(&*panic);
            std::panic::resume_unwind(panic);
        }
    };
    // Round 71 (D6): an error from `event_loop.run_app` itself is an early
    // exit before `finish_run`. Tear down once here, keep `app` alive until
    // the error returns, and preserve the original event-loop error. `app` is
    // still dropped only on leaving `run_with`, after teardown, exactly as on
    // the normal path.
    finish_event_loop(loop_result, || {
        teardown_best_effort("event-loop error", shutdown_extension_runtimes)
    })?;
    // Written for failed launches too, before the failure returns below.
    let spawn_status = app.finish_spawn_launch();
    // Round 66 (D6): explicit, one-way extension runtime teardown. Round 71
    // shares the mask check with the early exits. Hold
    // `finish_run`'s result so its Ok and Err paths both pass through the
    // shutdown below exactly once, then propagate that result unchanged
    // (status, replay and error-exit behavior are preserved).
    let finished = app.finish_run();
    let runtimes_shut_down = shutdown_extension_runtimes();
    log::info!("VERA20k extension runtimes shut down: {runtimes_shut_down}");
    let restart = finished?;

    log::info!("VERA20k shut down cleanly");
    Ok(RunEnd {
        status: spawn_status.unwrap_or(0),
        restart,
    })
}

/// Flush the log, report a failed launch, and return the process status.
/// A successful shutdown starts the next copy when the Mods page or the
/// edition switch asked.
pub fn finish(result: Result<RunEnd>) -> Result<i32> {
    if let Err(error) = &result {
        log::error!("VERA20k exited with an error: {error:#}");
    }
    log::logger().flush();
    let RunEnd { status, restart } = result?;
    if status == 0
        && let Some(restart) = restart
    {
        crate::app::restart::start_again(restart);
    }
    // docs/en/spawn.md: a `-SPAWN` launch exits with its result's status.
    Ok(status)
}

#[cfg(all(test, tests_root))]
mod tests {
    use super::{finish_event_loop, run_with_args, teardown_best_effort};
    use std::cell::Cell;
    use std::ffi::OsString;

    #[test]
    fn native_help_exits_without_initializing_an_event_loop() {
        // The test runs off the main thread, where constructing an OS event
        // loop would fail even on a machine with a display server.
        // WinMain returns 1 on this path (0x006BE161).
        assert_eq!(
            run_with_args(false, [OsString::from("-h")]).unwrap().status,
            1
        );
        // An invalid `-X` tail leaves the same way (0x0052FB41).
        assert_eq!(
            run_with_args(false, [OsString::from("-XA")])
                .unwrap()
                .status,
            1
        );
    }

    #[test]
    fn event_loop_ok_does_not_teardown_extension_runtimes() {
        let teardown_calls = Cell::new(0);
        let result = finish_event_loop::<u32, &str>(Ok(7), || {
            teardown_calls.set(teardown_calls.get() + 1);
            2
        });
        assert_eq!(result, Ok(7), "a successful loop result is unchanged");
        assert_eq!(
            teardown_calls.get(),
            0,
            "the normal path owns teardown after a successful loop"
        );
    }

    #[test]
    fn event_loop_error_tears_down_once_and_preserves_the_original_error() {
        let teardown_calls = Cell::new(0);
        let result = finish_event_loop::<(), &str>(Err("synthetic event-loop failure"), || {
            teardown_calls.set(teardown_calls.get() + 1);
            1
        });
        assert_eq!(
            result,
            Err("synthetic event-loop failure"),
            "the original event-loop error is returned unchanged"
        );
        assert_eq!(
            teardown_calls.get(),
            1,
            "the early error path tears down exactly once"
        );
    }

    #[test]
    fn teardown_panic_during_an_event_loop_failure_is_contained() {
        let teardown_calls = Cell::new(0);
        let contained = teardown_best_effort("test teardown", || -> usize {
            teardown_calls.set(teardown_calls.get() + 1);
            panic!("synthetic teardown panic");
        });
        assert_eq!(contained, 0, "a panicking teardown reports zero unloaded");
        assert_eq!(teardown_calls.get(), 1, "the teardown is attempted once");

        let result = finish_event_loop::<(), &str>(Err("original loop error"), || {
            teardown_best_effort("test teardown", || -> usize {
                panic!("synthetic teardown panic");
            })
        });
        assert_eq!(
            result,
            Err("original loop error"),
            "a teardown panic must not replace the original loop error"
        );
    }
}
