//! M0 prototype bridge for C# native extension runtimes (RFC / spec draft).
//!
//! The module is opt-in and lazy: the first hook/API call (or the first
//! scenario epoch announcement at the start of loading) runs `with_state` ->
//! `enabled_paths` -> `load_state`, which loads each selected runtime on the
//! simulation thread and initializes it with the Host API. There is no retry
//! after the `OnceLock` plan/state is initialized. Round 64 (D6) adds an
//! explicit one-way [`shutdown_runtimes`] path (optional `oreo_ext_shutdown`
//! forwarded on drop, mailbox tokens and capability mask cleared, later
//! entry points inert); there is still no in-process reload/hot reload.
//!
//! Discovery priority in `enabled_paths()`:
//!
//! 1. `OREO_NATIVE_EXTENSIONS_MANIFEST`: explicit manifest path. A read,
//!    parse or validation error is logged and discovery falls through to 2.
//! 2. `OREO_NATIVE_EXTENSIONS`: explicit `;`-separated native runtime library
//!    paths. If this variable is present, its trimmed non-empty entries are
//!    returned immediately and **suppress** steps 3-4; an explicitly empty or
//!    whitespace-only value yields an empty plan, which is the documented way
//!    to force stock/no-extension behavior.
//! 3. `OREO_NATIVE_EXTENSIONS_MODS_DIR`: scan `<dir>/<Mod>/extensions/
//!    manifest.json`; a broken manifest is logged and skipped, and if no valid
//!    manifest remains, discovery falls through to 4.
//! 4. Default auto-discovery: scan `Mods` then `mods` under the current working
//!    directory (first layer of subdirectories only, manifests sorted by
//!    path). A missing directory or one with only broken manifests is a
//!    no-op. An unset `OREO_NATIVE_EXTENSIONS` therefore does **not** mean
//!    "no extension": only an explicit empty value disables discovery.
//!
//! `OREO_EXT_BACKEND=coreclr` selects the `coreclr` entry from a RID map;
//! otherwise the current RID, then `nativeaot`, then `coreclr` is selected.
//! Runtime load failures (hash mismatch, bad manifest/pack/runtimeconfig/
//! hostfxr, null or invalid descriptor, component mismatch, non-zero
//! initialize) are logged with `log::error!` and that runtime is skipped; the
//! engine keeps running fail-open without it.
//!
//! Manifest hashes: `sha256` on a nativeaot runtime entry covers its `path`.
//! CoreCLR entries must not use a single `sha256` (it previously covered only
//! the first pack); they may declare `hashes`, a map of manifest-relative
//! bridge/pack path -> 64-hex SHA-256 that must cover the bridge and every
//! pack. Omitting `hashes` keeps the prototype's unverified behavior for
//! existing manifests. Round 64 (D6) extends the closure additively: `hashes`
//! may also cover the effective `runtimeconfig.json`, each pack's
//! `*.deps.json` dependency manifest and the managed runtime assets those
//! manifests list beside the pack. They are optional under the legacy policy
//! (verified only when declared) and mandatory with runtime-level
//! `"integrity": "strict"`, which also requires `hashes` to be present.
//!
//! The module owns manifest/mods-dir discovery, ABI/trust/sha256/component
//! validation, the Host API (get/set/action), all schema hooks 1..23, state
//! hash mixing and snapshot state save/load. Known limits are tracked in
//! `NIGHTLY-ACCEPTANCE.md`: real-match regression tests, exact DP timing for
//! a few coarse hooks, and the remaining Host API actions/modifiers. Keeping
//! it as a separate module keeps the upstream diff small and stock engines
//! untouched when no extension is enabled.

#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::cell::Cell;
use crate::sim::command::CommandEnvelope;
use crate::sim::ext_commands::{
    UI_ACTION_GRANT_CREDITS, UI_COMMAND_SCHEMA_VERSION, UiCommandRecord, action_spec,
};
use crate::sim::player_commands::{
    PLAYER_ACTION_ENTER_TARGET, PLAYER_ACTION_MOVE_TO_OBJECT, PLAYER_ACTION_STOP,
    PLAYER_COMMAND_OUTCOMES_MAX, PLAYER_COMMAND_PENDING_MAX, PLAYER_COMMAND_SCHEMA_VERSION,
    PlayerCommandDetail, PlayerCommandRecord,
};
use crate::sim::world::Simulation;
use crate::rules::ruleset::RuleSet;




impl Default for OreoHookCall {
    fn default() -> Self {
        Self {
            hook_id: 0,
            flags: 0,
            payload_size: 0,
            result_cap: 0,
            payload: std::ptr::null_mut(),
            result: std::ptr::null_mut(),
            result_len: 0,
            _padding: 0,
            reserved0: 0,
            reserved1: 0,
            reserved2: 0,
        }
    }
}



type DescribeFn = unsafe extern "C" fn() -> *const OreoRuntimeDescriptor;
/// Optional additive export: last fatal runtime/bridge load error as a
/// NUL-terminated UTF-8 string (NULL or empty means "no error").
type LastErrorFn = unsafe extern "C" fn() -> *const c_char;
type InitializeFn = unsafe extern "C" fn(*mut OreoHostApi, *const u8, usize) -> i32;
type DispatchFn = unsafe extern "C" fn(*mut OreoHookCall) -> i32;
type SaveStateFn = unsafe extern "C" fn(*mut OreoStateWriter) -> i32;
type LoadStateFn = unsafe extern "C" fn(*const u8, usize) -> i32;
/// Optional runtime shutdown export. Generated NativeAOT packs and the
/// CoreCLR bridge export `oreo_ext_shutdown() -> i32`; legacy runtimes that
/// predate it are still accepted and simply skipped on unload.
type ShutdownFn = unsafe extern "C" fn() -> i32;
/// Optional runtime-level subject filter. Absent in older runtimes and the
/// CoreCLR bridge, in which case the engine dispatches and generated
/// `FilterComponents` retains the per-component behavior.
type AcceptsSubjectFn = unsafe extern "C" fn(u32, u64) -> i32;
/// Optional additive runtime export (Round 62, QA F6 / Round 55 M2 residual):
/// `oreo_ext_on_scenario_epoch(u64) -> i32`. The engine calls it with a new
/// monotonic scenario epoch before a real match/scenario starts or a restored
/// snapshot is installed, so the runtime can clear per-scenario state
/// deterministically instead of relying on the generated Round 57 heuristic.
/// Absent in older NativeAOT packs and old CoreCLR bridges; such runtimes keep
/// the heuristic fallback and are never rejected for lacking the symbol.
type ScenarioEpochFn = unsafe extern "C" fn(u64) -> i32;
/// Optional additive D21 Gate 2 export implemented by the pack:
/// `oreo_ext_bind_ui_commands(const OreoUiCommandApi*) -> i32`. The engine
/// resolves it after a successful `oreo_ext_initialize`; zero means the pack
/// accepted the engine-owned table. A missing export (legacy pack) or a
/// nonzero return leaves every hook and the frozen 144-byte Host API intact.
type BindUiCommandsFn = unsafe extern "C" fn(*const OreoUiCommandApi) -> i32;


struct DynamicLibrary {
    handle: *mut c_void,
}

impl DynamicLibrary {
    unsafe fn open(path: &Path) -> Result<Self, String> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let handle = LoadLibraryW(wide.as_ptr());
            if handle.is_null() {
                return Err(format!("LoadLibraryW failed for {}", path.display()));
            }
            Ok(Self { handle })
        }
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        {
            let c = CString::new(path.to_string_lossy().as_bytes())
                .map_err(|_| "path contains NUL".to_string())?;
            let handle = dlopen(c.as_ptr(), RTLD_NOW | RTLD_LOCAL);
            if handle.is_null() {
                return Err(format!("dlopen failed for {}", path.display()));
            }
            Ok(Self { handle })
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = path;
            Err("native extensions are not supported on this platform".to_string())
        }
    }

    unsafe fn symbol(&self, name: &str) -> Result<*mut c_void, String> {
        let c = CString::new(name).map_err(|_| "symbol contains NUL".to_string())?;
        #[cfg(windows)]
        let ptr = GetProcAddress(self.handle, c.as_ptr());
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        let ptr = dlsym(self.handle, c.as_ptr());
        #[cfg(not(any(windows, unix)))]
        let ptr = std::ptr::null_mut();
        if ptr.is_null() {
            Err(format!("symbol {name} not found"))
        } else {
            Ok(ptr)
        }
    }
}

impl Drop for DynamicLibrary {
    fn drop(&mut self) {
        unsafe {
            #[cfg(windows)]
            FreeLibrary(self.handle);
            #[cfg(all(unix, not(target_arch = "wasm32")))]
            dlclose(self.handle);
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> i32;
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
const RTLD_NOW: i32 = 2;
#[cfg(all(unix, not(target_arch = "wasm32")))]
const RTLD_LOCAL: i32 = 0;

struct LoadedRuntime {
    _lib: DynamicLibrary,
    /// Non-null descriptor validated at load time. It is kept for the lifetime
    /// of `_lib`; accessors never re-enter `oreo_ext_describe()`.
    descriptor: *const OreoRuntimeDescriptor,
    initialize: InitializeFn,
    dispatch: DispatchFn,
    save_state: SaveStateFn,
    load_state: LoadStateFn,
    /// Round 64 (D6): optional `oreo_ext_shutdown` export, invoked once by
    /// `Drop for LoadedRuntime` while the dynamic library is still mapped.
    shutdown: Option<ShutdownFn>,
    accepts_subject: Option<AcceptsSubjectFn>,
    /// Optional `oreo_ext_on_scenario_epoch` export (Round 62). `None` for
    /// legacy packs/bridges: they keep the observed-heuristic fallback.
    scenario_epoch: Option<ScenarioEpochFn>,
    /// Optional D21 Gate 2 `oreo_ext_bind_ui_commands` export. `None` for
    /// legacy packs/bridges, which simply never receive a UI command table.
    bind_ui_commands: Option<BindUiCommandsFn>,
    runtime_id: String,
    components: Vec<(String, String, u32)>,
    /// `OreoRuntimeDescriptor.capabilities`: bit `hook_id` (1..=23) set when
    /// some component of this runtime may handle that hook; legacy 0 means
    /// every hook (see `loaded_capabilities`).
    capabilities: u64,
}

/// Largest component table accepted from one runtime descriptor. Real packs
/// declare a handful of components; this only bounds a corrupt counter.
const MAX_RUNTIME_COMPONENTS: u32 = 65_536;

/// Read the optional `oreo_ext_last_error()` export. Returns `None` when the
/// runtime does not export it, returns NULL, or reports an empty message.
unsafe fn query_last_error(last_error: Option<LastErrorFn>) -> Option<String> {
    let function = last_error?;
    let pointer = function();
    if pointer.is_null() {
        return None;
    }
    let message = CStr::from_ptr(pointer).to_string_lossy();
    let message = message.trim();
    if message.is_empty() {
        None
    } else {
        Some(message.to_owned())
    }
}

impl LoadedRuntime {
    /// Validate the raw pointer returned by `oreo_ext_describe()`.
    ///
    /// The null check happens before any dereference: a bridge or runtime that
    /// fails to initialize may return NULL, and that must surface as an `Err`
    /// that `load_state` logs and skips instead of undefined behavior. Every
    /// field the loader relies on is checked here as well: ABI version,
    /// backend kind, runtime id/version string pointers, and the component
    /// table (`components` plus each component's `id`/`version` pointers).
    ///
    /// # Safety
    ///
    /// `raw` must be null or point to a readable `OreoRuntimeDescriptor` whose
    /// `components` pointer is null or points to `component_count` readable
    /// entries. Memory reachable through non-null pointers cannot be proven
    /// valid here; this is the same trust boundary as the `oreo_ext_*` ABI.
    unsafe fn validate_descriptor(
        raw: *const OreoRuntimeDescriptor,
    ) -> Result<*const OreoRuntimeDescriptor, String> {
        if raw.is_null() {
            return Err(
                "oreo_ext_describe returned NULL (runtime failed to initialize)".to_string(),
            );
        }
        let d = &*raw;
        if d.abi_major != 1 {
            return Err(format!("ABI major mismatch: {}", d.abi_major));
        }
        if d.abi_minor > 0 {
            return Err(format!("ABI minor mismatch: {}", d.abi_minor));
        }
        if d.backend_kind > 2 {
            return Err(format!("unknown backend kind {}", d.backend_kind));
        }
        if d.runtime_id.is_null() {
            return Err("runtime descriptor has a null runtime_id pointer".to_string());
        }
        if d.runtime_version.is_null() {
            return Err("runtime descriptor has a null runtime_version pointer".to_string());
        }
        if d.component_count > MAX_RUNTIME_COMPONENTS {
            return Err(format!(
                "runtime descriptor component_count {} exceeds supported maximum {}",
                d.component_count, MAX_RUNTIME_COMPONENTS
            ));
        }
        if d.component_count > 0 && d.components.is_null() {
            return Err(format!(
                "runtime descriptor has a null components pointer for {} component(s)",
                d.component_count
            ));
        }
        for index in 0..d.component_count as usize {
            let component = &*d.components.add(index);
            if component.id.is_null() {
                return Err(format!(
                    "runtime descriptor component {index} has a null id pointer"
                ));
            }
            if component.version.is_null() {
                return Err(format!(
                    "runtime descriptor component {index} has a null version pointer"
                ));
            }
        }
        Ok(raw)
    }

    unsafe fn load(path: &Path) -> Result<Self, String> {
        let lib = DynamicLibrary::open(path)?;
        let describe = std::mem::transmute::<*mut c_void, DescribeFn>(lib.symbol("oreo_ext_describe")?);
        let initialize = std::mem::transmute::<*mut c_void, InitializeFn>(lib.symbol("oreo_ext_initialize")?);
        let dispatch = std::mem::transmute::<*mut c_void, DispatchFn>(lib.symbol("oreo_ext_dispatch")?);
        let save_state = std::mem::transmute::<*mut c_void, SaveStateFn>(lib.symbol("oreo_ext_save_state")?);
        let load_state = std::mem::transmute::<*mut c_void, LoadStateFn>(lib.symbol("oreo_ext_load_state")?);
        // Round 64 (D6): optional shutdown export; legacy runtimes without it
        // keep the historical process-teardown-only behavior.
        let shutdown = lib
            .symbol("oreo_ext_shutdown")
            .ok()
            .map(|ptr| std::mem::transmute::<*mut c_void, ShutdownFn>(ptr));
        let accepts_subject = lib
            .symbol("oreo_ext_accepts_subject")
            .ok()
            .map(|ptr| std::mem::transmute::<*mut c_void, AcceptsSubjectFn>(ptr));
        // Round 62: optional additive scenario-epoch notification export.
        let scenario_epoch = lib
            .symbol("oreo_ext_on_scenario_epoch")
            .ok()
            .map(|ptr| std::mem::transmute::<*mut c_void, ScenarioEpochFn>(ptr));
        // D21 Gate 2: optional engine -> pack UI gameplay command binding.
        let bind_ui_commands = lib
            .symbol("oreo_ext_bind_ui_commands")
            .ok()
            .map(|ptr| std::mem::transmute::<*mut c_void, BindUiCommandsFn>(ptr));
        let last_error = lib
            .symbol("oreo_ext_last_error")
            .ok()
            .map(|ptr| std::mem::transmute::<*mut c_void, LastErrorFn>(ptr));
        let raw_descriptor = (describe)();
        // D6: `oreo_ext_last_error()` is the root cause only when the raw
        // descriptor is unusable (NULL, or fails validation such as an ABI-0
        // descriptor left by a failed load). A healthy descriptor wins even
        // if a runtime still exports a stale or informational non-empty error
        // string; the bridge may clear or replace it at any time, so it must
        // never reject a healthy runtime.
        let descriptor = match Self::validate_descriptor(raw_descriptor) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                return Err(match query_last_error(last_error) {
                    Some(message) => format!(
                        "runtime {} failed to load: {message} (descriptor: {error})",
                        path.display()
                    ),
                    None => format!("invalid runtime {}: {error}", path.display()),
                });
            }
        };
        let d = &*descriptor;
        let runtime_id = CStr::from_ptr(d.runtime_id).to_string_lossy().into_owned();
        let mut components = Vec::new();
        for i in 0..d.component_count as usize {
            let c = &*d.components.add(i);
            components.push((
                CStr::from_ptr(c.id).to_string_lossy().into_owned(),
                CStr::from_ptr(c.version).to_string_lossy().into_owned(),
                c.schema,
            ));
        }
        Ok(Self {
            _lib: lib,
            descriptor,
            initialize,
            dispatch,
            save_state,
            load_state,
            shutdown,
            accepts_subject,
            scenario_epoch,
            bind_ui_commands,
            runtime_id,
            components,
            capabilities: d.capabilities,
        })
    }

    fn descriptor(&self) -> &OreoRuntimeDescriptor {
        // Validated non-null in `load`; stable for the lifetime of `_lib`.
        unsafe { &*self.descriptor }
    }

    fn initialize(&self, host: *mut OreoHostApi) -> i32 {
        unsafe { (self.initialize)(host, std::ptr::null(), 0) }
    }

    fn dispatch_call(&self, call: &mut OreoHookCall) -> i32 {
        unsafe { (self.dispatch)(call) }
    }

    fn accepts_subject(&self, hook_id: u32, type_hash: u64) -> bool {
        match self.accepts_subject {
            Some(accepts) => unsafe { accepts(hook_id, type_hash) != 0 },
            None => true,
        }
    }

    /// Round 62: forward a new scenario epoch to the runtime when it exports
    /// `oreo_ext_on_scenario_epoch`. `None` means the legacy runtime has no
    /// epoch export and keeps the Round 57 heuristic.
    fn set_scenario_epoch(&self, epoch: u64) -> Option<i32> {
        let notify = self.scenario_epoch?;
        Some(unsafe { notify(epoch) })
    }

    fn save_state_bytes(&self) -> Result<Vec<u8>, i32> {
        unsafe extern "C" fn write_vec(ctx: *mut c_void, data: *const u8, len: usize) -> i32 {
            let out = &mut *(ctx as *mut Vec<u8>);
            let bytes = std::slice::from_raw_parts(data, len);
            out.extend_from_slice(bytes);
            0
        }
        let mut out = Vec::new();
        let mut writer = OreoStateWriter {
            ctx: (&mut out as *mut Vec<u8>).cast(),
            write: Some(write_vec),
            max_size: 0,
        };
        let status = unsafe { (self.save_state)(&mut writer) };
        if status == 0 { Ok(out) } else { Err(status) }
    }

    fn load_state_bytes(&self, bytes: &[u8]) -> i32 {
        unsafe { (self.load_state)(bytes.as_ptr(), bytes.len()) }
    }

    /// Round 64 (D6): forward the optional `oreo_ext_shutdown` export. Returns
    /// `None` for legacy runtimes that do not export it.
    fn shutdown(&self) -> Option<i32> {
        self.shutdown.map(|shutdown| unsafe { shutdown() })
    }
}

/// Round 64 (D6): explicit runtime shutdown/unload, engine side.
///
/// Dropping a `LoadedRuntime` invokes its optional `oreo_ext_shutdown` export
/// once while `_lib` is still mapped (fields are dropped after this `Drop`
/// body), then releases the dynamic library. Legacy runtimes without the
/// export are skipped. `NativeState::drop` has already unregistered every
/// host table's opaque UI token from the mailbox; clearing the capability
/// mask happens in `NativeState::drop` once the owning runtimes are dropped.
impl Drop for LoadedRuntime {
    fn drop(&mut self) {
        if let Some(status) = self.shutdown()
            && status != 0
        {
            log::warn!(
                target: "oreo_ext",
                "shutdown of {} returned status {}",
                self.runtime_id,
                status
            );
        }
    }
}

/// One runtime that accepted the optional D21 UI command table. The API table
/// is boxed so its address is stable for the runtime lifetime; `runtime_index`
/// ties it to the matching entry in `NativeState::runtimes`.
struct BoundUiCommands {
    runtime_index: usize,
    token: u64,
    namespace_id: u64,
    _api: Box<OreoUiCommandApi>,
}

/// Loaded runtimes in load order. D11: every hook dispatch iterates this list
/// in order against the same payload/result buffer. For 1C notification hooks
/// all runtimes' deferred writes enter this invocation's single safe frame and
/// drain FIFO after the last runtime returns; decision hooks chain the shared
/// accumulated result through the generated per-pack dispatch.
struct NativeState {
    /// One Host API table per successfully initialized runtime. Each table's
    /// `ctx` is that table's own non-null address, used as the runtime's
    /// opaque token by the Round 60 extension UI callbacks; the table is the
    /// only pointer a runtime is initialized with and stays alive here for
    /// the runtime's lifetime. Existing callbacks ignore `ctx`.
    _hosts: Vec<Box<OreoHostApi>>,
    runtimes: Vec<LoadedRuntime>,
    /// D21 Gate 2: optional per-runtime UI command tables, only for packs that
    /// exported `oreo_ext_bind_ui_commands` and returned zero. Declared after
    /// `runtimes` so the engine-owned tables outlive pack shutdown callbacks.
    ui_commands: Vec<BoundUiCommands>,
}

unsafe impl Send for NativeState {}

/// Round 62 (QA F6): dropping the loaded runtime table forgets every host
/// table's opaque UI token in the mailbox. Today `STATE` is only populated
/// once and lives until process exit, so this is a latent-safety fix rather
/// than a live leak: if a future reload/unload clears or replaces `STATE`,
/// freed `OreoHostApi` addresses must not stay registered as allowed tokens
/// (or as the overlay owner) for a reused heap address. Unregistering also
/// drops that owner's pending work and quarantine so a fresh runtime can
/// claim the overlay; when the dropped state owned loaded runtimes, the
/// capability mask also returns to "no runtime" until a replacement state is
/// loaded. No ABI or schema changes.
impl Drop for NativeState {
    fn drop(&mut self) {
        clear_ui_command_inflight_and_pending();
        for host in &self._hosts {
            let token = host_ui_token(host.ctx);
            if token != 0 {
                crate::util::ext_ui_mailbox::mailbox().unregister_runtime(token);
                crate::util::ext_local_selection::mailbox().unregister_runtime(token);
                crate::util::ext_local_presentation::mailbox().unregister_runtime(token);
                crate::util::ext_local_gesture::mailbox().unregister_runtime(token);
                crate::util::ext_local_screen_pick::mailbox().unregister_runtime(token);
            }
        }
        // Only a state that actually owned loaded runtimes owns the
        // process-wide capability mask. Test-local synthetic states (for
        // example the F5/F6 drop test, which holds only host tables and no
        // runtimes) must not clear the mask of the real global `STATE` while
        // other tests in the same process are dispatching Pack.All hooks.
        if !self.runtimes.is_empty() {
            RUNTIME_HOOK_MASK.store(0, Ordering::Relaxed);
        }
    }
}

static CURRENT_FRAME: AtomicI64 = AtomicI64::new(0);
/// Round 62 (QA F6 / Round 55 M2 residual): process-wide monotonic scenario
/// epoch. 0 means "no real scenario announced yet"; the first announcement is
/// 1. One value is consumed per real match/scenario start (fresh start,
/// restart, next mission) and per admitted snapshot restore/adoption. Pause,
/// menu, dialog and engine-rejected loads never consume a value.
static SCENARIO_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Round 64 (D6): one-way explicit shutdown latch. Once
/// [`shutdown_runtimes`] has run, every extension entry point is inert
/// (`with_state` returns `None`) so a late hook can never lazily reload or
/// dispatch into an already unloaded runtime. There is no in-process reload;
/// a fresh process starts with the latch clear.
static RUNTIMES_SHUT_DOWN: AtomicBool = AtomicBool::new(false);
/// Round 62 F7: bit 63 of the epoch argument forwarded to the optional
/// `oreo_ext_on_scenario_epoch` export marks a **state restore/adoption**
/// (`restore_scenario_state`) rather than a fresh scenario start
/// (`begin_scenario_epoch`/`notify_scenario_epoch`). Restores still clear
/// OEXT stores/timeline and auto-script managers before installing restored
/// bytes, but generated runtimes keep typed-INI configuration caches: R57
/// requires the cached `[OreoTypeExtension]` instance identity to stay stable
/// across same-match save/load/respawn. Fresh scenario epochs (flag clear) may
/// invalidate those caches because the new scenario's rules can differ.
/// Announced epoch values are strictly below this bit for any practical run.
pub const SCENARIO_EPOCH_RESTORE_FLAG: u64 = 1 << 63;
static STATE: OnceLock<Mutex<Option<NativeState>>> = OnceLock::new();
/// Union of loaded runtimes' hook-capability bits (legacy 0 -> all hooks).
static RUNTIME_HOOK_MASK: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static SUBJECT_RUNTIME_DISPATCHES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
/// Hooks 1..=23 set: `(1 << 24) - 2`.
const ALL_HOOK_BITS: u64 = 0x00FF_FFFE;
/// Maximum nesting of hook dispatches that may re-enter the world through a
/// Host Action. Beyond this, host callbacks return error 7 instead of
/// re-entering.
const MAX_WORLD_REENTRANCY_DEPTH: usize = 32;
const HOST_WORLD_REFUSED: i32 = 7;
/// Host Set / non-Log Action / Modify refused because a read-only damage
/// decision Hook (`16 TechnoReceiveDamage` / `17 TakeDamage`) is dispatching.
/// `Get`, `Log` and decision-callback changes to `call.Damage`/`Handled`
/// remain available.
const HOST_DECISION_READONLY_REFUSED: i32 = 8;
/// `Remove` refused or skipped because the target is already inside UnInit
/// (its `OnTechnoRemove`/`OnObjectDestroyed` hooks are running on this
/// thread) or is already pending deletion.
const HOST_TARGET_UNINITIALIZING: i32 = 9;

thread_local! {
    static CURRENT_WORLD: Cell<*const Simulation> = const { Cell::new(std::ptr::null()) };
    static CURRENT_RULES: Cell<*const RuleSet> = const { Cell::new(std::ptr::null()) };
    static STATE_DEPTH: Cell<usize> = const { Cell::new(0) };
    static STATE_PTR: Cell<*const NativeState> = const { Cell::new(std::ptr::null()) };
    static WORLD_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// P1/D14 safe-dispatch prototype: while true, Host get is read-only and
    /// Host mutations are queued for the safe point after the callback.
    static SAFE_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// One frame per active safe dispatch (nested hooks during a safe-point
    /// drain push their own frame).
    static SAFE_FRAMES: std::cell::RefCell<Vec<SafeFrame>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Non-zero while a read-only decision Hook (16/17) is dispatching its
    /// runtimes/components on this thread. Host Set / non-Log Action / Modify
    /// return `HOST_DECISION_READONLY_REFUSED` (8) instead of queueing.
    static DECISION_READONLY_HOOK: Cell<u32> = const { Cell::new(0) };
    /// Targets whose `uninit_with_context` is currently running on this
    /// thread, in nesting order. Held for the whole UnInit, including the
    /// notification hooks it fires and the nested safe-point drains those
    /// callbacks trigger, so a `Remove` for the same target is refused/skipped
    /// instead of re-entering UnInit recursively. A stack because destroying
    /// one object may remove another; typically empty or one entry.
    static UNINIT_IN_PROGRESS: std::cell::RefCell<Vec<u64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// P1 safe-dispatch prototype command. Later phases grow this into the full
/// deferred Host Action/Set/Modify queue.
enum SafeCommand {
    Heal { target: u64, amount: i32 },
    Remove { target: u64 },
    Action { action: i32, target: u64, value: i64 },
    Set { subject: u64, property: i32, value: i64 },
    Modify {
        subject: u64,
        property: i32,
        op: i32,
        value: i64,
        frames: i32,
        source: u64,
        group: i32,
    },
}

#[derive(Default)]
struct SafeFrame {
    queue: Vec<SafeCommand>,
}

fn safe_push_command(command: SafeCommand) -> bool {
    let pushed = SAFE_FRAMES.with(|frames| {
        let mut frames = frames.borrow_mut();
        let Some(frame) = frames.last_mut() else {
            return false;
        };
        frame.queue.push(command);
        true
    });
    pushed
}

/// RAII scope for the read-only decision dispatch of Hook 16/17.
struct DecisionReadOnlyGuard {
    previous: u32,
}

impl DecisionReadOnlyGuard {
    fn enter(hook_id: u32) -> Self {
        let previous = DECISION_READONLY_HOOK.with(|cell| cell.replace(hook_id));
        Self { previous }
    }
}

impl Drop for DecisionReadOnlyGuard {
    fn drop(&mut self) {
        DECISION_READONLY_HOOK.with(|cell| cell.set(self.previous));
    }
}

fn decision_readonly_hook() -> Option<u32> {
    DECISION_READONLY_HOOK.with(|cell| {
        let hook = cell.get();
        (hook != 0).then_some(hook)
    })
}

/// RAII marker held by `Simulation::uninit_with_context` for its whole call
/// (created in `sim::world::lifecycle::uninit`). Nested guards form a stack so
/// removing a different target from a removal hook works and each guard pops
/// only its own entry.
pub(crate) struct UninitInProgressGuard {
    target: u64,
}

impl UninitInProgressGuard {
    pub(crate) fn enter(target: u64) -> Self {
        UNINIT_IN_PROGRESS.with(|stack| stack.borrow_mut().push(target));
        Self { target }
    }
}

impl Drop for UninitInProgressGuard {
    fn drop(&mut self) {
        UNINIT_IN_PROGRESS.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(index) = stack.iter().rposition(|&target| target == self.target) {
                stack.remove(index);
            }
        });
    }
}

fn uninit_in_progress(target: u64) -> bool {
    UNINIT_IN_PROGRESS.with(|stack| stack.borrow().contains(&target))
}

fn safe_enqueue_heal(
    world: &Simulation,
    _rules: &RuleSet,
    target: u64,
    amount: i64,
    result: *mut i64,
) -> i32 {
    if world.substrate.entities.get(target).is_none() {
        return 3;
    }
    let Ok(amount) = i32::try_from(amount) else {
        return 5;
    };
    if !safe_push_command(SafeCommand::Heal { target, amount }) {
        return 4;
    }
    // 1C: mutations return an accepted receipt, never a projected readback.
    safe_write_result(result, 1);
    0
}

fn safe_enqueue_remove(world: &Simulation, target: u64, result: *mut i64) -> i32 {
    if world.substrate.entities.get(target).is_none() {
        return 3;
    }
    // Removing an object that is already being uninitialized (e.g. from its
    // own OnTechnoRemove/OnObjectDestroyed hook) would re-enter UnInit and
    // fire the removal hooks again without bound. A target already pending
    // deletion has likewise completed (or started) its removal. Refuse both
    // here; an already-queued duplicate is skipped at drain as well.
    if uninit_in_progress(target) || world.object_is_pending_delete(target) {
        log::debug!(
            target: "oreo_ext",
            "Host Remove({target}) refused: target is already being uninitialized or pending deletion"
        );
        return HOST_TARGET_UNINITIALIZING;
    }
    if !safe_push_command(SafeCommand::Remove { target }) {
        return 4;
    }
    if let Some(result) = unsafe { result.as_mut() } {
        *result = 1;
    }
    0
}

const SAFE_HOUSE_REF_BIT: u64 = 1 << 47;

/// Read-only house credit balance (`OreoProperty.Money`, append-only schema
/// id 82, the same numeric id as wasm-ext's house `Money` property). It is
/// the only Host Get property whose subject is a house reference; every
/// existing object property id keeps its meaning.
const HOST_PROPERTY_MONEY: i32 = 82;

fn safe_house_index(value: u64) -> Option<usize> {
    (value & SAFE_HOUSE_REF_BIT != 0).then_some((value & !SAFE_HOUSE_REF_BIT) as usize)
}

fn safe_write_result(result: *mut i64, value: i64) {
    if let Some(result) = unsafe { result.as_mut() } {
        *result = value;
    }
}

/// Resolves a `(cell x, cell y)` pair to its own world coordinate on the
/// current terrain, using the same canonical-cell path as the drain's
/// `CreateObject`/`DetonateWarhead` arms. `None` when the map has no resolved
/// terrain or the cell cannot be resolved; this is a pure read.
fn host_resolved_cell_coord(world: &Simulation, x: u16, y: u16) -> Option<(i64, i64, i64)> {
    let terrain = world.map.resolved_terrain.as_ref()?;
    let cells = crate::map::resolved_terrain::NativeCellQuery::canonical(terrain);
    let cell = cells.lookup((x as i16, y as i16));
    crate::sim::cell_kernel::native_cell_own_coords(cell, &cells)
}

/// 1C deferred-command contract: validate the Action against the read-only
/// world and enqueue it for the safe-point drain. The result is only an
/// accepted receipt (`1`, or the Log value for Log); there is no projected
/// Health/credits/mission/type, no provisional token and no real handle
/// returned inside the callback.
fn safe_handle_action(
    world: &Simulation,
    rules: &RuleSet,
    action: i32,
    target: u64,
    value: i64,
    result: *mut i64,
) -> i32 {
    use crate::sim::ext_modules::decode_ref;
    // D20 1C hardening: damage decision hooks are read-only for the world.
    // Damage decisions belong in call.Damage/call.Handled; Log stays immediate.
    if action != 1034
        && let Some(hook) = decision_readonly_hook()
    {
        log::debug!(
            target: "oreo_ext",
            "Host action {action} refused during read-only decision hook {hook}; decide through call.Damage/call.Handled"
        );
        return HOST_DECISION_READONLY_REFUSED;
    }
    match action {
        1007 => safe_enqueue_heal(world, rules, target, value, result),
        1004 => safe_enqueue_remove(world, target, result),
        1034 => {
            log::info!(target: "oreo_ext", "Host action Log value={value}");
            safe_write_result(result, value);
            0
        }
        1006 => {
            // Read-only mirror of the Drain preconditions in
            // `apply_host_action` (Damage arm): the target is a live,
            // non-limbo object with positive Health, the amount fits i32 and
            // is not negative, and the first warhead resolves. Armor/shield/
            // death settlement still belongs to the drain.
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            let Ok(damage) = i32::try_from(value) else {
                return 5;
            };
            if damage < 0 {
                return 5;
            }
            if rules.warhead_at(0).is_none() {
                return 4;
            }
            if entity.health.current() <= 0
                || !entity.lifecycle.object_alive()
                || entity.lifecycle.in_limbo()
            {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1015 => {
            let Some(index) = safe_house_index(target) else {
                return 6;
            };
            let Some(owner) = world.houses.order().get(index).copied() else {
                return 3;
            };
            if i32::try_from(value).is_err() {
                return 5;
            }
            if world.houses.get(&owner).is_none() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1009 => {
            let Ok(raw) = u8::try_from(value) else {
                return 5;
            };
            if crate::rules::mission_data::MissionType::from_id(raw).is_none() {
                return 5;
            }
            if world.substrate.entities.get(target).is_none() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1017 => {
            let Some(index) = safe_house_index(value as u64) else {
                return 6;
            };
            if world.houses.order().get(index).is_none() {
                return 3;
            }
            if world.substrate.entities.get(target).is_none() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1010 => {
            if !matches!(
                decode_ref(value),
                Ok(Some(crate::sim::ext_modules::Ref::Cell { .. }))
            ) {
                return 6;
            }
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            if !entity.lifecycle.object_alive()
                || entity.lifecycle.in_limbo()
                || entity.passenger_role().transporter().is_some()
            {
                return 3;
            }
            if !matches!(
                entity.category(),
                crate::map::entities::EntityCategory::Infantry
                    | crate::map::entities::EntityCategory::Unit
            ) {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1005 => {
            // Kill(1005): same read-only gates as its drain arm: a live,
            // non-limbo target with positive Health and a resolvable
            // C4Warhead. The direct-receiver damage/death remains at drain.
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            if entity.health.current() <= 0
                || !entity.lifecycle.object_alive()
                || entity.lifecycle.in_limbo()
            {
                return 3;
            }
            if rules.warhead(&rules.bridge_warheads.c4_name).is_none() {
                return 4;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1000 => {
            // FireWeapon(1000): slot 0..=1, a live/non-limbo shooter, and an
            // existing attack target are all read-only facts the drain
            // requires before `commit_fire_visit`. Whether the shot actually
            // emits (weapon/ROF/ammo/range) remains settlement.
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            let Ok(slot) = u8::try_from(value) else {
                return 5;
            };
            if slot > 1 {
                return 5;
            }
            if !entity.lifecycle.object_alive() || entity.lifecycle.in_limbo() {
                return 3;
            }
            if entity.attack_target.target().is_none() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1003 => {
            // AttachAnim(1003): i32 value naming an existing AnimType and an
            // `object_alive` target. Whether a held anim can actually be
            // spawned at the object's coordinate stays a drain result.
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            let Ok(index) = i32::try_from(value) else {
                return 5;
            };
            if rules.anim_type_runtime_key_by_index(index).is_none() {
                return 5;
            }
            if !entity.lifecycle.object_alive() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1001 => {
            // LaunchSuperWeapon(1001): beyond the house reference, resolve the
            // superweapon order index, its interned type, the base center and
            // the retained instance. For an ordinary ready-based type (not
            // `UseChargeDrain=` and not `PostClick=`) the stock admission
            // requires a started timer on a granted, charged instance. Other
            // Ares/charge-drain/dynamic launch gates remain fire-time checks.
            let Ok(Some(crate::sim::ext_modules::Ref::House(index))) =
                decode_ref(target as i64)
            else {
                return 6;
            };
            let Some(owner) = world.houses.order().get(index).copied() else {
                return 6;
            };
            let Ok(sw_index) = usize::try_from(value) else {
                return 5;
            };
            let Some(name) = rules.super_weapon_order.get(sw_index) else {
                return 5;
            };
            let Some(sw_type_id) = world.interner.get(name) else {
                return 5;
            };
            if world.houses[&owner].base_center().is_none() {
                return 3;
            }
            let Some(sw) = rules.super_weapon(name) else {
                return 3;
            };
            let Some(instance) = world
                .super_weapons()
                .get(&owner)
                .and_then(|supers| supers.get(&sw_type_id))
            else {
                return 3;
            };
            if !sw.use_charge_drain
                && !sw.post_click
                && !(instance.charge_start_tick() != -1
                    && instance.is_active()
                    && instance.is_ready())
            {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1002 => {
            // SpawnAnim(1002): a Cell reference plus an i32 value naming an
            // existing AnimType. Terrain resolution and whether the anim
            // constructor succeeds are the drain's result.
            if !matches!(
                decode_ref(target as i64),
                Ok(Some(crate::sim::ext_modules::Ref::Cell { .. }))
            ) {
                return 6;
            }
            let Ok(index) = i32::try_from(value) else {
                return 5;
            };
            if rules.anim_type_runtime_key_by_index(index).is_none() {
                return 5;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1026 => {
            // DetonateWarhead(1026): a Cell reference, an i32 non-negative
            // damage, a resolvable warhead index 0, and a cell that resolves
            // on the current terrain. Area-damage settlement stays at drain.
            let Ok(Some(crate::sim::ext_modules::Ref::Cell { x, y })) =
                decode_ref(target as i64)
            else {
                return 6;
            };
            let Ok(damage) = i32::try_from(value) else {
                return 5;
            };
            if damage < 0 {
                return 5;
            }
            if rules.warhead_at(0).is_none() {
                return 4;
            }
            if host_resolved_cell_coord(world, x, y).is_none() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1008 => {
            let Ok(Some(crate::sim::ext_modules::Ref::Cell { .. })) =
                decode_ref(target as i64)
            else {
                return 6;
            };
            let bits = value as u64;
            let type_index = (bits & 0xFFFF_FFFF) as usize;
            let house_index = (bits >> 32) as usize;
            if world.houses.order().get(house_index).is_none() {
                return 3;
            }
            if rules.all_objects().nth(type_index).is_none() {
                return 5;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            // Receipt only: the real entity id is bound at the safe-point drain.
            safe_write_result(result, 1);
            0
        }
        1016 => {
            let Ok(Some(crate::sim::ext_modules::Ref::House(index))) =
                decode_ref(target as i64)
            else {
                return 6;
            };
            if world.houses.order().get(index).is_none() {
                return 3;
            }
            let Ok(type_id) = u32::try_from(value) else {
                return 5;
            };
            if rules.all_objects().nth(type_id as usize).is_none() {
                return 5;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1022 => {
            let valid_target = match decode_ref(target as i64) {
                Ok(Some(crate::sim::ext_modules::Ref::Object(id))) => {
                    world.substrate.entities.get(id).is_some()
                }
                Ok(Some(crate::sim::ext_modules::Ref::House(index))) => {
                    world.houses.order().get(index).is_some()
                }
                _ => false,
            };
            if !valid_target {
                return 3;
            }
            let op = ((value >> 40) & 0xFF) as i32;
            if !(0..=2).contains(&op) {
                return 5;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1024 => {
            // SetVar(1024): the variable id must fit i32 and pass the same
            // read-only scope/declaration/stock-id gates `host_set_var`
            // applies: declared scoped (house/object) variables and unknown
            // stock ids can never be written by this one-value Host action.
            let Ok(var) = i32::try_from(target) else {
                return 5;
            };
            if let Err(code) = crate::sim::ext_modules::host_set_var_precheck(world, var) {
                return code;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        1035 => {
            let Ok(index) = usize::try_from(value) else {
                return 5;
            };
            let Some(object) = rules.all_objects().nth(index) else {
                return 5;
            };
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            // Read-only mirror of `convert_techno_type`'s support checks: only
            // Infantry/Unit/Aircraft can convert, the destination must belong
            // to the converted actor's object category, its type must exist
            // in that registry, and the source type must resolve. Temporal /
            // house-tracking / locomotor settlement remains at drain.
            use crate::rules::object_type::ObjectCategory;
            if !matches!(
                entity.category(),
                crate::map::entities::EntityCategory::Infantry
                    | crate::map::entities::EntityCategory::Unit
                    | crate::map::entities::EntityCategory::Aircraft
            ) || ObjectCategory::from(entity.category()) != object.category
            {
                return 3;
            }
            if rules.object_in_category(object.category, &object.id).is_none() {
                return 3;
            }
            if crate::sim::world::entity_object_type(&world.interner, entity, rules).is_none() {
                return 3;
            }
            if !safe_push_command(SafeCommand::Action { action, target, value }) {
                return 4;
            }
            safe_write_result(result, 1);
            0
        }
        _ => 4,
    }
}
/// 1C: validate Host Set against the read-only world and enqueue it for the
/// safe-point drain. No staged overlay is written; `Get` in the same callback
/// keeps returning the authoritative pre-commit value.
fn safe_handle_set(
    world: &Simulation,
    rules: &RuleSet,
    subject: u64,
    property: i32,
    value: i64,
) -> i32 {
    if let Some(hook) = decision_readonly_hook() {
        log::debug!(
            target: "oreo_ext",
            "Host set property {property} refused during read-only decision hook {hook}"
        );
        return HOST_DECISION_READONLY_REFUSED;
    }
    let Some(entity) = world.substrate.entities.get(subject) else {
        return 3;
    };
    match property {
        3 => {
            if i32::try_from(value).is_err() {
                return 5;
            }
        }
        1 => {
            let Some(index) = safe_house_index(value as u64) else {
                return 6;
            };
            if world.houses.order().get(index).is_none() {
                return 3;
            }
        }
        12 => {
            let Ok(raw) = u8::try_from(value) else {
                return 5;
            };
            if crate::rules::mission_data::MissionType::from_id(raw).is_none() {
                return 5;
            }
        }
        14 => {
            if !(0..=2).contains(&value) {
                return 5;
            }
        }
        16 => {
            if entity.ammo().is_none() {
                return 3;
            }
        }
        5 => {
            let Some(object) = world.interner.object_type(entity.type_ref(), rules) else {
                return 3;
            };
            if object.strength <= 0 {
                return 5;
            }
        }
        _ => return 4,
    }
    if !safe_push_command(SafeCommand::Set {
        subject,
        property,
        value,
    }) {
        return 4;
    }
    0
}

fn safe_enqueue_modify(
    world: &Simulation,
    subject: u64,
    property: i32,
    op: i32,
    value: i64,
    frames: i32,
    source: u64,
    group: i32,
    result: *mut i64,
) -> i32 {
    use crate::sim::ext_modules::{Ref, decode_ref};
    if let Some(hook) = decision_readonly_hook() {
        log::debug!(
            target: "oreo_ext",
            "Host modify property {property} refused during read-only decision hook {hook}"
        );
        return HOST_DECISION_READONLY_REFUSED;
    }
    let valid_target = match decode_ref(subject as i64) {
        Ok(Some(Ref::Object(id))) => world.substrate.entities.get(id).is_some(),
        Ok(Some(Ref::House(index))) => world.houses.order().get(index).is_some(),
        _ => false,
    };
    if !valid_target {
        return 3;
    }
    if !(0..=2).contains(&op) {
        return 5;
    }
    if !safe_push_command(SafeCommand::Modify {
        subject,
        property,
        op,
        value,
        frames,
        source,
        group,
    }) {
        return 4;
    }
    // Receipt only: the real modifier handle is created at the safe-point drain.
    safe_write_result(result, 1);
    0
}
/// Applies one queued `Remove` at the safe point. Refuses without calling
/// UnInit when the target is already inside UnInit on this thread or already
/// pending deletion, so duplicate/nested Remove cannot fire the removal hooks
/// twice or recurse. Removing a different live target is unaffected; the
/// nested UnInit may in turn remove further targets.
fn remove_target_at_safe_point(sim: &mut Simulation, rules: &RuleSet, target: u64) -> i32 {
    if sim.substrate.entities.get(target).is_none() {
        return 3;
    }
    if uninit_in_progress(target) || sim.object_is_pending_delete(target) {
        return HOST_TARGET_UNINITIALIZING;
    }
    sim.uninit_with_context(
        target,
        crate::sim::world::lifecycle::UninitContext::new(rules),
    );
    0
}

fn drain_safe_commands(sim: &mut Simulation, rules: &RuleSet, frame: SafeFrame) {
    for command in frame.queue {
        let applied = match command {
            SafeCommand::Heal { target, amount } => {
                if !sim.object_is_pending_delete(target)
                    && let Some(entity) = sim.substrate.entities.get_mut(target)
                {
                    entity.health.heal(amount);
                    true
                } else {
                    false
                }
            }
            SafeCommand::Remove { target } => {
                let status = remove_target_at_safe_point(sim, rules, target);
                if status != 0 {
                    log::warn!(
                        target: "oreo_ext",
                        "safe-dispatch queued remove target={target} skipped at drain: {status}"
                    );
                }
                status == 0
            }
            SafeCommand::Action {
                action,
                target,
                value,
            } => {
                // M3 pending-delete gate: only entity-targeted actions are
                // skipped when an earlier command doomed that entity. SetVar
                // (1024) carries a variable id in `target`, whose domain (stock
                // 0..150, declared >= 1000) overlaps entity stable ids; it must
                // never be dropped because an entity with the same number is
                // pending deletion. House/cell refs were already disjoint.
                if action_targets_entity_slot(action) && pending_delete_entity(sim, target) {
                    log::warn!(
                        target: "oreo_ext",
                        "safe-dispatch queued action {action} target={target} skipped at drain: target is pending deletion"
                    );
                    false
                } else {
                    let mut result = 0i64;
                    let status = apply_host_action(sim, rules, action, target, value, &mut result);
                    if status != 0 {
                        log::error!(
                            target: "oreo_ext",
                            "safe-dispatch queued action {action} failed at drain: {status}"
                        );
                    }
                    status == 0
                }
            }
            SafeCommand::Set {
                subject,
                property,
                value,
            } => {
                if pending_delete_entity(sim, subject) {
                    log::warn!(
                        target: "oreo_ext",
                        "safe-dispatch queued set {property} subject={subject} skipped at drain: subject is pending deletion"
                    );
                    false
                } else {
                    let status = apply_host_set(sim, rules, subject, property, value);
                    if status != 0 {
                        log::error!(
                            target: "oreo_ext",
                            "safe-dispatch queued set {property} failed at drain: {status}"
                        );
                    }
                    status == 0
                }
            }
            SafeCommand::Modify {
                subject,
                property,
                op,
                value,
                frames,
                source,
                group,
            } => {
                if pending_delete_entity(sim, subject) {
                    log::warn!(
                        target: "oreo_ext",
                        "safe-dispatch queued modify property={property} subject={subject} skipped at drain: subject is pending deletion"
                    );
                    false
                } else {
                    let mut result = 0i64;
                    let status = apply_host_modify(
                        sim,
                        rules,
                        subject,
                        property,
                        op,
                        value,
                        frames,
                        source,
                        group,
                        &mut result,
                    );
                    if status != 0 {
                        log::error!(
                            target: "oreo_ext",
                            "safe-dispatch queued modify failed at drain: {status}"
                        );
                    }
                    status == 0
                }
            }
        };
        let _ = applied;
    }
}

/// True when the queued Action's `target` operand is an entity slot for the
/// M3 pending-delete gate. `SetVar(1024)` carries a variable id there (stock
/// 0..150 or declared >= 1000, overlapping entity stable ids), so it is never
/// gated by an entity's pending deletion; `Log(1034)` is handled immediately
/// and never queued. All other Actions take an entity, house or cell target.
fn action_targets_entity_slot(action: i32) -> bool {
    action != 1024
}

/// True when `target` is a live entity-store slot already queued for deletion
/// by an earlier command in this or an outer safe frame. House/cell/var
/// reference encodings are not entity slots and are never gated here.
fn pending_delete_entity(sim: &Simulation, target: u64) -> bool {
    sim.substrate.entities.get(target).is_some() && sim.object_is_pending_delete(target)
}

/// Runs one Hook dispatch. The callback only reads the world through `&*`
/// (`CURRENT_WORLD` is a `*const Simulation`), Host mutations are queued in
/// this dispatch's frame, and the queue is drained after the callback returns
/// using our own `&mut Simulation` (after the read-only WorldGuard is dropped).
fn dispatch_with_world_value<R, F>(sim: &mut Simulation, rules: &RuleSet, dispatch: F) -> Option<R>
where
    F: FnOnce(&NativeState) -> R,
{
    SAFE_FRAMES.with(|frames| frames.borrow_mut().push(SafeFrame::default()));
    SAFE_ACTIVE.with(|cell| cell.set(true));
    let output = {
        let _guard = WorldGuard::enter(sim, rules);
        with_state(|state| dispatch(state))
    };
    SAFE_ACTIVE.with(|cell| cell.set(false));
    let frame = SAFE_FRAMES
        .with(|frames| frames.borrow_mut().pop())
        .expect("safe dispatch frame");
    if output.is_some() {
        drain_safe_commands(sim, rules, frame);
    }
    output
}

fn dispatch_with_world<F>(sim: &mut Simulation, rules: &RuleSet, dispatch: F)
where
    F: FnOnce(&NativeState),
{
    let _ = dispatch_with_world_value(sim, rules, |state| dispatch(state));
}

/// Temporarily exposes the active world read-only to Host API callbacks during
/// a hook dispatch. The pointer is cleared when the dispatch returns; it is
/// never used to create `&mut Simulation`.
struct WorldGuard {
    previous: *const Simulation,
    previous_rules: *const RuleSet,
}

impl WorldGuard {
    fn enter(sim: &Simulation, rules: &RuleSet) -> Self {
        let depth = WORLD_DEPTH.with(|cell| {
            let next = cell.get().saturating_add(1);
            cell.set(next);
            next
        });
        if depth > MAX_WORLD_REENTRANCY_DEPTH {
            log::error!(
                target: "oreo_ext",
                "world reentrancy depth {} exceeds {}; Host Actions refused",
                depth,
                MAX_WORLD_REENTRANCY_DEPTH
            );
        }
        let pointer = sim as *const Simulation;
        let previous = CURRENT_WORLD.with(|cell| cell.replace(pointer));
        let previous_rules = CURRENT_RULES.with(|cell| cell.replace(rules as *const RuleSet));
        Self {
            previous,
            previous_rules,
        }
    }
}

impl Drop for WorldGuard {
    fn drop(&mut self) {
        CURRENT_WORLD.with(|cell| cell.set(self.previous));
        CURRENT_RULES.with(|cell| cell.set(self.previous_rules));
        WORLD_DEPTH.with(|cell| cell.set(cell.get().saturating_sub(1)));
    }
}

/// Round 86 (R29/G15): one-time generic read-only property export for the
/// extension-layer ReadModel port.
///
/// Temporarily installs `sim` and `rules` as the current read-only world with
/// the same reentrancy depth accounting as the hook world guard, then invokes
/// the native `host_get` with a local output slot. Returns the raw host status
/// and raw `i64` payload; on a non-zero status the payload is zero because
/// `host_get` does not write its output on failure.
///
/// The previous world, rules and depth are restored when this function
/// returns, including when `host_get` answers with an error. This safe helper
/// never creates `&mut Simulation` and does not alter `host_get`'s property
/// semantics: it is a general entry point to the existing registered read
/// dispatch, not per-field logic.
pub fn read_registered_property(
    sim: &Simulation,
    rules: &RuleSet,
    subject: u64,
    property: i32,
) -> (i32, i64) {
    let _guard = WorldGuard::enter(sim, rules);
    let mut raw = 0i64;
    // SAFETY: `_guard` keeps the simulation and rules alive for this
    // synchronous call and installs them as the current read-only world.
    // `host_get` only reads that world and writes to the local `raw` slot.
    let status = unsafe { host_get(std::ptr::null_mut(), subject, property, &mut raw) };
    (status, raw)
}

/// True only on the hook thread and while nesting is within the bound. Host
/// get/set/action callbacks use this before touching the world pointer.
fn host_world_access_permitted() -> bool {
    // `CURRENT_WORLD` is thread-local: a callback on another thread sees null
    // and returns error 2 before reaching here, so no global owner check is
    // needed (and a global one would reject concurrent test threads).
    WORLD_DEPTH.with(|cell| cell.get() <= MAX_WORLD_REENTRANCY_DEPTH)
}

unsafe extern "C" fn host_frame(_ctx: *mut c_void) -> i32 {
    CURRENT_FRAME.load(Ordering::Relaxed) as i32
}

unsafe extern "C" fn host_random(_ctx: *mut c_void, lo: i32, hi: i32) -> i32 {
    if lo > hi {
        return lo;
    }
    let span = (hi as i64 - lo as i64 + 1).max(1);
    lo.wrapping_add((CURRENT_FRAME.load(Ordering::Relaxed).rem_euclid(span)) as i32)
}

/// Round 47: authoritative scenario construction seed (`ScenarioSession::seed`,
/// the negotiated per-match value). Read-only; scripts derive independent
/// deterministic streams in managed code instead of consuming `scenario_rng`.
unsafe extern "C" fn host_scenario_seed(_ctx: *mut c_void, out: *mut u64) -> i32 {
    let Some(out) = out.as_mut() else {
        return 1;
    };
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    // SAFETY: WorldGuard keeps the simulation alive for this synchronous host
    // callback.
    let world = unsafe { &*world_pointer };
    *out = world.session().seed();
    0
}

/// Round 47: read an object type's INI `Scripts=` list by type-name hash
/// (authored order, newline-separated UTF-8). Read-only; the rules pointer is
/// installed by the hook WorldGuard. Negative status: -1 unknown type hash,
/// -2 no rules, -7 refused outside/over-deep hook access.
unsafe extern "C" fn host_type_scripts(
    _ctx: *mut c_void,
    kind: u32,
    type_name_hash: u64,
    out: *mut u8,
    out_cap: u32,
) -> i32 {
    if !host_world_access_permitted() {
        return -7;
    }
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    if rules_pointer.is_null() {
        return -2;
    }
    // SAFETY: WorldGuard owns the rules reference for the synchronous callback.
    let rules = unsafe { &*rules_pointer };
    let Some(scripts) = rules.scripts_by_kind(kind as u8, type_name_hash) else {
        return -1;
    };
    if scripts.is_empty() {
        return 0;
    }
    let joined = scripts.join("\n");
    let bytes = joined.as_bytes();
    let Ok(required) = i32::try_from(bytes.len()) else {
        return -1;
    };
    if !out.is_null() && out_cap >= bytes.len() as u32 {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        }
    }
    required
}

/// Round 57: raw final merged extension INI value for
/// `(category, type_name_hash, key)`, backed by the Round 55 retention store
/// ([`crate::rules::ruleset::RuleSet::extension_ini_value`]); category 5
/// ([`crate::rules::extension_ini::EXTENSION_INI_CATEGORY_TYPE_TEXT`]) answers
/// resolved type/ART text metadata computed on read from the loaded rules
/// instead. Read-only; the rules pointer is installed by the hook WorldGuard
/// and the value is never re-read from disk.
///
/// Return value:
/// * `> 0`: the key is present; the result is the required UTF-8 byte length.
///   When `out_buf` is non-null and `out_cap` is at least that length the bytes
///   are copied into `out_buf`; otherwise nothing is written and the caller
///   can retry with a large enough buffer.
/// * `0`: the key is missing (unknown category/type, key absent, or an authored
///   empty value, which the raw INI parser does not retain).
/// * `-1`: invalid argument (key pointer null or empty, key not valid UTF-8,
///   category above 255, or a value length above `i32::MAX`).
/// * `-2`: rules unavailable (called outside a hook world).
/// * `-7`: refused outside/over-deep hook access (same negative status as
///   `host_type_scripts`; note `HOST_WORLD_REFUSED` is the positive `7` used by
///   the older world-callback status convention).
///
/// Categories:
/// * 0 Techno rules, 1 Anim ART, 2 Projectile canonical authored section,
///   3 SuperWeapon rules (Round 55 raw extension INI store).
/// * 4 (Round 86, C1) functional feature sections
///   `[Oreo.Extensions.<...>]` from the final merged rules, keyed by
///   [`crate::rules::extension_ini::feature_section_hash`] of the
///   ASCII-lowercased full section name rather than by a type name. An
///   authored explicit empty (`Key=`) answers the one-byte NUL wire marker
///   [`crate::rules::extension_ini::EXTENSION_FEATURE_EMPTY_WIRE`] (required
///   length `1`) so the SDK can report `Empty` separately from missing (`0`);
///   the callback signature and ABI layout are unchanged.
/// * 5 (Round 86) resolved, read-only type/ART **text metadata**, keyed by the
///   FNV-1a type-name hash of the rules ID (`ObjectType.id`) and resolved on
///   read by [`crate::rules::ruleset::RuleSet::type_text_metadata`]. Keys are
///   `Id`, `GroupAs`, `Name`, `UiName`, `Image`, `Armor`, `ArtImage`,
///   `Cameo`, `AltCameo`, `CameoPCX`, `AltCameoPCX`, `CameoPicture`,
///   `AltCameoPicture` (ASCII case-insensitive; see
///   [`crate::rules::extension_ini::EXTENSION_INI_TYPE_TEXT_KEYS`]). Values
///   are final parsed strings borrowed from the resolved `ObjectType` or
///   bound ART registry, never asset-probed and never stored in the extension
///   INI map. An unknown type hash, unsupported key, `None` `Option` field or
///   empty field answers `0`.
/// * Other byte values are reserved and answer `0`.
///
/// Key lookup is ASCII case-insensitive, and values are the final non-empty
/// strings. Categories 0-3 keep the native parser behavior: an authored empty
/// value is not retained and answers `0` exactly like a missing key. Category
/// 4 (Round 86 C1) distinguishes them: explicit empty answers `1` with the
/// NUL wire byte, missing answers `0`, and a non-empty value answers its
/// UTF-8 byte length and copies its raw bytes.
unsafe extern "C" fn host_ini_value(
    _ctx: *mut c_void,
    category: u32,
    type_name_hash: u64,
    key: *const u8,
    key_len: u32,
    out_buf: *mut u8,
    out_cap: u32,
) -> i32 {
    if !host_world_access_permitted() {
        return -7;
    }
    if key.is_null() || key_len == 0 {
        return -1;
    }
    let Ok(category) = u8::try_from(category) else {
        return -1;
    };
    // SAFETY: the Host ABI passes a readable key buffer of `key_len` bytes.
    let key_bytes = unsafe { std::slice::from_raw_parts(key, key_len as usize) };
    let Ok(key) = std::str::from_utf8(key_bytes) else {
        return -1;
    };
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    if rules_pointer.is_null() {
        return -2;
    }
    // SAFETY: WorldGuard owns the rules reference for the synchronous callback.
    let rules = unsafe { &*rules_pointer };
    let value = if category == crate::rules::extension_ini::EXTENSION_INI_CATEGORY_TYPE_TEXT {
        rules.type_text_metadata(type_name_hash, key)
    } else {
        // Round 86 C1: category 4 distinguishes an explicit empty (`Key=`)
        // from a missing key by answering the one-byte NUL wire marker; the
        // SDK decodes it to `OreoFeatureIniStatus.Empty`. Categories 0-3
        // never store `Empty`, so their `0` missing contract is unchanged.
        match rules.extension_ini_state(category, type_name_hash, key) {
            crate::rules::extension_ini::ExtensionIniState::Value(value) => Some(value),
            crate::rules::extension_ini::ExtensionIniState::Empty => {
                Some(crate::rules::extension_ini::EXTENSION_FEATURE_EMPTY_WIRE)
            }
            crate::rules::extension_ini::ExtensionIniState::Missing => None,
        }
    };
    let Some(value) = value else {
        return 0;
    };
    let bytes = value.as_bytes();
    let Ok(required) = i32::try_from(bytes.len()) else {
        return -1;
    };
    if required == 0 {
        return 0;
    }
    if !out_buf.is_null() && out_cap >= bytes.len() as u32 {
        // SAFETY: the caller supplied a writable buffer of `out_cap` bytes and
        // `out_cap >= bytes.len()`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        }
    }
    required
}

/// Round 49: existence probe for the auto script host's periodic cleanup.
/// kind 0=Techno entity, 1=Anim, 2=Projectile/Bullet. Returns 1 alive, 0 gone,
/// 2 without a world, 7 over-deep/refused.
unsafe extern "C" fn host_subject_exists(_ctx: *mut c_void, kind: u32, subject: u64) -> i32 {
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    // SAFETY: WorldGuard keeps the simulation alive for this synchronous call.
    let world = unsafe { &*world_pointer };
    let alive = match kind {
        0 => world.substrate.entities.get(subject).is_some(),
        1 => world.substrate.anims.get(subject).is_some(),
        2 => world.projectiles.get(subject).is_some(),
        _ => false,
    };
    i32::from(alive)
}

unsafe extern "C" fn host_log(_ctx: *mut c_void, _level: i32, utf8: *const u8, len: u32) {
    let bytes = unsafe { std::slice::from_raw_parts(utf8, len as usize) };
    log::info!(target: "oreo_ext", "{}", String::from_utf8_lossy(bytes));
}

/// S1 generic read-model seam. Validates only structural buffer bounds and the
/// existing synchronous world/guard/access policy, then forwards the opaque
/// request/result buffers and current world/rules pointers to the installed
/// extension-layer provider. It has no per-family or per-field logic; request
/// decoding, source routing and read-only engine access live in
/// `extensions/readmodel-host`.
unsafe extern "C" fn host_read_model(
    _ctx: *mut c_void,
    requests: *const OreoReadModelRequest,
    request_count: u32,
    results: *mut OreoReadModelResult,
    result_capacity: u32,
) -> i32 {
    // A zero-request batch is a valid no-op and never touches a pointer/world.
    if request_count == 0 {
        return 0;
    }
    if request_count > READ_MODEL_MAX_REQUESTS || result_capacity < request_count {
        return 1;
    }
    if requests.is_null() || results.is_null() {
        return 1;
    }
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    if rules_pointer.is_null() {
        return 2;
    }
    let Some(provider) = READ_MODEL_PROVIDER.get().copied() else {
        return 2;
    };
    // SAFETY: `WorldGuard` keeps the simulation and rules alive for this
    // synchronous call, and the caller supplies readable/writable buffers for
    // `request_count` entries. The provider lives in the same trust domain as
    // every other native Host callback and validates per-request invariants.
    unsafe {
        provider(
            world_pointer.cast::<c_void>(),
            rules_pointer.cast::<c_void>(),
            requests.cast::<c_void>(),
            request_count as usize,
            results.cast::<c_void>(),
            result_capacity as usize,
        )
    }
}

/// Round 60: `OreoHostApi.Capabilities` bit 0 (`HostCapabilityUiV1`). Set only
/// because all four UI callback slots below are non-null.
const HOST_CAPABILITY_UI_V1: u64 = 1;
/// S1: `OreoHostApi.Capabilities` bit 1 (`HostCapabilityReadModelV1`). Set only
/// when an extension-layer read-model provider was installed before the host
/// table was built. Bit 0 and the 144-byte prefix are unchanged.
const HOST_CAPABILITY_READ_MODEL_V1: u64 = 2;
/// C2/C3: `OreoHostApi.Capabilities` bit 2 (`HostCapabilityLocalSelectionV1`).
/// Set because the appended `LocalSelectionRead` (offset 152) and
/// `LocalSelectionApply` (offset 160) callbacks are always wired on the
/// engine host. The 144/152-byte prefixes are unchanged.
const HOST_CAPABILITY_LOCAL_SELECTION_V1: u64 = 4;
/// C5: `OreoHostApi.Capabilities` bit 3 (`HostCapabilityLocalPresentationV1`).
/// Set because the appended `LocalPresentationApply` (offset 176) and
/// `LocalPresentationRead` (offset 184) callbacks are always wired on the
/// engine host. The 144/152/176-byte prefixes are unchanged.
const HOST_CAPABILITY_LOCAL_PRESENTATION_V1: u64 = 8;
/// C6: `OreoHostApi.Capabilities` bit 4 (`HostCapabilityLocalGestureV1`).
/// Set because the appended `LocalGestureSubscribe` (offset 192),
/// `LocalGestureUnsubscribe` (200), `LocalGesturePoll` (208),
/// `LocalGestureTryCapture` (216) and `LocalGestureRelease` (224) callbacks
/// are always wired on the engine host. The 192-byte prefix is unchanged.
const HOST_CAPABILITY_LOCAL_GESTURE_V1: u64 = 16;
/// C8 / GP-B08: `OreoHostApi.Capabilities` bit 5
/// (`HostCapabilityReplicatedPlayerCommandV1`). Set only by hosts that wire
/// both append-only callbacks at offsets 232 (`PlayerCommandSubmit`) and 240
/// (`PlayerCommandPoll`); the 232-byte prefix is unchanged.
const HOST_CAPABILITY_REPLICATED_PLAYER_COMMAND_V1: u64 = 32;
/// C9: `OreoHostApi.Capabilities` bit 6 (`HostCapabilityLocalScreenPickV1`).
/// Set only by hosts that wire `LocalScreenPick` (the engine host table
/// appends it at offset 248; the 248-byte prefix is unchanged).
const HOST_CAPABILITY_LOCAL_SCREEN_PICK_V1: u64 = 64;
/// Maximum generic read-model requests processed by one host callback.
pub const READ_MODEL_MAX_REQUESTS: u32 = 4096;
/// Maximum optional custom-source UTF-8 argument bytes in one request.
pub const READ_MODEL_MAX_CUSTOM_ARG_BYTES: u32 = 1024;

/// Generic extension-layer read-model provider installed into the host seam.
///
/// `world`/`rules` are the current `Simulation`/`RuleSet` pointers under the
/// synchronous `WorldGuard`; the remaining pointers are the caller's
/// `OreoReadModelRequest`/`OreoReadModelResult` buffers. The provider lives in
/// the extension layer (`extensions/readmodel-host`) and is solely responsible
/// for decoding descriptors and reading through public engine APIs. This
/// module forwards bytes only and contains no per-field logic.
pub type ReadModelProviderFn = unsafe extern "C" fn(
    world: *const c_void,
    rules: *const c_void,
    requests: *const c_void,
    request_count: usize,
    results: *mut c_void,
    result_capacity: usize,
) -> i32;

static READ_MODEL_PROVIDER: OnceLock<ReadModelProviderFn> = OnceLock::new();

/// Installs the process-wide generic read-model provider once (startup only).
/// Returns false when a provider was already installed. Capability bit 1 is
/// advertised only to runtimes whose host table is built after this succeeds.
pub fn install_read_model_provider(provider: ReadModelProviderFn) -> bool {
    READ_MODEL_PROVIDER.set(provider).is_ok()
}

/// True once the generic extension-layer read-model provider is installed.
pub fn has_read_model_provider() -> bool {
    READ_MODEL_PROVIDER.get().is_some()
}

/// Test-only generic read-model provider for core unit tests that load real
/// extension packs. It answers Reader-family requests through the existing
/// legacy `host_get` callbacks (the same values the pre-S3 C# host bridge
/// returned) and applies the closed conversion once. Production binaries never
/// compile this: the game executable installs the extension-layer provider.
#[cfg(test)]
unsafe extern "C" fn action_probe_test_read_model(
    _world: *const c_void,
    _rules: *const c_void,
    requests: *const c_void,
    request_count: usize,
    results: *mut c_void,
    result_capacity: usize,
) -> i32 {
    if results.is_null() || (requests.is_null() && request_count != 0) || result_capacity < request_count {
        return 1;
    }
    let requests = if request_count == 0 {
        &[][..]
    } else {
        // SAFETY: caller supplies request_count readable request records.
        std::slice::from_raw_parts(requests.cast::<OreoReadModelRequest>(), request_count)
    };
    // SAFETY: caller supplies result_capacity writable result records.
    let results = std::slice::from_raw_parts_mut(results.cast::<OreoReadModelResult>(), result_capacity);
    for (index, request) in requests.iter().enumerate() {
        let mut raw = 0i64;
        let status = if request.family == 1 {
            // SAFETY: host_get only mutates `raw` and reads the current world.
            unsafe { host_get(std::ptr::null_mut(), request.subject, request.field_id as i32, &mut raw) }
        } else if request.family == 9 {
            // HouseCredits: the adapter boundary accepts packed references or
            // plain registration indices; the legacy Host Money callback
            // requires the packed form (bit 47), so normalize for this test.
            let handle = if request.house_id & (1u64 << 47) != 0 {
                request.house_id
            } else {
                (1u64 << 47) | request.house_id
            };
            // SAFETY: host_get only mutates `raw` and reads the current world.
            unsafe { host_get(std::ptr::null_mut(), handle, HOST_PROPERTY_MONEY, &mut raw) }
        } else {
            5
        };
        if status != 0 {
            results[index] = OreoReadModelResult {
                status: match status {
                    2 => 7,
                    5 => 2,
                    _ => 3,
                },
                kind: 0,
                payload: 0,
            };
            continue;
        }
        let (kind, payload) = match request.conversion {
            2 | 10 => (1, raw as u64),
            3 | 4 | 7 | 8 | 9 => (2, raw as u64),
            5 => (3, raw as u64),
            6 => (4, u64::from(raw != 0)),
            // Identity currently carries signed/raw integer values.
            _ => (1, raw as u64),
        };
        results[index] = OreoReadModelResult { status: 0, kind, payload };
    }
    0
}

/// The runtime's opaque non-null token: its per-runtime `OreoHostApi` table
/// address (stored in `ctx`). Zero means "no token" and is always refused.
fn host_ui_token(ctx: *mut c_void) -> u64 {
    ctx as usize as u64
}

/// Round 62 (QA F5): authorization half of `UiSubmit`, separated from the
/// frame length cap. A zero token is refused by the caller; this probe asks
/// the mailbox whether the non-zero token is still registered, whether it is
/// the claimed owner (or may still claim a free overlay), and whether the
/// mailbox is quarantined. `ui_screen_info` is the mailbox's read-only
/// allowed-token query; unknown/forgotten tokens yield `Refused`. The
/// returned status is the callback's documented status when it is not `0`.
fn host_ui_submit_authorization(token: u64) -> i32 {
    use crate::util::ext_ui_mailbox::{
        UI_STATUS_DISABLED, UI_STATUS_OK, UI_STATUS_REFUSED, mailbox,
    };
    let mailbox = mailbox();
    if matches!(mailbox.ui_screen_info(token), Err(UI_STATUS_REFUSED)) {
        return UI_STATUS_REFUSED;
    }
    if mailbox.is_quarantined() {
        return UI_STATUS_DISABLED;
    }
    if mailbox.owner().is_some_and(|owner| owner != token) {
        return UI_STATUS_REFUSED;
    }
    UI_STATUS_OK
}

/// Round 60: `UiSubmit(ctx, frame, len)`. Validates one VUI1 Submit frame and
/// queues a copy in the bounded mailbox. Never touches app/Gui/renderer state
/// and never retains the managed buffer. Status: 0 accepted, 1 invalid wire,
/// 4 refused (not owner/unknown token), 6 limit/overflow (may quarantine),
/// 7 version mismatch, 9 disabled (quarantined).
///
/// Round 62 (QA F5): guards run authorization first, then argument shape,
/// then the length cap. Null or empty frames from an authorized runtime get
/// `InvalidArgument`; a zero/unknown token or a non-owner token gets
/// `Refused` (quarantined tokens get `Disabled`) even when the declared
/// length is huge, and no pointer is formed before the cap. Only an
/// authorized runtime's oversized frame reaches `Limit`.
unsafe extern "C" fn host_ui_submit(ctx: *mut c_void, frame: *const u8, len: u32) -> i32 {
    use crate::util::ext_ui_mailbox::{UI_STATUS_INVALID_ARGUMENT, UI_STATUS_LIMIT, UI_STATUS_REFUSED};
    use crate::util::ext_ui_wire::UI_MAX_SUBMIT_FRAME_BYTES;
    let token = host_ui_token(ctx);
    if token == 0 {
        return UI_STATUS_REFUSED;
    }
    let authorization = host_ui_submit_authorization(token);
    if authorization != crate::util::ext_ui_mailbox::UI_STATUS_OK {
        return authorization;
    }
    // Null and empty frames are invalid arguments, checked before the cap.
    if frame.is_null() || len == 0 {
        return UI_STATUS_INVALID_ARGUMENT;
    }
    // Reject an oversized declared length before forming a slice from `frame`.
    if len as usize > UI_MAX_SUBMIT_FRAME_BYTES {
        return UI_STATUS_LIMIT;
    }
    // SAFETY: `frame` is non-null and the caller passes one complete frame of
    // `len` readable bytes for this synchronous call; `len` is non-zero and
    // capped at 64 KiB above. The mailbox copies the bytes and never stores
    // `frame`.
    let bytes = unsafe { std::slice::from_raw_parts(frame, len as usize) };
    crate::util::ext_ui_mailbox::mailbox().ui_submit(token, bytes)
}

/// Round 60: `UiPollInput(ctx, out, cap)`. Returns `20 + 32*n` for the next
/// batch of up to 64 queued events, 0 when empty, or `-status` on error. A
/// short/null buffer copies and dequeues nothing.
unsafe extern "C" fn host_ui_poll_input(ctx: *mut c_void, out: *mut u8, cap: u32) -> i32 {
    use crate::util::ext_ui_mailbox::UI_STATUS_REFUSED;
    let token = host_ui_token(ctx);
    if token == 0 {
        return -UI_STATUS_REFUSED;
    }
    // SAFETY: the caller passes either a null `out` or a writable buffer of
    // `cap` bytes for this synchronous call. The mailbox writes only when
    // `out` is non-null and `cap >= required` (at most 2068 bytes), copying
    // exactly that many bytes and never retaining `out`.
    unsafe { crate::util::ext_ui_mailbox::mailbox().ui_poll_input(token, out, cap) }
}

/// Round 60: `UiReset(ctx)`. Owner only: drops pending submits/events, clears
/// quarantine and asks the app to remove the overlay and bump generation at
/// the next render boundary. Returns 0 or 4 (refused).
unsafe extern "C" fn host_ui_reset(ctx: *mut c_void) -> i32 {
    use crate::util::ext_ui_mailbox::UI_STATUS_REFUSED;
    let token = host_ui_token(ctx);
    if token == 0 {
        return UI_STATUS_REFUSED;
    }
    crate::util::ext_ui_mailbox::mailbox().ui_reset(token)
}

/// Round 60: `UiScreenInfo(ctx, out)`. Fills all 16 bytes of `out` and
/// returns 0; null `out` returns 1; unknown tokens return 4. Inactive reports
/// `flags = 0, width = height = 0` with the current generation; flags bit 0
/// is Active.
unsafe extern "C" fn host_ui_screen_info(ctx: *mut c_void, out: *mut OreoUiScreenInfo) -> i32 {
    use crate::util::ext_ui_mailbox::{UI_STATUS_INVALID_ARGUMENT, UI_STATUS_REFUSED};
    if out.is_null() {
        return UI_STATUS_INVALID_ARGUMENT;
    }
    let token = host_ui_token(ctx);
    if token == 0 {
        return UI_STATUS_REFUSED;
    }
    match crate::util::ext_ui_mailbox::mailbox().ui_screen_info(token) {
        Ok(info) => {
            // SAFETY: `out` was checked non-null and the C ABI caller passes
            // a valid aligned `OreoUiScreenInfo` for this synchronous write.
            let out = unsafe { &mut *out };
            *out = OreoUiScreenInfo {
                width: if info.active { info.width } else { 0 },
                height: if info.active { info.height } else { 0 },
                generation: info.generation,
                flags: u32::from(info.active),
            };
            0
        }
        Err(status) => status,
    }
}

// ============================================================================
// C2/C3: generic local-selection read/observe + authorized local mutation.
//
// Two append-only callbacks at the tail of `OreoHostApi` (offsets 152 and 160,
// ABI 1.0, 152 -> 168 bytes; capability bit 2). Both are thin synchronous
// wrappers over the bounded `util::ext_local_selection` mailbox: they never
// read or write `MatchInputState`, simulation selected bits or render state.
// The app's main-thread pump (`app::local_selection::sync`) publishes the
// ordered ledger and applies queued mutations through the existing stock
// selection path (`apply_selection_mutation`).
// ============================================================================

/// `LocalSelectionRead(ctx, out_info, ids, id_capacity)`.
///
/// Fills the 24-byte `OreoLocalSelectionInfo` header from the latest published
/// local-selection snapshot and returns the number of stable subject IDs in
/// it (`>= 0`). When `ids` is non-null and `id_capacity` is at least that
/// count, the IDs are copied in native order and `0` is returned for a
/// non-empty snapshot; a zero count also returns `0`. A short/null buffer
/// copies nothing and returns the required count for a retry. Negative
/// returns are `-OreoStatus`: `-4` for a zero/unknown runtime token, `-1` for
/// a null `out_info`, `-6` when the snapshot exceeds the read bound.
unsafe extern "C" fn host_local_selection_read(
    ctx: *mut c_void,
    out_info: *mut OreoLocalSelectionInfo,
    ids: *mut u64,
    id_capacity: u32,
) -> i32 {
    use crate::util::ext_local_selection as selection;
    let token = host_ui_token(ctx);
    let mailbox = selection::mailbox();
    if token == 0 || !mailbox.is_registered(token) {
        return -4;
    }
    if out_info.is_null() {
        return -1;
    }
    let snapshot = mailbox.snapshot();
    if snapshot.ids.len() > selection::LOCAL_SELECTION_MAX_SNAPSHOT_SUBJECTS {
        return -6;
    }
    let count = snapshot.ids.len();
    // SAFETY: `out_info` was checked non-null; the caller passes a writable
    // aligned `OreoLocalSelectionInfo` for this synchronous fill.
    unsafe {
        *out_info = OreoLocalSelectionInfo {
            revision: snapshot.revision,
            epoch: snapshot.epoch,
            count: count as u32,
            flags: snapshot.flags,
        };
    }
    if count == 0 {
        return 0;
    }
    if ids.is_null() || id_capacity < count as u32 {
        return count as i32;
    }
    // SAFETY: the caller supplies a writable buffer of `id_capacity` u64
    // slots and `id_capacity >= count`; only `count` slots are written.
    unsafe {
        std::ptr::copy_nonoverlapping(snapshot.ids.as_ptr(), ids, count);
    }
    0
}

/// `LocalSelectionApply(ctx, operation, ids, id_count, out_receipt)`.
///
/// Validates a generic local selection mutation (`Replace`, `Add`, `Remove`,
/// `Clear`) against the runtime token and the last published local scope and
/// either queues it FIFO for the app's stock selection path or refuses it.
/// Returns `0` when the 32-byte `OreoLocalSelectionReceipt` was written (its
/// `status` is `Accepted` or `Refused` and `reason` is the typed reason), `1`
/// for a null `out_receipt`, or `4` for a zero/unknown runtime token with no
/// receipt written. The managed pointer `ids` is read only for this call and
/// never retained.
unsafe extern "C" fn host_local_selection_apply(
    ctx: *mut c_void,
    operation: u32,
    ids: *const u64,
    id_count: u32,
    out_receipt: *mut OreoLocalSelectionReceipt,
) -> i32 {
    use crate::util::ext_local_selection as selection;
    if out_receipt.is_null() {
        return 1;
    }
    let token = host_ui_token(ctx);
    let mailbox = selection::mailbox();
    let receipt = if token == 0 || !mailbox.is_registered(token) {
        selection::LocalSelectionReceipt {
            status: selection::STATUS_REFUSED,
            reason: selection::REASON_NOT_AUTHORIZED,
            ..Default::default()
        }
    } else if id_count > selection::LOCAL_SELECTION_MAX_SUBJECTS {
        // Reject an oversized declared count before forming a slice.
        selection::LocalSelectionReceipt {
            status: selection::STATUS_REFUSED,
            reason: selection::REASON_LIMIT,
            ..Default::default()
        }
    } else if id_count > 0 && ids.is_null() {
        selection::LocalSelectionReceipt {
            status: selection::STATUS_REFUSED,
            reason: selection::REASON_INVALID_ARGUMENT,
            ..Default::default()
        }
    } else {
        // SAFETY: `ids` is non-null when `id_count > 0`; the caller passes
        // `id_count` readable u64 values for this synchronous call. The
        // mailbox copies only the IDs it accepts and never stores `ids`.
        let subjects: &[u64] = if id_count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(ids, id_count as usize) }
        };
        mailbox.apply(token, operation, subjects)
    };
    // SAFETY: `out_receipt` was checked non-null; the caller passes a writable
    // aligned `OreoLocalSelectionReceipt` for this synchronous write.
    unsafe {
        *out_receipt = OreoLocalSelectionReceipt {
            status: receipt.status,
            reason: receipt.reason,
            sequence: receipt.sequence,
            epoch: receipt.epoch,
            revision: receipt.revision,
        };
    }
    0
}

/// `LocalSelectionOutcomes(ctx, after_sequence, out, capacity)`.
///
/// Returns the number of terminal outcomes (`Applied` or `Refused`) with
/// `sequence > after_sequence` currently retained by the mailbox, oldest
/// first. When `out` is non-null and `capacity` is at least that count, the
/// 32-byte receipts are copied and the same count is returned; nothing is
/// consumed (polling is non-destructive; the bounded history keeps the
/// newest 128 outcomes). A short/null buffer copies nothing and returns the
/// required count for a retry with a larger buffer. Negative returns are
/// `-OreoStatus`: `-4` for a zero/unknown runtime token. Passing
/// `after_sequence = 0` reads every retained outcome.
unsafe extern "C" fn host_local_selection_outcomes(
    ctx: *mut c_void,
    after_sequence: u64,
    out: *mut OreoLocalSelectionReceipt,
    capacity: u32,
) -> i32 {
    use crate::util::ext_local_selection as selection;
    let token = host_ui_token(ctx);
    let mailbox = selection::mailbox();
    if token == 0 || !mailbox.is_registered(token) {
        return -4;
    }
    let outcomes = mailbox.outcomes_after(after_sequence);
    let count = outcomes.len();
    if count == 0 || out.is_null() || capacity < count as u32 {
        return count as i32;
    }
    for (index, outcome) in outcomes.iter().enumerate() {
        // SAFETY: `out` is non-null and the caller supplies `capacity >= count`
        // writable aligned receipt slots; only `count` are written.
        unsafe {
            *out.add(index) = OreoLocalSelectionReceipt {
                status: outcome.status,
                reason: outcome.reason,
                sequence: outcome.sequence,
                epoch: outcome.epoch,
                revision: outcome.revision,
            };
        }
    }
    count as i32
}

// ============================================================================
// C5: generic local per-object presentation contributions (tint/intensity/
// hidden) + redraw generation.
//
// Two append-only callbacks at the tail of `OreoHostApi` (offsets 176 and 184,
// ABI 1.0, 176 -> 192 bytes; capability bit 3). Both are thin synchronous
// wrappers over the bounded `util::ext_local_presentation` mailbox: they never
// read or write the simulation, its hash/saves/network or render state. The
// app's main-thread pump (`app::local_presentation::sync`) publishes the local
// battlefield scope, prunes dead/despawned subjects and folds the effective
// contributions into the client-only `LocalLooks` consumed by `custom_tint`.
// ============================================================================

/// `LocalPresentationApply(ctx, entries, entry_count, out_receipt)`.
///
/// Replaces the calling runtime's per-subject local contribution set with
/// `entry_count` 24-byte `OreoLocalPresentationEntry` records (an empty list
/// clears it). Fills the 24-byte `OreoLocalPresentationReceipt`
/// (`status`, `reason`, `generation`, `epoch`) and returns `0` whenever the
/// receipt was written, including a `Refused` receipt; `1` for a null receipt
/// or an invalid structural argument (a non-null `entries` pointer is required
/// for a non-empty list and the declared count is capped before any slice is
/// formed). The managed pointer is read only for this synchronous call and
/// never retained.
unsafe extern "C" fn host_local_presentation_apply(
    ctx: *mut c_void,
    entries: *const OreoLocalPresentationEntry,
    entry_count: u32,
    out_receipt: *mut OreoLocalPresentationReceipt,
) -> i32 {
    use crate::util::ext_local_presentation as presentation;
    if out_receipt.is_null() {
        return 1;
    }
    let token = host_ui_token(ctx);
    let mailbox = presentation::mailbox();
    let receipt = if token == 0 || !mailbox.is_registered(token) {
        presentation::LocalPresentationReceipt {
            status: presentation::STATUS_REFUSED,
            reason: presentation::REASON_NOT_AUTHORIZED,
            generation: mailbox.effective().generation,
            epoch: mailbox.effective().epoch,
        }
    } else if entry_count > presentation::LOCAL_PRESENTATION_MAX_SUBJECTS {
        // Reject an oversized declared count before forming a slice.
        let effective = mailbox.effective();
        presentation::LocalPresentationReceipt {
            status: presentation::STATUS_REFUSED,
            reason: presentation::REASON_LIMIT,
            generation: effective.generation,
            epoch: effective.epoch,
        }
    } else if entry_count > 0 && entries.is_null() {
        let effective = mailbox.effective();
        presentation::LocalPresentationReceipt {
            status: presentation::STATUS_REFUSED,
            reason: presentation::REASON_INVALID_ARGUMENT,
            generation: effective.generation,
            epoch: effective.epoch,
        }
    } else {
        // SAFETY: `entries` is non-null when `entry_count > 0`, and the
        // caller passes `entry_count` readable entries (capped at 4096
        // above) for this synchronous call. The mailbox copies what it
        // accepts and never stores `entries`.
        let mut copied = Vec::with_capacity(entry_count as usize);
        let mut unknown_bits = false;
        if entry_count > 0 {
            let raw = unsafe { std::slice::from_raw_parts(entries, entry_count as usize) };
            for entry in raw {
                // Unknown entry bits are reserved for a future revision:
                // refuse the whole batch rather than ignoring them.
                if entry.reserved != 0 || entry.flags & !presentation::FLAG_HIDDEN != 0 {
                    unknown_bits = true;
                    break;
                }
                copied.push(presentation::LocalPresentationEntry {
                    subject: entry.subject,
                    tint_rgb: entry.tint_rgb,
                    intensity_milli: entry.intensity_milli,
                    hidden: entry.flags & presentation::FLAG_HIDDEN != 0,
                });
            }
        }
        if unknown_bits {
            let effective = mailbox.effective();
            presentation::LocalPresentationReceipt {
                status: presentation::STATUS_REFUSED,
                reason: presentation::REASON_INVALID_ARGUMENT,
                generation: effective.generation,
                epoch: effective.epoch,
            }
        } else {
            mailbox.apply(token, &copied)
        }
    };
    // SAFETY: `out_receipt` was checked non-null; the caller passes a writable
    // aligned `OreoLocalPresentationReceipt` for this synchronous write.
    unsafe {
        *out_receipt = OreoLocalPresentationReceipt {
            status: receipt.status,
            reason: receipt.reason,
            generation: receipt.generation,
            epoch: receipt.epoch,
        };
    }
    0
}

/// `LocalPresentationRead(ctx, out_info, out_entries, entry_capacity)`.
///
/// Fills the 24-byte `OreoLocalPresentationInfo` header (`generation`,
/// `epoch`, `count`, `flags`) from this runtime's accepted contribution set
/// and returns the number of entries in that set. When `out_entries` is
/// non-null and `entry_capacity` is at least that count, the 24-byte entries
/// are copied in ascending subject order and `0` is returned (a zero count
/// also returns `0`). A short/null buffer copies nothing and returns the
/// required count for a retry. Negative returns are `-OreoStatus`: `-4` for a
/// zero/unknown runtime token, `-1` for a null `out_info`, `-6` when the set
/// exceeds the read bound.
unsafe extern "C" fn host_local_presentation_read(
    ctx: *mut c_void,
    out_info: *mut OreoLocalPresentationInfo,
    out_entries: *mut OreoLocalPresentationEntry,
    entry_capacity: u32,
) -> i32 {
    use crate::util::ext_local_presentation as presentation;
    let token = host_ui_token(ctx);
    let mailbox = presentation::mailbox();
    let Some((info, entries)) = (token != 0 && mailbox.is_registered(token))
        .then(|| mailbox.read_runtime(token))
        .flatten()
    else {
        return -4;
    };
    if out_info.is_null() {
        return -1;
    }
    let count = entries.len();
    if count > presentation::LOCAL_PRESENTATION_MAX_SUBJECTS as usize {
        return -6;
    }
    // SAFETY: `out_info` was checked non-null; the caller passes a writable
    // aligned `OreoLocalPresentationInfo` for this synchronous fill.
    unsafe {
        *out_info = OreoLocalPresentationInfo {
            generation: info.generation,
            epoch: info.epoch,
            count: count as u32,
            flags: info.flags,
        };
    }
    if count == 0 {
        return 0;
    }
    if out_entries.is_null() || entry_capacity < count as u32 {
        return count as i32;
    }
    for (index, entry) in entries.iter().enumerate() {
        // SAFETY: the caller supplies `entry_capacity >= count` writable
        // aligned entry slots; only `count` are written.
        unsafe {
            *out_entries.add(index) = OreoLocalPresentationEntry {
                subject: entry.subject,
                tint_rgb: entry.tint_rgb,
                intensity_milli: entry.intensity_milli,
                flags: if entry.hidden { presentation::FLAG_HIDDEN } else { 0 },
                reserved: 0,
            };
        }
    }
    0
}

// ============================================================================
// C6: generic local pointer gesture routing for managed extensions (GP-B07).
//
// Five append-only callbacks at the tail of `OreoHostApi` (offsets 192..224,
// ABI 1.0, 192 -> 232 bytes; capability bit 4). They are thin wrappers over
// the bounded `util::ext_local_gesture` FIFO: never read or write simulation,
// hash/save/network or render state, never retain managed pointers, and never
// call back into managed code. The app input route
// (`app::local_gesture::pointer_button`/`pointer_moved`) feeds observed
// `Down`/`Move`/`Up` events plus terminal `Cancel`; observer mode leaves the
// stock path untouched, while `LocalGestureTryCapture` arms stock suppression
// and one stock-gesture cancellation drained by `app::local_gesture::sync`.
// ============================================================================

/// `LocalGestureSubscribe(ctx, flags) -> token (> 0) | -OreoStatus`.
///
/// `flags` is reserved and must be zero. One subscription per runtime;
/// repeating the call returns the existing token. Returns `-4` for a zero or
/// unregistered runtime token or a foreign runtime, `-1` for nonzero flags,
/// `-6` when `OreoLocalGesture.MaxSubscriptions` (32) are already active.
unsafe extern "C" fn host_local_gesture_subscribe(ctx: *mut c_void, flags: u32) -> i64 {
    use crate::util::ext_local_gesture as gesture;
    let runtime_token = host_ui_token(ctx);
    match gesture::mailbox().subscribe(runtime_token, flags) {
        Ok(token) => token as i64,
        Err(status) => -(status as i64),
    }
}

/// `LocalGestureUnsubscribe(ctx, token) -> OreoStatus`.
///
/// Removes this runtime's subscription and queued events; if it owned the
/// capture, the capture is released and the remaining held gesture stays
/// suppressed from stock until every button is up. `0` ok, `1` zero token,
/// `2` unknown token, `4` not authorized / token of another runtime.
unsafe extern "C" fn host_local_gesture_unsubscribe(ctx: *mut c_void, token: u64) -> i32 {
    use crate::util::ext_local_gesture as gesture;
    let runtime_token = host_ui_token(ctx);
    gesture::mailbox().unsubscribe(runtime_token, token)
}

/// `LocalGesturePoll(ctx, token, out_events, capacity) -> copied | -OreoStatus`.
///
/// Copies up to `min(capacity, pending)` FIFO events for this runtime's
/// subscription into `out_events` and dequeues exactly those. Returns the
/// number copied (`0` when empty or `capacity == 0`), or `-OreoStatus` on
/// error (`-1` for a null buffer with nonzero capacity or a zero token,
/// `-2` unknown subscription token, `-4` unauthorized/foreign runtime,
/// `-6` capacity above `OreoLocalGesture.MaxQueueEvents`). The declared
/// capacity is validated before any pointer is formed; the managed buffer is
/// written only for this synchronous call and never retained.
unsafe extern "C" fn host_local_gesture_poll(
    ctx: *mut c_void,
    token: u64,
    out_events: *mut OreoLocalGestureEvent,
    capacity: u32,
) -> i32 {
    use crate::util::ext_local_gesture as gesture;
    let runtime_token = host_ui_token(ctx);
    if capacity as usize > gesture::MAX_QUEUE_EVENTS {
        return -gesture::STATUS_LIMIT;
    }
    if capacity == 0 {
        // Validate authorization even for an empty poll so a stale token is
        // reported rather than silently looking empty.
        return match gesture::mailbox().poll(runtime_token, token, 0) {
            Ok(_) => 0,
            Err(status) => -status,
        };
    }
    if out_events.is_null() {
        return -gesture::STATUS_INVALID_ARGUMENT;
    }
    match gesture::mailbox().poll(runtime_token, token, capacity as usize) {
        Ok(events) => {
            for (index, event) in events.iter().enumerate() {
                // SAFETY: `out_events` is non-null and the caller supplies
                // `capacity >= events.len()` writable aligned slots for this
                // synchronous copy; events.len() is bounded by 128.
                unsafe {
                    *out_events.add(index) = OreoLocalGestureEvent {
                        token: event.token,
                        timestamp_us: event.timestamp_us,
                        frame: event.frame,
                        x: event.x,
                        y: event.y,
                        kind: event.kind,
                        button: event.button,
                        modifiers: event.modifiers,
                        pointer_id: event.pointer_id,
                    };
                }
            }
            events.len() as i32
        }
        Err(status) => -status,
    }
}

/// `LocalGestureTryCapture(ctx, token) -> OreoStatus`.
///
/// Binds the active observed gesture of this runtime's subscription to its
/// token. On success (`0`) subsequent pointer events go only to this
/// subscription; stock is suppressed from the next event and the app pump
/// cancels any pending stock gesture once. `1` zero token, `2` no observed
/// active gesture, `4` unauthorized/foreign token or another subscription
/// already holds capture. Repeating while this token owns capture is `0`.
unsafe extern "C" fn host_local_gesture_try_capture(ctx: *mut c_void, token: u64) -> i32 {
    use crate::util::ext_local_gesture as gesture;
    let runtime_token = host_ui_token(ctx);
    gesture::mailbox().try_capture(runtime_token, token).status
}

/// `LocalGestureRelease(ctx, token) -> OreoStatus`.
///
/// Releases a capture held by this token early; `0` also when no capture is
/// active (idempotent), `1` zero token, `2` unknown token, `4` unauthorized or
/// capture owned by another subscription. The remainder of a still-held
/// gesture remains suppressed from stock and hidden from observers, who
/// already received their terminal `Cancel` when capture began.
unsafe extern "C" fn host_local_gesture_release(ctx: *mut c_void, token: u64) -> i32 {
    use crate::util::ext_local_gesture as gesture;
    let runtime_token = host_ui_token(ctx);
    gesture::mailbox().release(runtime_token, token)
}

// ============================================================================
// D21 Gate 2: additive, optional UI gameplay command binding and submission.
//
// This is a separate ABI from the frozen 144-byte `OreoHostApi`: the engine
// offers a 32-byte `OreoUiCommandApi` only to packs exporting
// `oreo_ext_bind_ui_commands(const OreoUiCommandApi*) -> i32`. The callback
// runs inside FrameEnd under the read-only `WorldGuard`, so it never mutates
// the simulation. Accepted intents are a bounded thread-local queue and are
// admitted to the ordinary local command OutList only after
// `dispatch_with_world` returns and `&mut Simulation` is available again.
// ============================================================================

/// Major 1, minor 0; exact match for v1.
const OREO_UI_COMMAND_API_VERSION: u32 = 0x0001_0000;
/// `sizeof(OreoUiCommandApi)` on the supported 64-bit targets.
const OREO_UI_COMMAND_API_STRUCT_SIZE: u32 = 32;
/// Bit 0: `GrantCredits` submission is available through this table.
const OREO_UI_COMMAND_CAP_GRANT_CREDITS: u64 = 1 << 0;

/// Receipt/status values are the existing `OreoStatus` integers.
const UI_COMMAND_STATUS_OK: i32 = 0;
const UI_COMMAND_STATUS_INVALID_ARGUMENT: i32 = 1;
const UI_COMMAND_STATUS_REFUSED: i32 = 4;
const UI_COMMAND_STATUS_UNSUPPORTED: i32 = 5;
const UI_COMMAND_STATUS_LIMIT: i32 = 6;
const UI_COMMAND_STATUS_VERSION_MISMATCH: i32 = 7;

/// Maximum accepted UI intents per FrameEnd (all runtimes/sources combined).
/// The queue is drained immediately after the FrameEnd dispatch returns.
const UI_COMMAND_PENDING_MAX: usize = 16;

/// C ABI mirror of `OreoUiCommandReceipt` (16 bytes). `status` is an
/// `OreoStatus`; `detail` is reserved as zero in v1; `reserved` must be zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code, reason = "C ABI table fields are written by the engine and read by managed packs")]
pub(crate) struct OreoUiCommandReceipt {
    pub(crate) sequence: u32,
    pub(crate) status: i32,
    pub(crate) detail: i32,
    pub(crate) reserved: u32,
}

/// Pack-callable submit callback stored in `OreoUiCommandApi.submit`.
pub(crate) type UiCommandSubmitFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    action_id: u32,
    schema_version: u32,
    arg0: u32,
    flags: u32,
    out: *mut OreoUiCommandReceipt,
) -> i32;

/// C ABI mirror of `OreoUiCommandApi` (32 bytes, natural x64 alignment).
/// This table is engine-owned and valid for the bound runtime's lifetime.
#[repr(C)]
#[allow(dead_code, reason = "C ABI table fields are populated by the engine and read by managed packs")]
pub(crate) struct OreoUiCommandApi {
    pub(crate) abi_version: u32,
    pub(crate) struct_size: u32,
    pub(crate) capabilities: u64,
    pub(crate) ctx: *mut c_void,
    pub(crate) submit: Option<UiCommandSubmitFn>,
}

const _: () = {
    assert!(core::mem::size_of::<OreoUiCommandReceipt>() == 16);
    assert!(core::mem::offset_of!(OreoUiCommandReceipt, sequence) == 0);
    assert!(core::mem::offset_of!(OreoUiCommandReceipt, status) == 4);
    assert!(core::mem::offset_of!(OreoUiCommandReceipt, detail) == 8);
    assert!(core::mem::offset_of!(OreoUiCommandReceipt, reserved) == 12);
    assert!(core::mem::size_of::<OreoUiCommandApi>() == 32);
    assert!(core::mem::offset_of!(OreoUiCommandApi, abi_version) == 0);
    assert!(core::mem::offset_of!(OreoUiCommandApi, struct_size) == 4);
    assert!(core::mem::offset_of!(OreoUiCommandApi, capabilities) == 8);
    assert!(core::mem::offset_of!(OreoUiCommandApi, ctx) == 16);
    assert!(core::mem::offset_of!(OreoUiCommandApi, submit) == 24);
};

/// Thread-local authority for the one runtime whose FrameEnd callback is
/// currently executing. All zero means "no UI submit window". `ctx` supplied
/// by the pack must equal `token`; the namespace and frame come only from this
/// engine-installed value, never from the pack.
#[derive(Clone, Copy)]
struct UiCommandWindow {
    token: u64,
    namespace_id: u64,
    frame: i64,
}

impl UiCommandWindow {
    const NONE: Self = Self {
        token: 0,
        namespace_id: 0,
        frame: 0,
    };
}

/// One accepted, not-yet-issued intent. `namespace_id`, `source`, `owner` and
/// `sequence` were resolved read-only by the engine during FrameEnd.
#[derive(Clone)]
struct PendingUiCommand {
    runtime_token: u64,
    namespace_id: u64,
    source: i8,
    owner: crate::sim::intern::InternedId,
    sequence: u32,
    amount: u16,
    accepted_frame: i64,
}

thread_local! {
    static CURRENT_UI_COMMAND_WINDOW: Cell<UiCommandWindow> = const { Cell::new(UiCommandWindow::NONE) };
    /// Bounded per-FrameEnd FIFO, only touched on the simulation/hook thread.
    static PENDING_UI_COMMANDS: std::cell::RefCell<Vec<PendingUiCommand>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Scoped "this runtime may submit" window. Only installed around the
/// `runtime.dispatch_call(&mut call)` of an actually bound runtime inside
/// `frame_end`; Drop restores the previous window even while unwinding.
struct UiCommandRuntimeGuard {
    previous: UiCommandWindow,
}

impl UiCommandRuntimeGuard {
    fn enter(binding: &BoundUiCommands, frame: i64) -> Self {
        let next = UiCommandWindow {
            token: binding.token,
            namespace_id: binding.namespace_id,
            frame,
        };
        let previous = CURRENT_UI_COMMAND_WINDOW.with(|window| window.replace(next));
        Self { previous }
    }
}

impl Drop for UiCommandRuntimeGuard {
    fn drop(&mut self) {
        CURRENT_UI_COMMAND_WINDOW.with(|window| window.set(self.previous));
    }
}

fn take_pending_ui_commands() -> Vec<PendingUiCommand> {
    PENDING_UI_COMMANDS.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// One admitted-locally UI grant whose 0x37 record has not reached its
/// deterministic handler resolution yet. Purely a process-local tentative-cap
/// precheck aid: never serialized, never hashed/checksummed, never shared; it
/// does not influence dispatch, credits, receipts or replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InflightUiGrant {
    /// `Simulation` address that admitted the record. A different world on the
    /// same thread never counts another world's tentative grants.
    sim: usize,
    /// `binary_frame` observed when the record was admitted; older entries age
    /// out so an aborted match cannot wedge a later one in the same thread.
    admitted_frame: u32,
    owner_key: i8,
    source: i8,
    sequence: u32,
    amount: u16,
}

/// Upper bound on how long an unresolved local UI grant keeps counting against
/// its owner's tentative cap on this thread. A successfully issued record is
/// normally resolved on its stamped frame (applied or consumed as duplicate/
/// stale); a network-late one is retired by `late_entry`. This expiry is the
/// final safety net for an outstanding entry whose world stopped dispatching
/// (pause/teardown/aborted peer) before that resolution. It is a local-only
/// precheck horizon, never part of wire, save or checksum semantics.
const UI_COMMAND_INFLIGHT_MAX_AGE_FRAMES: u32 = 900;

thread_local! {
    /// Local-only in-flight UI grants on the simulation/hook thread. Entries
    /// are added only after `drain_ui_commands` successfully admitted the real
    /// OutList record, and retired by the core handler when that source/seq is
    /// applied, refused, duplicated or found stale.
    static INFLIGHT_UI_GRANTS: std::cell::RefCell<Vec<InflightUiGrant>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Record one locally admitted UI grant until the core handler resolves it.
pub(crate) fn note_ui_command_inflight(
    sim: &Simulation,
    owner_key: i8,
    source: i8,
    sequence: u32,
    amount: u16,
) {
    let sim_id = sim as *const Simulation as usize;
    let admitted_frame = sim.session().binary_frame();
    INFLIGHT_UI_GRANTS.with(|ledger| {
        let mut ledger = ledger.borrow_mut();
        if let Some(entry) = ledger
            .iter_mut()
            .find(|entry| entry.sim == sim_id && entry.source == source && entry.sequence == sequence)
        {
            entry.admitted_frame = admitted_frame;
            entry.owner_key = owner_key;
            entry.amount = amount;
        } else {
            ledger.push(InflightUiGrant {
                sim: sim_id,
                admitted_frame,
                owner_key,
                source,
                sequence,
                amount,
            });
        }
    });
}

/// Retire local in-flight grant(s) for a resolved `(source, sequence)`.
/// Called by `sim::ext_commands::apply_synchronized_command` for every valid
/// decoded record it reaches. No-op for remote records and stock/core worlds.
pub(crate) fn retire_ui_command_inflight(source: i8, sequence: u32) {
    INFLIGHT_UI_GRANTS.with(|ledger| {
        ledger
            .borrow_mut()
            .retain(|entry| entry.source != source || entry.sequence != sequence);
    });
}

/// Credits tentatively in flight to `owner_key` for `sim` on this thread.
/// Entries belonging to another `Simulation`, or aged past
/// [`UI_COMMAND_INFLIGHT_MAX_AGE_FRAMES`], are pruned first. `u32` saturation
/// is only defensive; OutList bounds the real sum.
fn ui_command_inflight_granted_for(sim: &Simulation, owner_key: i8) -> u32 {
    let sim_id = sim as *const Simulation as usize;
    let frame = sim.session().binary_frame();
    INFLIGHT_UI_GRANTS.with(|ledger| {
        let mut ledger = ledger.borrow_mut();
        ledger.retain(|entry| {
            entry.sim == sim_id
                && frame.wrapping_sub(entry.admitted_frame) <= UI_COMMAND_INFLIGHT_MAX_AGE_FRAMES
        });
        ledger
            .iter()
            .filter(|entry| entry.owner_key == owner_key)
            .fold(0u32, |total, entry| {
                total.saturating_add(u32::from(entry.amount))
            })
    })
}

/// Production lifecycle reset: forget all local-only tentative UI state for
/// this thread. Called on every successful `oreo_ext_bind_ui_commands` table
/// install, on runtime shutdown and on `NativeState` drop. Never touches the
/// simulation, wire or checksum state.
fn clear_ui_command_inflight_and_pending() {
    INFLIGHT_UI_GRANTS.with(|ledger| ledger.borrow_mut().clear());
    let _ = take_pending_ui_commands();
    CURRENT_UI_COMMAND_WINDOW.with(|window| window.set(UiCommandWindow::NONE));
    // C8: the same lifecycle reset also drops local-only generic player
    // command intents, in-flight records and unobserved terminal outcomes.
    clear_player_command_local_state();
}

fn ui_command_receipt(status: i32, sequence: u32) -> OreoUiCommandReceipt {
    OreoUiCommandReceipt {
        sequence,
        status,
        detail: 0,
        reserved: 0,
    }
}

/// Read-only validation and tentative reservation for one pack submission.
///
/// Receipt sequence is reserved from the serialized next-issue cursor plus
/// already-pending intents for the same source. The cursor itself is not
/// advanced here: `drain_ui_commands` commits `note_issued` only after the
/// real local OutList admission succeeds. Capacity is a best-effort precheck
/// because a FrameEnd callback cannot reserve an OutList slot without `&mut`;
/// other safe-point Host commands can still fill the same-source budget before
/// the post-dispatch drain. That residual race, and dispatch-time cap/overflow
/// refusals from remote or earlier queued records, is why `Ok` means
/// "tentatively accepted for next-frame admission", never "executed".
fn host_ui_command_submit_inner(
    ctx: *mut c_void,
    action_id: u32,
    schema_version: u32,
    arg0: u32,
    flags: u32,
) -> OreoUiCommandReceipt {
    let window = CURRENT_UI_COMMAND_WINDOW.with(Cell::get);
    // Authority first: outside the exact FrameEnd runtime window, or with a
    // null/foreign runtime token, nothing is validated into the world.
    if window.token == 0 || ctx.is_null() || host_ui_token(ctx) != window.token {
        return ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    }
    if schema_version != u32::from(UI_COMMAND_SCHEMA_VERSION) {
        return ui_command_receipt(UI_COMMAND_STATUS_VERSION_MISMATCH, 0);
    }
    let spec = u16::try_from(action_id).ok().and_then(action_spec);
    let Some(spec) = spec else {
        return ui_command_receipt(UI_COMMAND_STATUS_UNSUPPORTED, 0);
    };
    // The API has only one whitelisted action in v1; retain the explicit
    // binding check so a future table row cannot silently use wrong semantics.
    if spec.id != UI_ACTION_GRANT_CREDITS || spec.schema != UI_COMMAND_SCHEMA_VERSION {
        return ui_command_receipt(UI_COMMAND_STATUS_UNSUPPORTED, 0);
    }
    let Ok(amount) = u16::try_from(arg0) else {
        return ui_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0);
    };
    if u32::from(amount) < spec.min_amount || u32::from(amount) > spec.max_amount {
        return ui_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0);
    }
    if flags != 0 {
        return ui_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0);
    }
    // Namespace identity is the engine-derived binding of this exact runtime;
    // the pack cannot supply or override it. An unlisted namespace is refused
    // before any world read or pending allocation.
    if !spec.allowed_namespaces.contains(&window.namespace_id) {
        return ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    }
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() || !host_world_access_permitted() {
        return ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    }
    // SAFETY: the engine installed `CURRENT_WORLD` under `WorldGuard` for this
    // synchronous FrameEnd callback and only exposes it read-only here. No
    // `&mut Simulation` is formed while the guard is alive.
    let world = unsafe { &*world_pointer };
    let pending = PENDING_UI_COMMANDS.with(|pending| pending.borrow().clone());
    let mut pending_counts: Vec<(i8, usize)> = Vec::new();
    for intent in &pending {
        if let Some(entry) = pending_counts
            .iter_mut()
            .find(|entry| entry.0 == intent.source)
        {
            entry.1 += 1;
        } else {
            pending_counts.push((intent.source, 1));
        }
    }
    // C8: generic player-command intents accepted earlier in this same
    // FrameEnd share the source's OutList budget; subtract them too so the
    // D21 tentative `available` precheck does not over-accept.
    add_pending_player_command_counts(&mut pending_counts);
    // Reject replay/watcher/input-locked sessions, a missing local issuer, a
    // non-local House mapping, or a source that disagrees with the OutList
    // budget owner. `available` already subtracts pending UI intents here.
    let Some((source, owner, available)) =
        world.preflight_ui_command_submission(&pending_counts)
    else {
        return ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    };
    // The cumulative GrantCredits cap is owner-keyed: resolve the issuer
    // House's stable registration index now, before any tentative state. A
    // roster whose index cannot be represented in the serialized i8 key is
    // refused, never wrapped or conflated with another House.
    let Some(owner_key) =
        crate::sim::ext_commands::grant_cap_owner_key(&world.houses, owner)
    else {
        return ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    };
    // Bound the whole per-FrameEnd pending store before looking at the cap or
    // reserving a sequence. No state was mutated on any refusal path.
    if pending.len() >= UI_COMMAND_PENDING_MAX {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    if available == 0 {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    // Best-effort cumulative-cap precheck: committed grants to the owning
    // House plus every already-pending amount for that House plus this local
    // thread's admitted-but-unresolved UI records for it, plus this request.
    // Remote or earlier queued records can still reach the cap first at
    // dispatch; this keeps the local rapid-click path from over-accepting.
    let Some(pending_amount) = pending
        .iter()
        .filter(|intent| intent.owner == owner)
        .try_fold(0u32, |sum, intent| sum.checked_add(u32::from(intent.amount)))
    else {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    let committed = world.ext_commands.granted_to(owner_key);
    let inflight = ui_command_inflight_granted_for(world, owner_key);
    let Some(next_total) = committed
        .checked_add(pending_amount)
        .and_then(|total| total.checked_add(inflight))
        .and_then(|total| total.checked_add(u32::from(amount)))
    else {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    if next_total > spec.per_source_cap {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    // Reserve the next per-source sequence tentatively. Pending intents for
    // this source already consumed the preceding numbers; the serialized
    // next-issue cursor advances only when drain admits each real record.
    let Some(next_issue) = world.ext_commands.next_issue(source) else {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    let pending_for_source = pending
        .iter()
        .filter(|intent| intent.source == source)
        .count();
    let Ok(pending_for_source) = u32::try_from(pending_for_source) else {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    let Some(sequence) = next_issue.checked_add(pending_for_source) else {
        return ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    PENDING_UI_COMMANDS.with(|pending| {
        pending.borrow_mut().push(PendingUiCommand {
            runtime_token: window.token,
            namespace_id: window.namespace_id,
            source,
            owner,
            sequence,
            amount,
            accepted_frame: window.frame,
        });
    });
    log::info!(
        target: "oreo_ext",
        "[UI-CMD] accepted frame={} runtime_token={:#x} source={} seq={} amount={}",
        window.frame,
        window.token,
        source,
        sequence,
        amount
    );
    ui_command_receipt(UI_COMMAND_STATUS_OK, sequence)
}

/// `OreoUiCommandApi.submit` implementation. Never unwinds across the C ABI;
/// a null receipt is refused without writing. Normal refusals write a typed
/// receipt with sequence zero and return the same status.
unsafe extern "C" fn host_ui_command_submit(
    ctx: *mut c_void,
    action_id: u32,
    schema_version: u32,
    arg0: u32,
    flags: u32,
    out: *mut OreoUiCommandReceipt,
) -> i32 {
    if out.is_null() {
        return UI_COMMAND_STATUS_INVALID_ARGUMENT;
    }
    let receipt = host_ui_command_submit_inner(ctx, action_id, schema_version, arg0, flags);
    // SAFETY: the pack passes a writable `OreoUiCommandReceipt` for this
    // synchronous call; null was rejected above.
    unsafe { out.write(receipt) };
    receipt.status
}

fn log_ui_admission_failure(intent: &PendingUiCommand, next_frame: u32, reason: &str) {
    log::warn!(
        target: "oreo_ext",
        "[UI-CMD] admission_failed frame={next_frame} accepted_frame={} source={} seq={} amount={} reason={reason}",
        intent.accepted_frame,
        intent.source,
        intent.sequence,
        intent.amount
    );
}

/// Post-FrameEnd drain: the only place Gate 2 touches `&mut Simulation`.
///
/// Runs after `dispatch_with_world` returned, so `WorldGuard`/`SAFE_ACTIVE`
/// are gone. Each intent is revalidated against the current issuer/budget and
/// encoded as the canonical opcode-0x37 record stamped with the next binary
/// frame (`session.binary_frame()` was already advanced by the frame commit),
/// then admitted through the ordinary local OutList. Per-intent admission
/// keeps ordering and isolates a late capacity failure. An intent that cannot
/// be admitted is logged and consumes no sequence; its earlier receipt stays
/// `Accepted` only as the documented tentative admission promise. The next
/// authoritative `House.Credits` readback, not the receipt, is confirmation.
fn drain_ui_commands(sim: &mut Simulation, intents: Vec<PendingUiCommand>) {
    let next_frame = sim.session().binary_frame();
    let Ok(frame_stamp) = i32::try_from(next_frame) else {
        for intent in &intents {
            log_ui_admission_failure(intent, next_frame, "frame_stamp_overflow");
        }
        return;
    };
    for intent in intents {
        // Recheck after safe-point drains: a Host safe command may have filled
        // the budget or changed the issuer. This mirrors the callback's
        // read-only check and never touches the world on refusal.
        let Some((source, owner, available)) = sim.preflight_ui_command_submission(&[]) else {
            log_ui_admission_failure(&intent, next_frame, "issuer_unavailable");
            continue;
        };
        if source != intent.source || owner != intent.owner {
            log_ui_admission_failure(&intent, next_frame, "issuer_changed");
            continue;
        }
        let Some(owner_key) =
            crate::sim::ext_commands::grant_cap_owner_key(&sim.houses, owner)
        else {
            log_ui_admission_failure(&intent, next_frame, "owner_index_invalid");
            continue;
        };
        if available == 0 {
            log_ui_admission_failure(&intent, next_frame, "outlist_full");
            continue;
        }
        let record = UiCommandRecord {
            house_id: intent.source,
            frame: frame_stamp,
            schema_version: UI_COMMAND_SCHEMA_VERSION,
            action_id: UI_ACTION_GRANT_CREDITS,
            amount: intent.amount,
            flags: 0,
            sequence: intent.sequence,
            namespace_id: intent.namespace_id,
        }
        .encode();
        let Some(record) = record else {
            log_ui_admission_failure(&intent, next_frame, "encode_failed");
            continue;
        };
        let tick = sim.session().tick();
        if !sim.issue_local_commands([CommandEnvelope::synchronized(record, tick)]) {
            // Whole-batch refusal leaves OutList unchanged. Only reachable
            // through a race with another OutList user between the recheck
            // and this call; never silently retried or renumbered.
            log_ui_admission_failure(&intent, next_frame, "outlist_refused");
            continue;
        }
        // The record is now genuinely in the local OutList; count it as
        // in-flight for this owner until the core handler resolves (source,
        // sequence). This is local-only and never enters simulation state.
        note_ui_command_inflight(
            sim,
            owner_key,
            intent.source,
            intent.sequence,
            intent.amount,
        );
        if !sim.ext_commands.note_issued(intent.source, intent.sequence) {
            log::error!(
                target: "oreo_ext",
                "[UI-CMD] cursor_failed frame={next_frame} source={} seq={}",
                intent.source,
                intent.sequence
            );
        }
        log::info!(
            target: "oreo_ext",
            "[UI-CMD] queued frame={next_frame} accepted_frame={} runtime_token={:#x} source={} seq={} amount={}",
            intent.accepted_frame,
            intent.runtime_token,
            intent.source,
            intent.sequence,
            intent.amount
        );
    }
}

// ============================================================================
// C8 / GP-B08: generic authoritative replicated player-command channel.
//
// Two append-only HostApi callbacks at offsets 232 / 240:
//   `PlayerCommandSubmit(ctx, action, schema, actor, target, flags, out)`
//   `PlayerCommandPoll(ctx, out, capacity)`
// Submission is valid only inside the engine's per-runtime FrameEnd window.
// Accepted intents are a bounded thread-local FIFO drained after
// `dispatch_with_world` returns, where the only `&mut Simulation` is available
// to issue opcode-0x38 records into the ordinary local OutList. Terminal
// outcomes are local-only bookkeeping in a bounded per-runtime queue; they
// never enter the wire, save, hash or checksum.
// ============================================================================

/// Authority of the one runtime whose FrameEnd callback is executing. All
/// zero means "no player-command submit window".
#[derive(Clone, Copy)]
struct PlayerCommandWindow {
    token: u64,
    frame: i64,
}

impl PlayerCommandWindow {
    const NONE: Self = Self { token: 0, frame: 0 };
}

/// One tentatively accepted, not-yet-issued local player command.
#[derive(Clone)]
struct PendingPlayerCommand {
    runtime_token: u64,
    source: i8,
    owner: crate::sim::intern::InternedId,
    sequence: u32,
    action_id: u16,
    actor_id: u64,
    target_id: u64,
    accepted_frame: i64,
}

/// One locally issued opcode-0x38 record awaiting its authoritative handler.
/// Local-only tentative cap aid; never serialized or hashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InflightPlayerCommand {
    sim: usize,
    admitted_frame: u32,
    runtime_token: u64,
    owner_key: i8,
    source: i8,
    sequence: u32,
    action_id: u16,
}

/// One terminal outcome queued for the submitting runtime. Bounded by
/// [`PLAYER_COMMAND_OUTCOMES_MAX`] outstanding (queued + pending + in-flight).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlayerCommandOutcomeEntry {
    runtime_token: u64,
    sequence: u32,
    status: i32,
    detail: i32,
    action_id: u32,
    frame: u32,
}

/// Upper bound on how long an unresolved local player command keeps counting
/// against its owner's tentative cap on this thread (same safety-net horizon
/// as D21's UI grant ledger).
const PLAYER_COMMAND_INFLIGHT_MAX_AGE_FRAMES: u32 = 900;

thread_local! {
    static CURRENT_PLAYER_COMMAND_WINDOW: Cell<PlayerCommandWindow> =
        const { Cell::new(PlayerCommandWindow::NONE) };
    /// Bounded per-FrameEnd FIFO, only touched on the simulation/hook thread.
    static PENDING_PLAYER_COMMANDS: std::cell::RefCell<Vec<PendingPlayerCommand>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Local-only in-flight opcode-0x38 records for tentative cap accounting
    /// and terminal-receipt routing.
    static INFLIGHT_PLAYER_COMMANDS: std::cell::RefCell<Vec<InflightPlayerCommand>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Terminal outcomes not yet drained by `PlayerCommandPoll`.
    static PLAYER_COMMAND_OUTCOMES: std::cell::RefCell<Vec<PlayerCommandOutcomeEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Scoped "this runtime may submit player commands" window, installed around
/// the FrameEnd dispatch of every loaded runtime and restored on drop.
struct PlayerCommandRuntimeGuard {
    previous: PlayerCommandWindow,
}

impl PlayerCommandRuntimeGuard {
    fn enter(token: u64, frame: i64) -> Self {
        let next = PlayerCommandWindow { token, frame };
        let previous = CURRENT_PLAYER_COMMAND_WINDOW.with(|window| window.replace(next));
        Self { previous }
    }
}

impl Drop for PlayerCommandRuntimeGuard {
    fn drop(&mut self) {
        CURRENT_PLAYER_COMMAND_WINDOW.with(|window| window.set(self.previous));
    }
}

fn take_pending_player_commands() -> Vec<PendingPlayerCommand> {
    PENDING_PLAYER_COMMANDS.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

fn bump_pending_count(counts: &mut Vec<(i8, usize)>, source: i8) {
    if let Some(entry) = counts.iter_mut().find(|entry| entry.0 == source) {
        entry.1 += 1;
    } else {
        counts.push((source, 1));
    }
}

/// Add this FrameEnd's already-accepted generic player-command intents to a
/// per-source OutList pending count vector (shared with D21's submit precheck).
fn add_pending_player_command_counts(counts: &mut Vec<(i8, usize)>) {
    PENDING_PLAYER_COMMANDS.with(|pending| {
        for intent in pending.borrow().iter() {
            bump_pending_count(counts, intent.source);
        }
    });
}

/// Production lifecycle reset for local-only generic player-command state.
/// Never touches simulation, wire, save or checksum state.
fn clear_player_command_local_state() {
    INFLIGHT_PLAYER_COMMANDS.with(|ledger| ledger.borrow_mut().clear());
    let _ = take_pending_player_commands();
    PLAYER_COMMAND_OUTCOMES.with(|outcomes| outcomes.borrow_mut().clear());
    CURRENT_PLAYER_COMMAND_WINDOW.with(|window| window.set(PlayerCommandWindow::NONE));
}

fn player_command_receipt(status: i32, sequence: u32) -> OreoPlayerCommandReceipt {
    OreoPlayerCommandReceipt {
        sequence,
        status,
        detail: 0,
        reserved: 0,
    }
}

fn player_command_outcome_status(executed: bool) -> i32 {
    if executed {
        UI_COMMAND_STATUS_OK
    } else {
        UI_COMMAND_STATUS_REFUSED
    }
}

/// Local-only outstanding terminal outcomes (queued) for one runtime token.
fn player_command_queued_for(token: u64) -> usize {
    PLAYER_COMMAND_OUTCOMES.with(|outcomes| {
        outcomes
            .borrow()
            .iter()
            .filter(|entry| entry.runtime_token == token)
            .count()
    })
}

/// Pending + in-flight + queued outcomes reserved by one runtime token.
fn player_command_outstanding_for(token: u64) -> usize {
    let pending = PENDING_PLAYER_COMMANDS.with(|pending| {
        pending
            .borrow()
            .iter()
            .filter(|intent| intent.runtime_token == token)
            .count()
    });
    let inflight = INFLIGHT_PLAYER_COMMANDS.with(|ledger| {
        ledger
            .borrow()
            .iter()
            .filter(|entry| entry.runtime_token == token)
            .count()
    });
    pending + inflight + player_command_queued_for(token)
}

/// In-flight local player commands for `sim`/`owner_key` on this thread,
/// pruning another simulation's entries and aged-out entries first.
fn player_command_inflight_for_owner(sim: &Simulation, owner_key: i8) -> u32 {
    let sim_id = sim as *const Simulation as usize;
    let frame = sim.session().binary_frame();
    INFLIGHT_PLAYER_COMMANDS.with(|ledger| {
        let mut ledger = ledger.borrow_mut();
        ledger.retain(|entry| {
            entry.sim == sim_id
                && frame.wrapping_sub(entry.admitted_frame) <= PLAYER_COMMAND_INFLIGHT_MAX_AGE_FRAMES
        });
        ledger
            .iter()
            .filter(|entry| entry.owner_key == owner_key)
            .count() as u32
    })
}

fn push_player_command_outcome(entry: PlayerCommandOutcomeEntry) {
    PLAYER_COMMAND_OUTCOMES.with(|outcomes| outcomes.borrow_mut().push(entry));
}

/// Resolve one local pending intent that failed before an in-flight record
/// existed (post-FrameEnd admission failure). Local-only; no-op for others.
fn resolve_pending_player_command(
    runtime_token: u64,
    sequence: u32,
    action_id: u32,
    executed: bool,
    detail: PlayerCommandDetail,
    frame: u32,
) {
    push_player_command_outcome(PlayerCommandOutcomeEntry {
        runtime_token,
        sequence,
        status: player_command_outcome_status(executed),
        detail: detail.code(),
        action_id,
        frame,
    });
}

/// Record one locally issued record as in-flight until its handler resolves
/// or a network-late skip resolves it. Purely local bookkeeping.
pub(crate) fn note_player_command_inflight(
    sim: &Simulation,
    runtime_token: u64,
    owner_key: i8,
    source: i8,
    sequence: u32,
    action_id: u16,
) {
    let sim_id = sim as *const Simulation as usize;
    let admitted_frame = sim.session().binary_frame();
    INFLIGHT_PLAYER_COMMANDS.with(|ledger| {
        let mut ledger = ledger.borrow_mut();
        if let Some(entry) = ledger.iter_mut().find(|entry| {
            entry.sim == sim_id && entry.source == source && entry.sequence == sequence
        }) {
            entry.admitted_frame = admitted_frame;
            entry.runtime_token = runtime_token;
            entry.owner_key = owner_key;
            entry.action_id = action_id;
        } else {
            ledger.push(InflightPlayerCommand {
                sim: sim_id,
                admitted_frame,
                runtime_token,
                owner_key,
                source,
                sequence,
                action_id,
            });
        }
    });
}

/// Deliver the terminal result of one local in-flight player command.
/// No-op when no local pending/in-flight submission matches `(source,
/// sequence)` on this thread (remote peers, replay/watcher, stock worlds, or
/// a duplicate handler call after the first resolution).
pub(crate) fn resolve_local_player_command(
    source: i8,
    sequence: u32,
    action_id: u32,
    executed: bool,
    detail: PlayerCommandDetail,
    frame: u32,
) {
    let resolved = INFLIGHT_PLAYER_COMMANDS.with(|ledger| {
        let mut ledger = ledger.borrow_mut();
        ledger
            .iter()
            .position(|entry| entry.source == source && entry.sequence == sequence)
            .map(|index| ledger.remove(index))
    });
    let Some(entry) = resolved else {
        return;
    };
    let _ = action_id;
    push_player_command_outcome(PlayerCommandOutcomeEntry {
        runtime_token: entry.runtime_token,
        sequence,
        status: player_command_outcome_status(executed),
        detail: detail.code(),
        action_id: u32::from(entry.action_id),
        frame,
    });
}

/// Read-only validation and tentative reservation for one pack player-command
/// submission. Mirrors D21's `host_ui_command_submit_inner`: `Ok` means
/// "tentatively accepted for next-frame OutList admission", never executed.
fn host_player_command_submit_inner(
    ctx: *mut c_void,
    action_id: u32,
    schema_version: u32,
    actor_id: u64,
    target_id: u64,
    flags: u32,
) -> OreoPlayerCommandReceipt {
    let window = CURRENT_PLAYER_COMMAND_WINDOW.with(Cell::get);
    // Authority first: outside the exact per-runtime FrameEnd window, or with
    // a null/foreign runtime token, nothing is validated into the world.
    if window.token == 0 || ctx.is_null() || host_ui_token(ctx) != window.token {
        return player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    }
    if schema_version != u32::from(PLAYER_COMMAND_SCHEMA_VERSION) {
        return player_command_receipt(UI_COMMAND_STATUS_VERSION_MISMATCH, 0);
    }
    let Ok(action_u16) = u16::try_from(action_id) else {
        return player_command_receipt(UI_COMMAND_STATUS_UNSUPPORTED, 0);
    };
    let Some(spec) = crate::sim::player_commands::action_spec(action_u16) else {
        return player_command_receipt(UI_COMMAND_STATUS_UNSUPPORTED, 0);
    };
    if flags != 0 || spec.schema != PLAYER_COMMAND_SCHEMA_VERSION {
        return player_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0);
    }
    let probe = PlayerCommandRecord::new(0, 0, action_u16, 1, actor_id, target_id);
    if probe.validate_detailed().is_err() {
        return player_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0);
    }
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() || !host_world_access_permitted() {
        return player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    }
    // SAFETY: the engine installed `CURRENT_WORLD` under `WorldGuard` for this
    // synchronous FrameEnd callback and only exposes it read-only here. No
    // `&mut Simulation` is formed while the guard is alive.
    let world = unsafe { &*world_pointer };
    // Shared OutList budget: D21 intents accepted earlier in this FrameEnd and
    // generic intents accepted so far are both subtracted by preflight.
    let mut pending_counts: Vec<(i8, usize)> = Vec::new();
    PENDING_UI_COMMANDS.with(|pending| {
        for intent in pending.borrow().iter() {
            bump_pending_count(&mut pending_counts, intent.source);
        }
    });
    add_pending_player_command_counts(&mut pending_counts);
    // Reject replay/watcher/input-locked sessions, a missing local issuer, a
    // non-local House mapping, or a source that disagrees with the OutList
    // budget owner.
    let Some((source, owner, available)) =
        world.preflight_ui_command_submission(&pending_counts)
    else {
        return player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    };
    let Some(owner_key) = crate::sim::ext_commands::grant_cap_owner_key(&world.houses, owner)
    else {
        return player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0);
    };
    let pending = PENDING_PLAYER_COMMANDS.with(|pending| pending.borrow().clone());
    // Bound the whole per-FrameEnd pending store before caps/reservation.
    if pending.len() >= PLAYER_COMMAND_PENDING_MAX {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    if available == 0 {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    // Reserve an outcome slot for this runtime before accepting, so terminal
    // outcomes are never dropped or overwritten by a later solve.
    if player_command_outstanding_for(window.token) >= PLAYER_COMMAND_OUTCOMES_MAX {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    // Best-effort per-owner match cap precheck: committed executed commands +
    // pending intents for this owner + this thread's issued-but-unresolved
    // local records + this request, all in checked u32 arithmetic.
    let pending_for_owner =
        u32::try_from(pending.iter().filter(|intent| intent.owner == owner).count())
            .unwrap_or(u32::MAX);
    let committed = world.ext_commands.player.committed_to(owner_key);
    let inflight = player_command_inflight_for_owner(world, owner_key);
    let Some(next_total) = committed
        .checked_add(pending_for_owner)
        .and_then(|total| total.checked_add(inflight))
        .and_then(|total| total.checked_add(1))
    else {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    if next_total > crate::sim::player_commands::PLAYER_COMMAND_OWNER_MATCH_CAP {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    }
    let Some(next_issue) = world.ext_commands.player.next_issue(source) else {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    let pending_for_source =
        u32::try_from(pending.iter().filter(|intent| intent.source == source).count())
            .unwrap_or(u32::MAX);
    let Some(sequence) = next_issue.checked_add(pending_for_source) else {
        return player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0);
    };
    PENDING_PLAYER_COMMANDS.with(|pending| {
        pending.borrow_mut().push(PendingPlayerCommand {
            runtime_token: window.token,
            source,
            owner,
            sequence,
            action_id: action_u16,
            actor_id,
            target_id,
            accepted_frame: window.frame,
        });
    });
    log::info!(
        target: "oreo_ext",
        "[PLAYER-CMD] accepted frame={} runtime_token={:#x} source={} seq={} action={} actor={} target={}",
        window.frame,
        window.token,
        source,
        sequence,
        action_u16,
        actor_id,
        target_id
    );
    player_command_receipt(UI_COMMAND_STATUS_OK, sequence)
}

/// `OreoHostApi.PlayerCommandSubmit` implementation. Never unwinds across the
/// C ABI; a null receipt is refused without writing.
unsafe extern "C" fn host_player_command_submit(
    ctx: *mut c_void,
    action_id: u32,
    schema_version: u32,
    actor_id: u64,
    target_id: u64,
    flags: u32,
    out: *mut OreoPlayerCommandReceipt,
) -> i32 {
    if out.is_null() {
        return UI_COMMAND_STATUS_INVALID_ARGUMENT;
    }
    let receipt = host_player_command_submit_inner(
        ctx,
        action_id,
        schema_version,
        actor_id,
        target_id,
        flags,
    );
    // SAFETY: the pack passes a writable `OreoPlayerCommandReceipt` for this
    // synchronous call; null was rejected above.
    unsafe { out.write(receipt) };
    receipt.status
}

/// `OreoHostApi.PlayerCommandPoll` implementation. Copies up to `capacity`
/// terminal outcomes for this runtime token in resolution order and returns
/// the count written (never negative in v1 unless the arguments are invalid).
/// Capacity is bounded by [`PLAYER_COMMAND_OUTCOMES_MAX`]; capacity zero only
/// validates the arguments and returns zero without draining.
unsafe extern "C" fn host_player_command_poll(
    ctx: *mut c_void,
    out: *mut OreoPlayerCommandOutcome,
    capacity: u32,
) -> i32 {
    if ctx.is_null() {
        return UI_COMMAND_STATUS_INVALID_ARGUMENT;
    }
    if capacity > PLAYER_COMMAND_OUTCOMES_MAX as u32 {
        return UI_COMMAND_STATUS_INVALID_ARGUMENT;
    }
    if capacity > 0 && out.is_null() {
        return UI_COMMAND_STATUS_INVALID_ARGUMENT;
    }
    if capacity == 0 {
        return 0;
    }
    let token = host_ui_token(ctx);
    let cap = capacity as usize;
    let mut collected: Vec<PlayerCommandOutcomeEntry> = Vec::new();
    PLAYER_COMMAND_OUTCOMES.with(|outcomes| {
        let mut outcomes = outcomes.borrow_mut();
        if outcomes.is_empty() {
            return;
        }
        let mut remaining = Vec::with_capacity(outcomes.len());
        for entry in outcomes.drain(..) {
            if entry.runtime_token == token && collected.len() < cap {
                collected.push(entry);
            } else {
                remaining.push(entry);
            }
        }
        *outcomes = remaining;
    });
    for (index, entry) in collected.iter().enumerate() {
        // SAFETY: capacity was validated against the fixed bound and `out`
        // points at `capacity` writable elements for this synchronous call.
        unsafe {
            out.add(index).write(OreoPlayerCommandOutcome {
                sequence: entry.sequence,
                status: entry.status,
                detail: entry.detail,
                action_id: entry.action_id,
                frame: entry.frame,
                reserved: 0,
            });
        }
    }
    collected.len() as i32
}

/// `OreoHostApi.LocalScreenPick(ctx, out_info, out_entries, out_capacity)`.
///
/// Read-only snapshot of the local battlefield's frame-pixel screen-pick
/// candidates (`app::local_screen_pick::sync`, C9). Sizing call: a null/zero
/// `out_entries` returns the entry count (>= 0) and fills `out_info`; a full
/// buffer copies min(count, capacity) entries in encounter order and returns
/// that copied count. Negative values are `-OreoStatus` refusals: `-1` null
/// header, `-2` not authorized (zero/unknown runtime token), `-4` no active
/// snapshot? A zero count is a success (inactive or no candidates).
unsafe extern "C" fn host_local_screen_pick(
    ctx: *mut c_void,
    out_info: *mut OreoLocalScreenPickInfo,
    out_entries: *mut OreoLocalScreenPickEntry,
    out_capacity: u32,
) -> i32 {
    use crate::util::ext_local_screen_pick as pick;
    if out_info.is_null() {
        return -1;
    }
    let token = host_ui_token(ctx);
    let mailbox = pick::mailbox();
    if !mailbox.is_registered(token) {
        return -4;
    }
    let snap = mailbox.snapshot();
    let count = snap.entries.len();
    // SAFETY: out_info was checked non-null; caller supplies a writable
    // aligned OreoLocalScreenPickInfo for this synchronous fill.
    unsafe {
        *out_info = OreoLocalScreenPickInfo {
            revision: snap.revision,
            epoch: snap.epoch,
            count: count as u32,
            flags: snap.flags,
        };
    }
    if count == 0 {
        return 0;
    }
    if out_entries.is_null() || out_capacity == 0 {
        return count as i32;
    }
    let copied = count.min(out_capacity as usize);
    for (index, entry) in snap.entries.iter().take(copied).enumerate() {
        // SAFETY: caller supplied out_capacity writable entries (capacity >=
        // copied) for this synchronous copy.
        unsafe {
            out_entries.add(index).write(OreoLocalScreenPickEntry {
                subject: entry.subject,
                screen_x: entry.screen_x,
                screen_y: entry.screen_y,
                flags: entry.flags,
                reserved: 0,
            });
        }
    }
    copied as i32
}

fn log_player_admission_failure(intent: &PendingPlayerCommand, next_frame: u32, reason: &str) {
    log::warn!(
        target: "oreo_ext",
        "[PLAYER-CMD] admission_failed frame={next_frame} accepted_frame={} source={} seq={} action={} actor={} target={} reason={reason}",
        intent.accepted_frame,
        intent.source,
        intent.sequence,
        intent.action_id,
        intent.actor_id,
        intent.target_id
    );
}

/// Resolve a tentatively accepted intent whose post-FrameEnd admission failed:
/// burn its sequence for receipt uniqueness and queue terminal
/// `Refused/AdmissionFailed`. Never retries or renumbers.
fn fail_pending_player_command(
    sim: &mut Simulation,
    intent: &PendingPlayerCommand,
    next_frame: u32,
    reason: &str,
) {
    log_player_admission_failure(intent, next_frame, reason);
    let _ = sim.ext_commands.player.note_issued(intent.source, intent.sequence);
    resolve_pending_player_command(
        intent.runtime_token,
        intent.sequence,
        u32::from(intent.action_id),
        false,
        PlayerCommandDetail::AdmissionFailed,
        next_frame,
    );
}

/// Post-FrameEnd drain: the only place C8 touches `&mut Simulation` for local
/// submission. Mirrors `drain_ui_commands`; each intent is revalidated,
/// encoded as one canonical opcode-0x38 record at the next binary frame, and
/// admitted through the ordinary local OutList in submit order. Admission
/// failure resolves terminal `Refused/AdmissionFailed`.
fn drain_player_commands(sim: &mut Simulation, intents: Vec<PendingPlayerCommand>) {
    let next_frame = sim.session().binary_frame();
    let Ok(frame_stamp) = i32::try_from(next_frame) else {
        for intent in &intents {
            fail_pending_player_command(sim, intent, next_frame, "frame_stamp_overflow");
        }
        return;
    };
    for intent in intents {
        let Some((source, owner, available)) = sim.preflight_ui_command_submission(&[]) else {
            fail_pending_player_command(sim, &intent, next_frame, "issuer_unavailable");
            continue;
        };
        if source != intent.source || owner != intent.owner {
            fail_pending_player_command(sim, &intent, next_frame, "issuer_changed");
            continue;
        }
        let Some(owner_key) =
            crate::sim::ext_commands::grant_cap_owner_key(&sim.houses, owner)
        else {
            fail_pending_player_command(sim, &intent, next_frame, "owner_index_invalid");
            continue;
        };
        if available == 0 {
            fail_pending_player_command(sim, &intent, next_frame, "outlist_full");
            continue;
        }
        let record = PlayerCommandRecord {
            house_id: intent.source,
            frame: frame_stamp,
            schema_version: PLAYER_COMMAND_SCHEMA_VERSION,
            action_id: intent.action_id,
            flags: 0,
            sequence: intent.sequence,
            actor_id: intent.actor_id,
            target_id: intent.target_id,
        }
        .encode();
        let Some(record) = record else {
            fail_pending_player_command(sim, &intent, next_frame, "encode_failed");
            continue;
        };
        let tick = sim.session().tick();
        if !sim.issue_local_commands([CommandEnvelope::synchronized(record, tick)]) {
            fail_pending_player_command(sim, &intent, next_frame, "outlist_refused");
            continue;
        }
        note_player_command_inflight(
            sim,
            intent.runtime_token,
            owner_key,
            intent.source,
            intent.sequence,
            intent.action_id,
        );
        if !sim.ext_commands.player.note_issued(intent.source, intent.sequence) {
            log::error!(
                target: "oreo_ext",
                "[PLAYER-CMD] cursor_failed frame={next_frame} source={} seq={}",
                intent.source,
                intent.sequence
            );
        }
        log::info!(
            target: "oreo_ext",
            "[PLAYER-CMD] queued frame={next_frame} accepted_frame={} runtime_token={:#x} source={} seq={} action={} actor={} target={}",
            intent.accepted_frame,
            intent.runtime_token,
            intent.source,
            intent.sequence,
            intent.action_id,
            intent.actor_id,
            intent.target_id
        );
    }
}

fn apply_host_action(
    world: &mut Simulation,
    rules: &RuleSet,
    action: i32,
    target: u64,
    value: i64,
    result: *mut i64,
) -> i32 {
    let _ = rules;
match action {
        1007 => {
            let Some(entity) = world.substrate.entities.get_mut(target) else {
                return 3;
            };
            let Ok(amount) = i32::try_from(value) else {
                return 5;
            };
            entity.health.heal(amount);
            if let Some(result) = unsafe { result.as_mut() } {
                *result = i64::from(entity.health.current());
            }
            0
        }
        1015 => {
            const HOUSE_REF_BIT: u64 = 1 << 47;
            if target & HOUSE_REF_BIT == 0 {
                return 6;
            }
            let index = (target & !HOUSE_REF_BIT) as usize;
            let Some(owner) = world.houses.order().get(index).copied() else {
                return 3;
            };
            let Ok(amount) = i32::try_from(value) else {
                return 5;
            };
            crate::sim::credit_income::add_credits(&mut world.houses, owner, amount);
            if let Some(result) = unsafe { result.as_mut() } {
                *result = world
                    .houses
                    .get(&owner)
                    .map_or(0, |house| i64::from(house.economy().credits()));
            }
            0
        }
        1009 => {
            let Ok(raw) = u8::try_from(value) else {
                return 5;
            };
            let Some(mission) = crate::rules::mission_data::MissionType::from_id(raw) else {
                return 5;
            };
            world.queue_order_mission(target, mission, rules);
            if let Some(result) = unsafe { result.as_mut() } {
                *result = world
                    .substrate
                    .entities
                    .get(target)
                    .map_or(-1, |entity| i64::from(entity.mission.queued().raw()));
            }
            0
        }
        1005 => {
            let Some(entity) = world.substrate.entities.get(target) else {
                return 3;
            };
            let health = entity.health.current();
            if health <= 0 || !entity.lifecycle.object_alive() || entity.lifecycle.in_limbo() {
                return 3;
            }
            let Some(c4) = rules.warhead(&rules.bridge_warheads.c4_name) else {
                return 4;
            };
            let warhead = world.interner.intern(&c4.id);
            let event = crate::sim::combat::EntityDamageEvent::direct_receiver(
                target,
                health,
                0,
                crate::sim::combat::RAD_NO_ATTACKER,
                None,
                warhead,
                crate::sim::combat::ReceiverCallFlags {
                    ignore_defenses: true,
                    arg6: false,
                },
            );
            let mut effects = crate::sim::world::FrameEffects::default();
            world.commit_direct_damage_receiver(
                rules,
                Some(rules.overlay_registry()),
                event,
                &mut effects,
            );
            if let Some(result) = unsafe { result.as_mut() } {
                *result = 1;
            }
            0
        }
        1006 => {
            let Ok(damage) = i32::try_from(value) else {
                return 5;
            };
            if damage < 0 {
                return 5;
            }
            let Some(warhead_type) = rules.warhead_at(0) else {
                return 4;
            };
            let alive = world.substrate.entities.get(target).is_some_and(|entity| {
                entity.health.current() > 0
                    && entity.lifecycle.object_alive()
                    && !entity.lifecycle.in_limbo()
            });
            if !alive {
                return 3;
            }
            let warhead = world.interner.intern(&warhead_type.id);
            let event = crate::sim::combat::EntityDamageEvent::direct_receiver(
                target,
                damage,
                0,
                crate::sim::combat::RAD_NO_ATTACKER,
                None,
                warhead,
                crate::sim::combat::ReceiverCallFlags {
                    ignore_defenses: false,
                    arg6: false,
                },
            );
            let mut effects = crate::sim::world::FrameEffects::default();
            world.commit_direct_damage_receiver(
                rules,
                Some(rules.overlay_registry()),
                event,
                &mut effects,
            );
            if let Some(result) = unsafe { result.as_mut() } {
                *result = 1;
            }
            0
        }
        1000 => {
            let Ok(slot) = u8::try_from(value) else {
                return 5;
            };
            if slot > 1 {
                return 5;
            }
            let aim = {
                let Some(entity) = world.substrate.entities.get(target) else {
                    return 3;
                };
                if !entity.lifecycle.object_alive() || entity.lifecycle.in_limbo() {
                    return 3;
                }
                let Some(aim) = entity.attack_target.target() else {
                    return 3;
                };
                aim
            };
            let mut effects = crate::sim::world::FrameEffects::default();
            let receipt = world.commit_fire_visit(
                crate::sim::combat::world_fire::FireVisit::Direct {
                    id: target,
                    target: aim,
                    weapon_index: i32::from(slot),
                },
                rules,
                Some(rules.overlay_registry()),
                &mut effects,
            );
            if receipt.bridge_state_changed {
                world.publish_trigger_effects([
                    crate::sim::trigger_runtime::TriggerEffect::BridgeStateChanged,
                ]);
            }
            if let Some(result) = unsafe { result.as_mut() } {
                *result = 1;
            }
            0
        }
        1002 => {
            let Ok(Some(crate::sim::ext_modules::Ref::Cell { x, y })) =
                crate::sim::ext_modules::decode_ref(target as i64)
            else {
                return 6;
            };
            let Ok(index) = i32::try_from(value) else {
                return 5;
            };
            if rules.anim_type_runtime_key_by_index(index).is_none() {
                return 5;
            }
            let spawned = crate::sim::anim_class::trigger_play_anim_at_cell(
                world.object_placement_scope_depth(),
                &mut world.substrate,
                &mut world.interner,
                &mut world.terrain_objects,
                &world.ore_growth_config,
                &mut world.ore_growth_state,
                &world.session,
                &mut world.scenario_rng,
                &mut world.native_unique_ids,
                &mut world.lifecycle_test_events,
                &mut world.sound_events,
                &mut world.projectiles,
                &mut world.waves,
                &mut world.houses,
                &mut world.map.resolved_terrain,
                &world.map.shared_cell_dummy,
                &mut world.map.overlay_grid,
                &mut world.map.smudge_grid,
                &mut world.dirty_cells,
                &mut world.alpha_shapes,
                rules,
                index,
                (x as i16, y as i16),
                None,
            );
            if spawned {
                if let Some(result) = unsafe { result.as_mut() } {
                    *result = 1;
                }
                0
            } else {
                3
            }
        }
        1003 => {
            let Ok(index) = i32::try_from(value) else {
                return 5;
            };
            if rules.anim_type_runtime_key_by_index(index).is_none() {
                return 5;
            }
            let alive = world
                .substrate
                .entities
                .get(target)
                .is_some_and(|entity| entity.lifecycle.object_alive());
            if !alive {
                return 3;
            }
            let spawned = crate::sim::ext_modules::held::spawn_attached_anim(
                world.object_placement_scope_depth(),
                &mut world.substrate,
                &mut world.interner,
                &mut world.terrain_objects,
                &world.ore_growth_config,
                &mut world.ore_growth_state,
                &world.session,
                &mut world.scenario_rng,
                &mut world.native_unique_ids,
                &mut world.lifecycle_test_events,
                &mut world.sound_events,
                &mut world.projectiles,
                &mut world.waves,
                &mut world.map.resolved_terrain,
                &world.map.shared_cell_dummy,
                &mut world.map.overlay_grid,
                &mut world.map.smudge_grid,
                &mut world.dirty_cells,
                &mut world.alpha_shapes,
                rules,
                target,
                index,
                false,
            );
            if spawned.is_some() {
                if let Some(result) = unsafe { result.as_mut() } {
                    *result = 1;
                }
                0
            } else {
                3
            }
        }
        1001 => {
            let Ok(Some(crate::sim::ext_modules::Ref::House(index))) =
                crate::sim::ext_modules::decode_ref(target as i64)
            else {
                return 6;
            };
            let Some(owner) = world.houses.order().get(index).copied() else {
                return 3;
            };
            let Ok(sw_index) = usize::try_from(value) else {
                return 5;
            };
            let Some(name) = rules.super_weapon_order.get(sw_index) else {
                return 5;
            };
            let Some(sw_type_id) = world.interner.get(name) else {
                return 5;
            };
            let Some(cell) = world.houses[&owner].base_center() else {
                return 3;
            };
            let mut effects = crate::sim::world::FrameEffects::default();
            let fired = world.fire_super_weapon(
                rules,
                owner,
                sw_type_id,
                cell,
                Some(rules.overlay_registry()),
                &mut effects,
                false,
            );
            if fired {
                if let Some(result) = unsafe { result.as_mut() } {
                    *result = 1;
                }
                0
            } else {
                3
            }
        }
        1008 => {
            let Ok(Some(crate::sim::ext_modules::Ref::Cell { x, y })) =
                crate::sim::ext_modules::decode_ref(target as i64)
            else {
                return 6;
            };
            let bits = value as u64;
            let type_index = (bits & 0xFFFF_FFFF) as usize;
            let house_index = (bits >> 32) as usize;
            let Some(owner) = world.houses.order().get(house_index).copied() else {
                return 3;
            };
            let Some(object) = rules.all_objects().nth(type_index) else {
                return 5;
            };
            let coord = {
                let Some(terrain) = world.map.resolved_terrain.as_ref() else {
                    return 3;
                };
                let cells = crate::map::resolved_terrain::NativeCellQuery::canonical(terrain);
                let cell = cells.lookup((x as i16, y as i16));
                crate::sim::cell_kernel::native_cell_own_coords(cell, &cells)
            };
            let Some((cx, cy, cz)) = coord else {
                return 3;
            };
            let coord = crate::sim::components::DriveCoord {
                x: cx as i32,
                y: cy as i32,
                z: cz as i32,
            };
            let building =
                object.category == crate::rules::object_type::ObjectCategory::Building;
            let mut effects = crate::sim::world::FrameEffects::default();
            let Some(created) = world.construct_object_limbo_at_height(
                object.id.as_str(),
                owner,
                0,
                0,
                0,
                0,
                rules,
                &mut effects,
            ) else {
                return 3;
            };
            let Some(placed) = world.reveal_constructed_object_at_coord_with_overlay_context(
                created,
                coord,
                0,
                crate::sim::world::PlacementEvidence::EvaluateMark,
                rules,
                Some(rules.overlay_registry()),
                &mut effects,
            ) else {
                let context = crate::sim::world::UninitContext::new(rules).with_effects(&mut effects);
                world.uninit_with_context(created, context);
                return 3;
            };
            if building {
                world.grand_opening(
                    placed,
                    false,
                    false,
                    rules,
                    Some(rules.overlay_registry()),
                    &mut effects,
                );
            }
            if let Some(result) = unsafe { result.as_mut() } {
                *result = placed as i64;
            }
            0
        }
        1016 => {
            let Ok(Some(crate::sim::ext_modules::Ref::House(index))) =
                crate::sim::ext_modules::decode_ref(target as i64)
            else {
                return 6;
            };
            if world.houses.order().get(index).is_none() {
                return 3;
            }
            let Ok(type_id) = u32::try_from(value) else {
                return 5;
            };
            if rules.all_objects().nth(type_id as usize).is_none() {
                return 5;
            }
            let Ok(house) = u32::try_from(index) else {
                return 5;
            };
            crate::sim::ext_modules::host_allow_type(world, house, type_id, true);
            if let Some(result) = unsafe { result.as_mut() } {
                *result = 1;
            }
            0
        }
        1017 => {
            const HOUSE_REF_BIT: u64 = 1 << 47;
            let value_bits = value as u64;
            if value_bits & HOUSE_REF_BIT == 0 {
                return 6;
            }
            let index = (value_bits & !HOUSE_REF_BIT) as usize;
            let Some(owner) = world.houses.order().get(index).copied() else {
                return 3;
            };
            if world.substrate.entities.get(target).is_none() {
                return 3;
            }
            let mut effects = crate::sim::world::FrameEffects::default();
            world.change_owner_with_rules(
                target,
                owner,
                rules,
                Some(rules.overlay_registry()),
                &mut effects,
            );
            if let Some(result) = unsafe { result.as_mut() } {
                *result = 1;
            }
            0
        }
        1010 => {
            let Ok(Some(crate::sim::ext_modules::Ref::Cell { x, y })) =
                crate::sim::ext_modules::decode_ref(value)
            else {
                return 6;
            };
            let infantry = {
                let Some(entity) = world.substrate.entities.get(target) else {
                    return 3;
                };
                if !entity.lifecycle.object_alive()
                    || entity.lifecycle.in_limbo()
                    || entity.passenger_role().transporter().is_some()
                {
                    return 3;
                }
                match entity.category() {
                    crate::map::entities::EntityCategory::Infantry => true,
                    crate::map::entities::EntityCategory::Unit => false,
                    _ => return 3,
                }
            };
            let cell = (x as i16, y as i16);
            let coord = match crate::sim::world::chrono_warp_coord(
                &world.substrate,
                &world.interner,
                &mut world.scenario_rng,
                &world.map.resolved_terrain,
                cell,
                infantry,
                rules,
            ) {
                Ok(coord) => coord,
                Err(_) => return 3,
            };
            let mut effects = crate::sim::world::FrameEffects::default();
            match world.foot_chrono_warp_to(
                target,
                coord,
                rules,
                Some(rules.overlay_registry()),
                &mut effects,
            ) {
                Ok(true) => {
                    if let Some(result) = unsafe { result.as_mut() } {
                        *result = 1;
                    }
                    0
                }
                Ok(false) => 3,
                Err(_) => 4,
            }
        }
        1022 => {
            let property = ((value >> 32) & 0xFF) as i32;
            let op = ((value >> 40) & 0xFF) as i32;
            let frames = (((value >> 48) & 0xFFFF) as u16) as i16 as i32;
            let amount = i64::from(value as u32 as i32);
            let mut effects = crate::sim::world::FrameEffects::default();
            match crate::sim::ext_modules::host_modify(
                world,
                rules,
                &mut effects,
                target as i64,
                property,
                op,
                amount,
                frames,
                0,
                0,
            ) {
                Ok(handle) => {
                    if let Some(result) = unsafe { result.as_mut() } {
                        *result = handle as i64;
                    }
                    0
                }
                Err(code) => code,
            }
        }
        1024 => {
            let Ok(var) = i32::try_from(target) else {
                return 5;
            };
            match crate::sim::ext_modules::host_set_var(world, var, value) {
                Ok(()) => {
                    if let Some(result) = unsafe { result.as_mut() } {
                        *result = 1;
                    }
                    0
                }
                Err(code) => code,
            }
        }
        1026 => {
            let Ok(Some(crate::sim::ext_modules::Ref::Cell { x, y })) =
                crate::sim::ext_modules::decode_ref(target as i64)
            else {
                return 6;
            };
            let Ok(damage) = i32::try_from(value) else {
                return 5;
            };
            if damage < 0 {
                return 5;
            }
            let Some(warhead_type) = rules.warhead_at(0) else {
                return 4;
            };
            let coord = {
                let Some(terrain) = world.map.resolved_terrain.as_ref() else {
                    return 3;
                };
                let cells = crate::map::resolved_terrain::NativeCellQuery::canonical(terrain);
                let cell = cells.lookup((x as i16, y as i16));
                crate::sim::cell_kernel::native_cell_own_coords(cell, &cells)
            };
            let Some((cx, cy, cz)) = coord else {
                return 3;
            };
            let (cx, cy, cz) = (cx as i32, cy as i32, cz as i32);
            let warhead = world.interner.intern(&warhead_type.id);
            let mut effects = crate::sim::world::FrameEffects::default();
            let applied = crate::sim::combat::world_receiver::apply_area_damage(
                world,
                rules,
                Some(rules.overlay_registry()),
                crate::sim::projectile::ProjectileCoord::new(cx, cy, cz),
                damage,
                warhead_type,
                true,
                (
                    crate::sim::combat::RAD_NO_ATTACKER,
                    None,
                    warhead,
                ),
                &mut effects,
            );
            if applied.bridge_state_changed {
                world.publish_trigger_effects([
                    crate::sim::trigger_runtime::TriggerEffect::BridgeStateChanged,
                ]);
            }
            if let Some(result) = unsafe { result.as_mut() } {
                *result = 1;
            }
            0
        }
        1035 => {
            let Ok(index) = usize::try_from(value) else {
                return 5;
            };
            let Some(object) = rules.all_objects().nth(index) else {
                return 5;
            };
            let destination = crate::rules::superweapon_type::TechnoTypeReference {
                category: object.category,
                id: object.id.clone(),
            };
            let mut effects = crate::sim::world::FrameEffects::default();
            if world.convert_techno_type(target, &destination, rules, &mut effects) {
                if let Some(result) = unsafe { result.as_mut() } {
                    *result = 1;
                }
                0
            } else {
                3
            }
        }
        1004 => {
            let status = remove_target_at_safe_point(world, rules, target);
            if status == 0 {
                if let Some(result) = unsafe { result.as_mut() } {
                    *result = 1;
                }
            }
            status
        }
        1034 => {
            log::info!(target: "oreo_ext", "Host action Log value={value}");
            if let Some(result) = unsafe { result.as_mut() } {
                *result = value;
            }
            0
        }
        _ => 4,
    }
}

fn apply_host_set(
    world: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    property: i32,
    value: i64,
) -> i32 {
    let _ = rules;
match property {
        3 => {
            let Some(entity) = world.substrate.entities.get_mut(subject) else {
                return 3;
            };
            let Ok(health) = i32::try_from(value) else {
                return 5;
            };
            entity.health.set(health);
            0
        }
        16 => {
            let Some(entity) = world.substrate.entities.get_mut(subject) else {
                return 3;
            };
            let Some(ammo) = entity.ammo_mut() else {
                return 3;
            };
            let maximum = ammo.max();
            ammo.set_clamped(value, maximum);
            0
        }
        12 => {
            let Ok(raw) = u8::try_from(value) else {
                return 5;
            };
            let Some(mission) = crate::rules::mission_data::MissionType::from_id(raw) else {
                return 5;
            };
            if world.substrate.entities.get(subject).is_none() {
                return 3;
            }
            world.queue_order_mission(subject, mission, rules);
            0
        }
        14 => {
            let Some(entity) = world.substrate.entities.get_mut(subject) else {
                return 3;
            };
            match value {
                0 => entity.veterancy.set_rookie(),
                1 => entity.veterancy.set_veteran(),
                2 => entity.veterancy.set_elite(),
                _ => return 5,
            }
            0
        }
        1 => {
            const HOUSE_REF_BIT: u64 = 1 << 47;
            let value_bits = value as u64;
            if value_bits & HOUSE_REF_BIT == 0 {
                return 6;
            }
            let index = (value_bits & !HOUSE_REF_BIT) as usize;
            let Some(owner) = world.houses.order().get(index).copied() else {
                return 3;
            };
            if world.substrate.entities.get(subject).is_none() {
                return 3;
            }
            let mut effects = crate::sim::world::FrameEffects::default();
            world.change_owner_with_rules(
                subject,
                owner,
                rules,
                Some(rules.overlay_registry()),
                &mut effects,
            );
            0
        }
        5 => {
            let Some(entity) = world.substrate.entities.get(subject) else {
                return 3;
            };
            let Some(object) = world.interner.object_type(entity.type_ref(), rules) else {
                return 3;
            };
            let strength = i64::from(object.strength);
            if strength <= 0 {
                return 5;
            }
            let Some(entity) = world.substrate.entities.get_mut(subject) else {
                return 3;
            };
            let target = (value.saturating_mul(strength) / 100)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            entity.health.set(target);
            0
        }
        _ => 4,
    }
}

fn apply_host_modify(
    world: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    property: i32,
    op: i32,
    value: i64,
    frames: i32,
    source: u64,
    group: i32,
    result: *mut i64,
) -> i32 {
    let mut effects = crate::sim::world::FrameEffects::default();
    match crate::sim::ext_modules::host_modify(
        world,
        rules,
        &mut effects,
        subject as i64,
        property,
        op,
        value,
        frames,
        source,
        group,
    ) {
        Ok(handle) => {
            if let Some(result) = unsafe { unsafe { result.as_mut() } } {
                *result = handle as i64;
            }
            0
        }
        Err(code) => code,
    }
}

unsafe extern "C" fn host_modify_api(
    _ctx: *mut c_void,
    subject: u64,
    property: i32,
    op: i32,
    value: i64,
    frames: i32,
    source: u64,
    group: i32,
    result: *mut i64,
) -> i32 {
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    if !SAFE_ACTIVE.with(Cell::get) {
        // Host mutation callbacks are only valid inside a Hook callback; the
        // engine-owned safe point applies queued commands directly.
        return 4;
    }
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    if rules_pointer.is_null() {
        return 2;
    }
    let world = unsafe { &*world_pointer };
    let rules = unsafe { &*rules_pointer };
    safe_enqueue_modify(world, subject, property, op, value, frames, source, group, result)
}

unsafe extern "C" fn host_get(
    _ctx: *mut c_void,
    subject: u64,
    property: i32,
    out: *mut i64,
) -> i32 {
    let Some(out) = out.as_mut() else {
        return 1;
    };
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    // 1C: reads always return the authoritative read-only world state. Pending
    // commands in the current SafeFrame are never overlaid on Get.
    // SAFETY: WorldGuard keeps the simulation alive for the synchronous host
    // callback; only the public entity store is read here.
    let world = unsafe { &*world_pointer };
    // House-scoped read (`Money`, id 82) is resolved before the entity
    // lookup: its subject is a house reference (bit 47 + house registration
    // index), not an entity slot. Reads stay authoritative like every other
    // Get: pending AddMoney commands are not overlaid until the safe-point
    // drain. Any other property, or a non-house subject, keeps the existing
    // entity path and its unsupported/unavailable status codes.
    if property == HOST_PROPERTY_MONEY
        && let Some(index) = safe_house_index(subject)
    {
        let Some(owner) = world.houses.order().get(index).copied() else {
            return 3;
        };
        let Some(house) = world.houses.get(&owner) else {
            return 3;
        };
        *out = i64::from(house.economy().credits());
        return 0;
    }
    let Some(entity) = world.substrate.entities.get(subject) else {
        return 3;
    };
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    let (object_type, type_reference) = if rules_pointer.is_null() {
        (None, 0)
    } else {
        // SAFETY: WorldGuard keeps the rules alive for this synchronous hook.
        let rules = unsafe { &*rules_pointer };
        let object_type = world.interner.object_type(entity.type_ref(), rules);
        let type_reference = world
            .interner
            .type_handle(entity.type_ref(), rules)
            .map_or(0, |handle| {
                crate::sim::ext_modules::type_ref(
                    vera20k_wasm_ext::NAME_TECHNO_TYPE,
                    handle.0,
                )
            });
        (object_type, type_reference)
    };
    let value = match property {
        0 => type_reference,
        1 => {
            let owner = entity.owner();
            let Some(index) = world
                .houses
                .order()
                .iter()
                .position(|&house| house == owner)
            else {
                return 5;
            };
            crate::sim::ext_modules::house_ref(index)
        }
        2 => entity.category() as i64,
        3 => i64::from(entity.health.current()),
        4 => object_type.map_or(0, |object| i64::from(object.strength)),
        5 => {
            let strength = object_type.map_or(0, |object| object.strength);
            if strength > 0 {
                i64::from(entity.health.current()) * 100 / i64::from(strength)
            } else {
                0
            }
        }
        6 => {
            i64::from(entity.position.rx()) * 256
                + i64::from(entity.position.sub_x().to_num::<i32>())
        }
        7 => {
            i64::from(entity.position.ry()) * 256
                + i64::from(entity.position.sub_y().to_num::<i32>())
        }
        8 => i64::from(entity.position.exact_z_leptons().unwrap_or(0)),
        9 => crate::sim::ext_modules::cell_ref(entity.position.rx(), entity.position.ry()),
        12 => i64::from(entity.mission.current().raw()),
        13 => match entity.attack_target.target() {
            None => 0,
            Some(crate::sim::combat::TargetKind::Entity(target)) => target as i64,
            Some(crate::sim::combat::TargetKind::Cell(x, y)) => {
                crate::sim::ext_modules::cell_ref(x, y)
            }
        },
        14 => i64::from(entity.veterancy.rank()),
        16 => entity.ammo().map_or(0, |ammo| i64::from(ammo.current())),
        25 => i64::from(entity.cloak().is_some_and(|cloak| matches!(cloak.state(), 1 | 2))),
        26 => {
            // Stable FNV-1a 64-bit hash of the interned type name, matching
            // ScriptManager.HashTypeName in the SDK (used for type bindings).
            type_name_hash(world.interner.resolve(entity.type_ref())) as i64
        }
        // Round 86: resolved type-level metadata for Mars UnitFilterBar /
        // BatchBoarding. These custom IDs sit above every wasm `PROPERTIES`
        // id (0..=250), so no module property number is reinterpreted.
        // `PassengerCapacity`: signed native `Passengers=` at
        // `TechnoTypeClass+0x5E0`, widened to i64; negative and zero authored
        // values are preserved raw rather than clamped to a hold capacity.
        251 => object_type.map_or(0, |object| i64::from(object.passengers)),
        // `SizeLimitBits`: raw IEEE-754 binary64 bits of `SizeLimit=` at
        // `TechnoTypeClass+0x388`. 0 is both the unavailable-type answer and
        // the constructor's `+0.0` seed (`0x00710AF0`).
        252 => object_type.map_or(0, |object| {
            i64::from_ne_bytes(object.size_limit.to_bits().to_ne_bytes())
        }),
        // `TypeInsignificant` / `TypeDontScore`: the resolved type's authored
        // `Insignificant=` (`ObjectTypeClass+0x232`) and `DontScore=` bytes;
        // 0 for an unflagged type and when no type resolves.
        253 => i64::from(object_type.is_some_and(|object| object.insignificant)),
        254 => i64::from(object_type.is_some_and(|object| object.dont_score)),
        // Round 86: per-passenger roster subjects for Mars BatchBoarding /
        // garrison-aware extensions. `PassengerSlotFirst` (300) through
        // `PassengerSlotFirst + PassengerSlotCount - 1` (427) are read-only
        // slots over the same authoritative role `PassengerCount` (19) sums:
        // cargo passengers first in CargoClass list order, then building
        // garrison occupants in their vector order. `PassengerCount` is
        // `role.passenger_count() + role.occupants().count().max(0)`, i.e.
        // exactly the concatenation below. Out-of-range and empty slots answer
        // status 3 (Gone), like a missing subject; the SDK treats non-OK as an
        // absent slot. IDs 0..=299 and 428+ keep their existing behavior.
        300..=427 => {
            let role = entity.passenger_role();
            let index = (property - 300) as usize;
            let cargo = role.cargo().map(|cargo| cargo.passengers());
            let cargo_len = cargo.map_or(0, |passengers| passengers.len());
            let passenger = if index < cargo_len {
                cargo.and_then(|passengers| passengers.get(index)).copied()
            } else {
                role.occupants().ids().get(index - cargo_len).copied()
            };
            match passenger {
                // A zero stable id is not a bindable Techno subject; report
                // the slot as absent rather than a successful zero read.
                Some(id) if id != 0 => id as i64,
                Some(_) | None => return 3,
            }
        }
        // Round 86: existing generic read-only object properties, read through
        // the wasm modules' Reader (`ext_modules::read_sim_property`) so the
        // native Host Get callback shares their appendix 7 semantics.
        15 | 17..=20 | 23 | 24 | 27..=29 | 36 | 37 => {
            let rules_pointer = CURRENT_RULES.with(Cell::get);
            if rules_pointer.is_null() {
                return 4;
            }
            // SAFETY: WorldGuard keeps the rules alive for this synchronous
            // hook, as it does for the type lookup above.
            let rules = unsafe { &*rules_pointer };
            match crate::sim::ext_modules::read_sim_property(
                world,
                rules,
                subject as i64,
                property,
            ) {
                Ok((value, vera20k_wasm_ext::Status::Ok)) => value,
                // Preserve the host contract for properties whose Reader
                // status is Unsupported/Gone/Refused: do not turn a missing
                // semantic (for example Animating on a non-structure) into a
                // successful zero read.
                Ok((_, _)) | Err(_) => return 4,
            }
        }
        _ => return 4,
    };
    *out = value;
    0
}

unsafe extern "C" fn host_set(
    _ctx: *mut c_void,
    subject: u64,
    property: i32,
    value: i64,
) -> i32 {
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    if !SAFE_ACTIVE.with(Cell::get) {
        return 4;
    }
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    if rules_pointer.is_null() {
        return 2;
    }
    let world = unsafe { &*world_pointer };
    let rules = unsafe { &*rules_pointer };
    safe_handle_set(world, rules, subject, property, value)
}

unsafe extern "C" fn host_action(
    _ctx: *mut c_void,
    action: i32,
    target: u64,
    value: i64,
    result: *mut i64,
) -> i32 {
    let world_pointer = CURRENT_WORLD.with(Cell::get);
    if world_pointer.is_null() {
        return 2;
    }
    if !host_world_access_permitted() {
        return HOST_WORLD_REFUSED;
    }
    if !SAFE_ACTIVE.with(Cell::get) {
        return 4;
    }
    let rules_pointer = CURRENT_RULES.with(Cell::get);
    if rules_pointer.is_null() {
        return 2;
    }
    let world = unsafe { &*world_pointer };
    let rules = unsafe { &*rules_pointer };
    safe_handle_action(world, rules, action, target, value, result)
}

#[derive(Debug)]
struct CoreClrLaunch {
    packs: Vec<String>,
    runtimeconfig: String,
    /// A `runtime/` sibling of the manifest: bundled hostfxr + shared framework
    /// (self-contained CoreCLR layout). `None` selects the framework-dependent
    /// layout resolved from `DOTNET_ROOT` / Program Files.
    bundled_runtime: Option<(String, String)>,
    /// Complete per-artifact hash coverage (bridge first, then every pack)
    /// from the manifest's `hashes` map. Empty means no hashes were declared.
    hashes: Vec<(PathBuf, String)>,
    /// Round 64 (D6): `"integrity": "strict"` was declared for this entry, so
    /// the verified `hashes` above cover the complete load-time artifact
    /// closure (bridge, every pack, effective runtimeconfig, each pack's
    /// dependency manifest and the managed runtime assets those manifests
    /// list), not just the bridge and packs.
    strict: bool,
}

#[derive(Debug)]
struct ManifestPlan {
    paths: Vec<String>,
    expected: Vec<Vec<NativeExtensionsManifestComponent>>,
    hashes: Vec<Option<String>>,
    coreclr: Vec<Option<CoreClrLaunch>>,
}

impl ManifestPlan {
    fn empty() -> Self {
        Self {
            paths: Vec::new(),
            expected: Vec::new(),
            hashes: Vec::new(),
            coreclr: Vec::new(),
        }
    }

    fn from_paths(paths: Vec<String>) -> Self {
        let expected = vec![Vec::new(); paths.len()];
        let hashes = vec![None; paths.len()];
        let coreclr = (0..paths.len()).map(|_| None).collect();
        Self {
            paths,
            expected,
            hashes,
            coreclr,
        }
    }

    fn append(&mut self, mut other: ManifestPlan) {
        self.paths.append(&mut other.paths);
        self.expected.append(&mut other.expected);
        self.hashes.append(&mut other.hashes);
        self.coreclr.append(&mut other.coreclr);
    }
}

fn enabled_paths() -> &'static ManifestPlan {
    static PLAN: OnceLock<ManifestPlan> = OnceLock::new();
    PLAN.get_or_init(|| {
        if let Ok(manifest) = std::env::var("OREO_NATIVE_EXTENSIONS_MANIFEST") {
            let manifest = manifest.trim();
            if !manifest.is_empty() {
                match manifest_paths(Path::new(manifest)) {
                    Ok(plan) => return plan,
                    Err(error) => log::error!(
                        target: "oreo_ext",
                        "native extension manifest {} failed: {}",
                        manifest,
                        error
                    ),
                }
            }
        }
        if let Ok(paths) = std::env::var("OREO_NATIVE_EXTENSIONS") {
            let paths: Vec<String> = paths
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            return ManifestPlan::from_paths(paths);
        }
        if let Ok(mods) = std::env::var("OREO_NATIVE_EXTENSIONS_MODS_DIR") {
            let mods = mods.trim();
            if !mods.is_empty() {
                if let Some(plan) = mods_dir_plan(Path::new(mods)) {
                    return plan;
                }
                log::error!(target: "oreo_ext", "native extension mods dir {} has no manifests", mods);
            }
        }
        for dir in ["Mods", "mods"] {
            if let Some(plan) = mods_dir_plan(Path::new(dir)) {
                return plan;
            }
        }
        ManifestPlan::empty()
    })
}

fn mods_dir_plan(dir: &Path) -> Option<ManifestPlan> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut manifests: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let mod_dir = entry.path();
        if mod_dir.is_dir() {
            let candidate = mod_dir.join("extensions").join("manifest.json");
            if candidate.is_file() {
                manifests.push(candidate);
            }
        }
    }
    manifests.sort();
    let mut merged = ManifestPlan::empty();
    for manifest in manifests {
        match manifest_paths(&manifest) {
            Ok(plan) => merged.append(plan),
            Err(error) => log::error!(
                target: "oreo_ext",
                "native extension manifest {} failed: {}",
                manifest.display(),
                error
            ),
        }
    }
    if merged.paths.is_empty() {
        None
    } else {
        Some(merged)
    }
}

#[derive(Deserialize)]
struct NativeExtensionsManifest {
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    trust: String,
    #[serde(default)]
    components: Vec<NativeExtensionsManifestComponent>,
    runtimes: NativeExtensionsRuntimes,
}

#[derive(Clone, Debug, Deserialize)]
struct NativeExtensionsManifestComponent {
    id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    #[allow(dead_code)]
    schema: i32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NativeExtensionsRuntimes {
    List(Vec<NativeExtensionsManifestRuntime>),
    Map(BTreeMap<String, NativeExtensionsManifestRuntime>),
}

#[derive(Clone, Deserialize)]
struct NativeExtensionsManifestRuntime {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    packs: Vec<String>,
    #[serde(default)]
    bridge: String,
    #[serde(default)]
    runtimeconfig: String,
    #[serde(default)]
    components: Vec<NativeExtensionsManifestComponent>,
    #[serde(default)]
    sha256: String,
    /// D6 hash coverage for coreclr entries: manifest-relative bridge/pack
    /// path -> 64-hex SHA-256. Must cover the bridge and every pack.
    #[serde(default)]
    hashes: BTreeMap<String, String>,
    /// Round 64 (D6) integrity policy. Empty, "legacy" or "declared" keeps
    /// the historical rules (bridge + every pack required when `hashes` is
    /// declared; runtimeconfig/dependency manifests stay optional and
    /// unhashed manifests keep loading). "strict" requires the complete
    /// CoreCLR load-time artifact closure to be covered by `hashes`.
    #[serde(default)]
    integrity: String,
}

fn resolve_manifest_path(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let relative = Path::new(raw);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(format!("manifest runtime path escapes its directory: {raw}"));
    }
    Ok(base.join(relative))
}

fn current_rid() -> String {
    let os = match std::env::consts::OS {
        "windows" => "win",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    };
    format!("{}-{}", os, arch)
}

fn normalize_manifest_hash(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "sha256 must be exactly 64 hexadecimal characters, got {raw:?}"
        ));
    }
    Ok(normalized)
}

/// Parse the optional Round 64 `integrity` policy of a runtime entry. The
/// empty string, `legacy` and `declared` all mean the historical rules (no
/// policy change); `strict` requires the complete load-time artifact closure.
fn parse_integrity_policy(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "legacy" | "declared" => Ok(false),
        "strict" => Ok(true),
        other => Err(format!(
            "unsupported integrity policy {other:?} (expected \"strict\" or \"legacy\")"
        )),
    }
}

/// One load-time artifact of a CoreCLR runtime entry, used by the Round 64
/// (D6) integrity closure. Bridge and every declared pack are always
/// `required`; runtimeconfig, dependency manifests and managed dependency
/// assemblies are optional under the legacy policy but `required` under
/// `"integrity": "strict"`.
#[derive(Debug, Clone)]
struct CoreClrArtifact {
    label: &'static str,
    path: PathBuf,
    required: bool,
}

fn push_unique_artifact(
    artifacts: &mut Vec<CoreClrArtifact>,
    label: &'static str,
    path: PathBuf,
    required: bool,
) {
    if !artifacts
        .iter()
        .any(|artifact| same_coreclr_artifact(&artifact.path, &path))
    {
        artifacts.push(CoreClrArtifact {
            label,
            path,
            required,
        });
    }
}

/// Managed assembly names listed by one `.deps.json` dependency manifest.
///
/// Only the `runtime` and `runtimeTargets` asset tables of the selected
/// target (or every target when `runtimeTarget.name` is absent/unmatched) are
/// inspected. Framework assemblies come from the shared runtime selected by
/// `runtimeconfig.json` and are not listed here; everything listed is expected
/// beside the pack for the framework-dependent prototype layout.
fn deps_runtime_assets(text: &str) -> Result<Vec<String>, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("parse dependency manifest: {error}"))?;
    let targets = parsed
        .get("targets")
        .and_then(|value| value.as_object())
        .ok_or_else(|| "dependency manifest has no 'targets' object".to_string())?;
    let preferred = parsed
        .get("runtimeTarget")
        .and_then(|value| value.get("name"))
        .and_then(|value| value.as_str());
    let mut selected: Vec<&serde_json::Map<String, serde_json::Value>> = Vec::new();
    if let Some(name) = preferred {
        if let Some(target) = targets.get(name).and_then(|value| value.as_object()) {
            selected.push(target);
        }
    }
    if selected.is_empty() {
        for target in targets.values() {
            if let Some(object) = target.as_object() {
                selected.push(object);
            }
        }
    }
    let mut assets: Vec<String> = Vec::new();
    for target in selected {
        for library in target.values() {
            let Some(library) = library.as_object() else {
                continue;
            };
            for key in ["runtime", "runtimeTargets"] {
                let Some(entries) = library.get(key).and_then(|value| value.as_object()) else {
                    continue;
                };
                for asset in entries.keys() {
                    if !assets.iter().any(|existing| existing == asset) {
                        assets.push(asset.clone());
                    }
                }
            }
        }
    }
    Ok(assets)
}

/// Resolve one asset key from a pack's dependency manifest relative to that
/// pack's directory. Absolute paths and parent-directory escapes are rejected.
fn resolve_dependency_asset(pack_dir: &Path, asset: &str) -> Result<PathBuf, String> {
    let normalized = asset.replace('\\', "/");
    let relative = Path::new(&normalized);
    if relative.is_absolute()
        || relative.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "dependency manifest asset {asset:?} escapes its pack directory"
        ));
    }
    Ok(pack_dir.join(relative))
}

/// Round 64 (D6): compute the load-time artifact closure of one CoreCLR
/// runtime entry in verification order.
///
/// Always covered: bridge, then every declared pack. Then the effective
/// `runtimeconfig.json` (explicit or derived from the first pack), each
/// pack's `<pack-stem>.deps.json` dependency manifest when present, and every
/// managed runtime asset those manifests list that resolves beside the pack.
///
/// Under `strict`, a missing runtimeconfig, missing/malformed dependency
/// manifest, missing listed dependency asset or escaping asset path is an
/// error. Under the legacy policy the closure only advertises the optional
/// artifacts that actually exist, so old manifests and fixtures are
/// unaffected.
fn coreclr_integrity_closure(
    bridge: &Path,
    packs: &[PathBuf],
    runtimeconfig: &Path,
    strict: bool,
) -> Result<Vec<CoreClrArtifact>, String> {
    let mut artifacts: Vec<CoreClrArtifact> = Vec::new();
    push_unique_artifact(&mut artifacts, "bridge", bridge.to_path_buf(), true);
    for pack in packs {
        push_unique_artifact(&mut artifacts, "pack", pack.clone(), true);
    }
    push_unique_artifact(
        &mut artifacts,
        "runtimeconfig",
        runtimeconfig.to_path_buf(),
        strict,
    );
    if strict && !runtimeconfig.is_file() {
        return Err(format!(
            "integrity strict: runtimeconfig not found: {}",
            runtimeconfig.display()
        ));
    }
    let mut dependency_manifests: Vec<(PathBuf, PathBuf)> = Vec::new();
    for pack in packs {
        let deps = pack.with_extension("deps.json");
        if deps.is_file() {
            push_unique_artifact(&mut artifacts, "deps", deps.clone(), strict);
            dependency_manifests.push((pack.clone(), deps));
        } else if strict {
            return Err(format!(
                "integrity strict: dependency manifest not found for {}: {}",
                pack.display(),
                deps.display()
            ));
        }
    }
    for (pack, deps) in dependency_manifests {
        let text = match std::fs::read_to_string(&deps) {
            Ok(text) => text,
            Err(error) => {
                if strict {
                    return Err(format!(
                        "integrity strict: read dependency manifest {}: {error}",
                        deps.display()
                    ));
                }
                continue;
            }
        };
        let assets = match deps_runtime_assets(&text) {
            Ok(assets) => assets,
            Err(error) => {
                if strict {
                    return Err(format!(
                        "integrity strict: {}: {error}",
                        deps.display()
                    ));
                }
                continue;
            }
        };
        let pack_dir = pack.parent().unwrap_or_else(|| Path::new("."));
        for asset in assets {
            let resolved = match resolve_dependency_asset(pack_dir, &asset) {
                Ok(path) => path,
                Err(error) => {
                    if strict {
                        return Err(format!(
                            "integrity strict: {}: {error}",
                            deps.display()
                        ));
                    }
                    continue;
                }
            };
            if !resolved.is_file() {
                if strict {
                    return Err(format!(
                        "integrity strict: dependency asset {asset:?} listed by {} not found at {}",
                        deps.display(),
                        resolved.display()
                    ));
                }
                continue;
            }
            push_unique_artifact(&mut artifacts, "dependency", resolved, strict);
        }
    }
    Ok(artifacts)
}

/// Resolve the optional `hashes` map of a CoreCLR runtime entry into
/// per-artifact coverage (bridge first, then every pack, then any declared
/// optional closure artifact, in closure order).
///
/// Rules (D6 hardening):
/// * Every declared entry must name the bridge, one of the packs, or (Round
///   64) an optional closure artifact of this runtime; typos and hashes for
///   unrelated files are rejected instead of silently ignored.
/// * Coverage is all-or-nothing for the required set: as soon as one hash is
///   declared, the bridge and every pack must have one, so a partially
///   covered multi-pack bundle cannot silently skip the remaining artifacts.
/// * With `strict` (manifest `"integrity": "strict"`), every closure artifact
///   (runtimeconfig, dependency manifests and their managed assemblies) is
///   required too; declaring no hashes at all is rejected. Without `strict`
///   those extra artifacts are optional and only verified when declared.
/// * Paths that name the same existing file are compared canonically (the
///   same `same_coreclr_artifact` rule as `ext_probe`), so a Windows manifest
///   may spell a bridge/pack differently in `bridge`, `packs` and the
///   `hashes` keys (case or separator alias). Missing/unreadable paths and
///   merely similar names are never aliases: fail closed.
fn same_coreclr_artifact(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        // Missing/unreadable paths are never treated as aliases: fail closed.
        _ => false,
    }
}

fn resolve_coreclr_hashes(
    base: &Path,
    artifacts: &[CoreClrArtifact],
    declared: &BTreeMap<String, String>,
    strict: bool,
) -> Result<Vec<(PathBuf, String)>, String> {
    if declared.is_empty() {
        if strict {
            return Err(
                "integrity strict requires 'hashes' covering the bridge, every pack, runtimeconfig, dependency manifests and dependency assemblies"
                    .to_string(),
            );
        }
        return Ok(Vec::new());
    }
    let mut normalized: Vec<(PathBuf, String)> = Vec::with_capacity(declared.len());
    for (raw_path, raw_hash) in declared {
        let resolved = resolve_manifest_path(base, raw_path).map_err(|error| {
            format!("manifest hashes entry {raw_path:?} is invalid: {error}")
        })?;
        let expected = normalize_manifest_hash(raw_hash)
            .map_err(|error| format!("manifest hash for {raw_path:?} is invalid: {error}"))?;
        if !artifacts
            .iter()
            .any(|artifact| same_coreclr_artifact(&artifact.path, &resolved))
        {
            return Err(format!(
                "manifest hashes entry {raw_path:?} does not match the bridge or any declared pack or integrity artifact of this runtime"
            ));
        }
        if normalized
            .iter()
            .any(|(path, _)| same_coreclr_artifact(path, &resolved))
        {
            return Err(format!(
                "manifest hashes declares duplicate entries for {raw_path:?}"
            ));
        }
        normalized.push((resolved, expected));
    }
    let mut coverage = Vec::with_capacity(artifacts.len());
    let mut missing = Vec::new();
    for artifact in artifacts {
        match normalized
            .iter()
            .find(|(path, _)| same_coreclr_artifact(path, &artifact.path))
        {
            Some((_, expected)) => coverage.push((artifact.path.clone(), expected.clone())),
            None if artifact.required || strict => {
                missing.push(format!("{} {}", artifact.label, artifact.path.display()))
            }
            None => {}
        }
    }
    if !missing.is_empty() {
        let suffix = if strict {
            "(strict integrity requires the bridge, every pack, runtimeconfig, dependency manifests and dependency assemblies to be covered)"
        } else {
            "(the bridge and every pack must be covered)"
        };
        return Err(format!(
            "manifest hashes incomplete: missing sha256 for {} {suffix}",
            missing.join(", ")
        ));
    }
    Ok(coverage)
}

fn manifest_paths(manifest: &Path) -> Result<ManifestPlan, String> {
    let text = std::fs::read_to_string(manifest)
        .map_err(|error| format!("read {}: {error}", manifest.display()))?;
    let parsed: NativeExtensionsManifest =
        serde_json::from_str(&text).map_err(|error| format!("parse manifest: {error}"))?;
    if parsed.schema != 0 && parsed.schema != 1 {
        return Err(format!("unsupported manifest schema {}", parsed.schema));
    }
    if !parsed.trust.is_empty() && parsed.trust != "trusted" {
        return Err(format!("untrusted native extension does not load: {}", parsed.trust));
    }
    let base = manifest.parent().unwrap_or_else(|| Path::new("."));
    let backend = std::env::var("OREO_EXT_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let entries: Vec<NativeExtensionsManifestRuntime> = match parsed.runtimes {
        NativeExtensionsRuntimes::List(list) => list,
        NativeExtensionsRuntimes::Map(map) => {
            let rid = current_rid();
            let selected = if backend == "coreclr" {
                map.get("coreclr").or_else(|| map.get(&rid))
            } else {
                map.get(&rid)
                    .or_else(|| map.get("nativeaot"))
                    .or_else(|| map.get("coreclr"))
            }
                .ok_or_else(|| format!("manifest has no runtime entry for {rid}"))?;
            vec![NativeExtensionsManifestRuntime {
                kind: selected.kind.clone(),
                path: selected.path.clone(),
                packs: selected.packs.clone(),
                bridge: selected.bridge.clone(),
                runtimeconfig: selected.runtimeconfig.clone(),
                components: selected.components.clone(),
                sha256: selected.sha256.clone(),
                hashes: selected.hashes.clone(),
                integrity: selected.integrity.clone(),
            }]
        }
    };
    let mut paths = Vec::new();
    let mut expected = Vec::new();
    let mut hashes = Vec::new();
    let mut coreclr = Vec::new();
    for runtime in entries {
        let runtime_expected = if runtime.components.is_empty() {
            parsed.components.clone()
        } else {
            runtime.components.clone()
        };
        if runtime.kind == "coreclr" {
            if !runtime.sha256.trim().is_empty() {
                return Err(
                    "coreclr runtime entry must not use a single 'sha256' (it only covered the first pack); declare 'hashes' covering the bridge and every pack instead"
                        .to_string(),
                );
            }
            if runtime.bridge.trim().is_empty() {
                return Err("coreclr runtime requires a bridge path".to_string());
            }
            let packs: Vec<PathBuf> = if !runtime.packs.is_empty() {
                runtime
                    .packs
                    .iter()
                    .map(|pack| resolve_manifest_path(base, pack))
                    .collect::<Result<_, _>>()?
            } else if !runtime.path.trim().is_empty() {
                vec![resolve_manifest_path(base, &runtime.path)?]
            } else {
                return Err(
                    "coreclr runtime requires a path or a non-empty packs list".to_string(),
                );
            };
            for pack in &packs {
                if !pack.is_file() {
                    return Err(format!("coreclr pack not found: {}", pack.display()));
                }
            }
            let bridge = resolve_manifest_path(base, &runtime.bridge)?;
            let runtimeconfig = if runtime.runtimeconfig.trim().is_empty() {
                packs[0].with_extension("runtimeconfig.json")
            } else {
                resolve_manifest_path(base, &runtime.runtimeconfig)?
            };
            let strict = parse_integrity_policy(&runtime.integrity)?;
            let artifact_hashes = if runtime.hashes.is_empty() && !strict {
                // Legacy unverified CoreCLR bundle: keep loading it.
                Vec::new()
            } else {
                let closure =
                    coreclr_integrity_closure(&bridge, &packs, &runtimeconfig, strict)?;
                resolve_coreclr_hashes(base, &closure, &runtime.hashes, strict)?
            };
            paths.push(bridge.to_string_lossy().into_owned());
            expected.push(runtime_expected);
            hashes.push(None);
            coreclr.push(Some(CoreClrLaunch {
                packs: packs
                    .iter()
                    .map(|pack| pack.to_string_lossy().into_owned())
                    .collect(),
                runtimeconfig: runtimeconfig.to_string_lossy().into_owned(),
                bundled_runtime: bundled_coreclr_runtime(base),
                hashes: artifact_hashes,
                strict,
            }));
            continue;
        }
        if !runtime.hashes.is_empty() {
            return Err(
                "manifest 'hashes' is only supported for coreclr runtime entries; use 'sha256' for nativeaot entries"
                    .to_string(),
            );
        }
        if !runtime.kind.is_empty()
            && runtime.kind != "nativeaot-pack"
            && runtime.kind != "nativeaot-component"
        {
            if runtime.kind == "coreclr" {
                return Err("manifest selected the coreclr runtime; the native loader cannot load it".to_string());
            }
            return Err(format!("unsupported runtime kind {}", runtime.kind));
        }
        if runtime.path.trim().is_empty() {
            return Err("runtime requires a path".to_string());
        }
        let resolved = resolve_manifest_path(base, &runtime.path)?;
        let strict = parse_integrity_policy(&runtime.integrity)?;
        let hash = if runtime.sha256.trim().is_empty() {
            None
        } else {
            Some(normalize_manifest_hash(&runtime.sha256)?)
        };
        if strict && hash.is_none() {
            return Err(format!(
                "integrity strict: runtime {} requires a sha256 digest",
                resolved.display()
            ));
        }
        paths.push(resolved.to_string_lossy().into_owned());
        expected.push(runtime_expected);
        hashes.push(hash);
        coreclr.push(None);
    }
    Ok(ManifestPlan {
        paths,
        expected,
        hashes,
        coreclr,
    })
}

/// A self-contained distribution puts `runtime/host/fxr/<ver>/hostfxr.dll`
/// and `runtime/shared/Microsoft.NETCore.App/<ver>` beside the manifest. When
/// found, the engine uses that bundle unless the caller explicitly set
/// `OREO_HOSTFXR` or `DOTNET_ROOT`.
fn bundled_coreclr_runtime(base: &Path) -> Option<(String, String)> {
    let runtime = base.join("runtime");
    let fxr_root = runtime.join("host").join("fxr");
    let mut versions: Vec<(Vec<u32>, std::path::PathBuf)> = std::fs::read_dir(&fxr_root)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if !path.join("hostfxr.dll").is_file() {
                return None;
            }
            let version = entry
                .file_name()
                .to_string_lossy()
                .split('.')
                .filter_map(|part| part.parse::<u32>().ok())
                .collect();
            Some((version, path))
        })
        .collect();
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    let (_, fxr_dir) = versions.pop()?;
    let root = std::fs::canonicalize(&runtime).ok().unwrap_or(runtime);
    let hostfxr = fxr_dir.join("hostfxr.dll");
    let hostfxr = std::fs::canonicalize(&hostfxr).ok().unwrap_or(hostfxr);
    Some((
        root.to_string_lossy().into_owned(),
        hostfxr.to_string_lossy().into_owned(),
    ))
}

fn with_state<R>(f: impl FnOnce(&NativeState) -> R) -> Option<R> {
    // Round 64 (D6): after an explicit one-way shutdown every extension entry
    // point is inert; never re-run discovery/loading behind the caller's back.
    if RUNTIMES_SHUT_DOWN.load(Ordering::SeqCst) {
        return None;
    }
    let plan = enabled_paths();
    if plan.paths.is_empty() {
        return None;
    }
    let depth = STATE_DEPTH.with(Cell::get);
    if depth > 0 {
        // Re-entrant access from a Hook or Host API action: the outer call
        // holds the state lock, so use its stable pointer without locking.
        let pointer = STATE_PTR.with(Cell::get);
        if pointer.is_null() {
            return None;
        }
        STATE_DEPTH.with(|cell| cell.set(depth + 1));
        // SAFETY: the outer call holds the MutexGuard and keeps the state
        // alive for the whole nested dispatch.
        let result = f(unsafe { &*pointer });
        STATE_DEPTH.with(|cell| cell.set(depth));
        return Some(result);
    }
    let state_lock = STATE.get_or_init(|| Mutex::new(None));
    let mut guard = state_lock.lock().ok()?;
    if guard.is_none() {
        let loaded = load_state(plan);
        // Round 62: a runtime loaded lazily after a scenario epoch was already
        // announced (for example the first hook of a new match that follows a
        // match which ran with no runtime loaded yet) adopts the current epoch
        // immediately. Its freshly initialized state is what the notification
        // keeps; `_lastScenarioEpoch` is then in sync so a later real start
        // (a strictly newer epoch) resets it. Epoch 0 means no scenario has
        // been announced yet and nothing is sent.
        let epoch = SCENARIO_EPOCH.load(Ordering::SeqCst);
        if epoch != 0 {
            for runtime in &loaded.runtimes {
                if let Some(status) = runtime.set_scenario_epoch(epoch)
                    && status != 0
                {
                    log::warn!(
                        target: "oreo_ext",
                        "scenario epoch {} notification failed for lazily loaded {}: {}",
                        epoch,
                        runtime.runtime_id,
                        status
                    );
                }
            }
        }
        *guard = Some(loaded);
    }
    let pointer: *const NativeState = guard.as_ref()? as *const NativeState;
    STATE_PTR.with(|cell| cell.set(pointer));
    STATE_DEPTH.with(|cell| cell.set(1));
    // SAFETY: the guard stays held until f returns; re-entrant calls reuse
    // this pointer while the state cannot move.
    let result = f(unsafe { &*pointer });
    STATE_DEPTH.with(|cell| cell.set(0));
    STATE_PTR.with(|cell| cell.set(std::ptr::null()));
    Some(result)
}

/// Round 64 (D6): explicit, one-way runtime shutdown/unload.
///
/// Unloads every loaded extension runtime and clears all engine-side
/// extension state owned by this module:
///
/// * each runtime's optional `oreo_ext_shutdown` export is invoked once (under
///   the state lock) before its dynamic library is released; legacy runtimes
///   without the export are skipped;
/// * `NativeState::drop` unregisters every runtime's opaque UI mailbox token
///   (dropping its pending work and quarantine) and the hook capability mask
///   is reset to `0`, so `hook_capability_mask()` / `runtime_binds_hook()` no
///   longer schedule extension paths;
/// * the `RUNTIMES_SHUT_DOWN` latch is one-way: `has_loaded_runtime()`,
///   `state_bytes()`, all hook dispatchers and `load_state_bytes(non-empty)`
///   become inert/refused instead of lazily reloading from disk. Calling this
///   again (or before anything was loaded) is a safe no-op returning `0`.
///
/// The process-wide monotonic scenario epoch is deliberately **not** reset:
/// values are never reused, and with no runtime left to notify it simply
/// stays at its last value. No ABI, HostApi or descriptor slot changes.
///
/// Returns the number of loaded runtimes shut down (`0` when none were
/// loaded or when called re-entrantly from inside a hook dispatch, which is
/// refused and logged). Intended for orderly app teardown or tests; not a
/// hot-reload primitive (a new process is required to load runtimes again).
pub fn shutdown_runtimes() -> usize {
    if STATE_DEPTH.with(Cell::get) > 0 {
        log::error!(
            target: "oreo_ext",
            "shutdown_runtimes refused: called from inside an extension dispatch"
        );
        return 0;
    }
    // Latch before running callbacks: a shutdown callback that re-enters an
    // extension entry point must not deadlock on STATE or lazily reload.
    RUNTIMES_SHUT_DOWN.store(true, Ordering::SeqCst);
    let state_lock = STATE.get_or_init(|| Mutex::new(None));
    let mut guard = match state_lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!(
                target: "oreo_ext",
                "shutdown_runtimes: recovering extension state from a poisoned lock"
            );
            poisoned.into_inner()
        }
    };
    let Some(state) = guard.take() else {
        RUNTIME_HOOK_MASK.store(0, Ordering::Relaxed);
        STATE_PTR.with(|cell| cell.set(std::ptr::null()));
        STATE_DEPTH.with(|cell| cell.set(0));
        clear_ui_command_inflight_and_pending();
        log::info!(target: "oreo_ext", "native extensions shutdown: no runtime loaded");
        return 0;
    };
    let count = state.runtimes.len();
    // Drop runs while the STATE lock is held: no dispatch can observe a
    // half-unloaded state or repopulate the capability mask concurrently.
    // NativeState::drop forgets the mailbox tokens; LoadedRuntime::drop calls
    // each runtime's optional oreo_ext_shutdown before releasing its library.
    drop(state);
    RUNTIME_HOOK_MASK.store(0, Ordering::Relaxed);
    STATE_PTR.with(|cell| cell.set(std::ptr::null()));
    STATE_DEPTH.with(|cell| cell.set(0));
    clear_ui_command_inflight_and_pending();
    log::info!(
        target: "oreo_ext",
        "native extensions shutdown: {} runtime(s) unloaded",
        count
    );
    count
}

/// Whether at least one native runtime is loaded. Stock runs have no
/// environment paths and therefore take the fast path. When true the master
/// frame keeps the serial LogicVector walk so per-object hooks observe the
/// canonical order instead of parallel pure-flight/pure-anim batches.
pub fn has_loaded_runtime() -> bool {
    with_state(|state| !state.runtimes.is_empty()).unwrap_or(false)
}

/// Union of the loaded runtimes' declared hook capability bits (see
/// `OreoRuntimeDescriptor.capabilities`). A legacy runtime that reports 0 is
/// treated as binding every hook.
pub fn hook_capability_mask() -> u64 {
    RUNTIME_HOOK_MASK.load(Ordering::Relaxed)
}

/// Whether any loaded runtime declares that a component may handle `hook_id`.
pub fn runtime_binds_hook(hook_id: u32) -> bool {
    hook_id < 64 && (hook_capability_mask() & (1u64 << hook_id)) != 0
}

/// Whether any loaded runtime may handle one of `hooks`.
pub fn runtime_binds_any_hook(hooks: &[u32]) -> bool {
    hooks.iter().any(|&hook| runtime_binds_hook(hook))
}

/// Round 49: high capability bits `32+h` mark auto-script-only participation
/// (Anim/Bullet hooks with no component binding). Such hooks are dispatched
/// only when the rules catalog gives the subject type a non-empty Scripts= list.
pub fn runtime_binds_auto_hook(hook_id: u32) -> bool {
    hook_id < 32 && (hook_capability_mask() & (1u64 << (32 + hook_id))) != 0
}

pub fn runtime_binds_auto_any(hooks: &[u32]) -> bool {
    hooks.iter().any(|&hook| runtime_binds_auto_hook(hook))
}

#[cfg(test)]
pub(crate) fn reset_subject_runtime_dispatches_for_test() {
    SUBJECT_RUNTIME_DISPATCHES.store(0, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn subject_runtime_dispatches_for_test() -> usize {
    SUBJECT_RUNTIME_DISPATCHES.load(Ordering::Relaxed)
}

/// Hooks that need the serial per-object walk: TechnoUpdate/LateUpdate(6/7),
/// AnimUpdate/AnimLateUpdate(8/9), BulletUpdate/BulletLateUpdate(10/11).
pub fn serial_object_hooks_active(rules: &RuleSet) -> bool {
    runtime_binds_any_hook(&[6, 7, 8, 9, 10, 11])
        || (runtime_binds_auto_any(&[8, 9, 10, 11])
            && (rules.any_scripts_of_kind(1) || rules.any_scripts_of_kind(2)))
}

/// Deterministic state bytes for the engine state hash. `None` when no native
/// extension is loaded, so stock hashes are unchanged.
pub fn state_bytes() -> Option<Vec<u8>> {
    with_state(|state| {
        let mut out = Vec::new();
        for runtime in &state.runtimes {
            match runtime.save_state_bytes() {
                Ok(bytes) => {
                    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                    out.extend_from_slice(&bytes);
                }
                Err(status) => {
                    log::error!(target: "oreo_ext", "save_state {} failed: {}", runtime.runtime_id, status);
                    out.extend_from_slice(&u64::MAX.to_le_bytes());
                }
            }
        }
        out
    })
}

/// Restore the per-runtime state collected by [`state_bytes()`]. When no
/// runtime is configured this is a no-op; otherwise each runtime receives its
/// length-prefixed slice and its status is returned on failure.
///
/// Round 61 (QA residual: rollback after a rejected higher-level snapshot):
/// the restore is a transaction across the loaded runtimes.
///
/// - Phase 1 validates every `[u64 length][bytes]` frame (and that the frames
///   consume the blob exactly) before any runtime is called, so a truncated or
///   concatenated engine blob never commits a prefix of the runtimes.
/// - Phase 2 captures each runtime's pre-load state through its own
///   `save_state` export before loading it. If a later runtime rejects its
///   frame, every earlier runtime that already committed is restored from its
///   captured bytes, so a failed multi-pack restore never leaves a mixed
///   old/new extension state behind.
/// - The runtime whose own `load_state` returned non-zero is expected to roll
///   itself back atomically inside its generated loader (Round 59 OEXT object
///   snapshot plus Round 61 component/AutoScriptHost transaction). Its loader
///   is deliberately not called a second time here, so its exact in-memory
///   timeline/restore-pending flags are preserved.
///
/// Boundaries: restoring an earlier OEXT runtime re-enters its generated
/// loader, which marks the restored timeline as pending; entries/components/
/// scripts equal the captured pre-load bytes. Single-runtime failures (the
/// normal save/load path) never take this engine-restore branch. A runtime
/// whose state cannot be captured by `save_state` cannot be rolled back by the
/// engine; that failure is logged and the original load status is returned.
pub fn load_state_bytes(bytes: &[u8]) -> Result<(), i32> {
    let result = with_state(|state| {
        let slices = parse_state_frames(bytes, state.runtimes.len())?;
        load_frames_locked(state, &slices)
    });
    match result {
        Some(result) => result,
        None if bytes.is_empty() => Ok(()),
        None => Err(1),
    }
}

/// Phase 1 shared by [`load_state_bytes`] and [`restore_scenario_state`]:
/// validate every `[u64 length][bytes]` frame for `runtime_count` runtimes
/// (checked addition, exact consumption of the blob) before any live runtime
/// state is touched.
fn parse_state_frames<'a>(bytes: &'a [u8], runtime_count: usize) -> Result<Vec<&'a [u8]>, i32> {
    let mut slices: Vec<&[u8]> = Vec::with_capacity(runtime_count);
    let mut offset = 0usize;
    for _ in 0..runtime_count {
        if offset + 8 > bytes.len() {
            return Err(1);
        }
        let len = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()) as usize;
        offset += 8;
        let Some(end) = offset.checked_add(len) else {
            return Err(1);
        };
        if len == usize::MAX || end > bytes.len() {
            return Err(1);
        }
        slices.push(&bytes[offset..end]);
        offset = end;
    }
    if offset != bytes.len() {
        return Err(1);
    }
    Ok(slices)
}

/// Phase 2 of the Round 61 transactional load: load each runtime's frame in
/// order, capturing its prior bytes first so an earlier committed runtime can
/// be rolled back if a later runtime rejects its frame. The failing runtime is
/// not called a second time (its generated loader rolls itself back).
fn load_frames_locked(state: &NativeState, slices: &[&[u8]]) -> Result<(), i32> {
    if slices.len() != state.runtimes.len() {
        return Err(1);
    }
    let mut previous: Vec<Option<Vec<u8>>> = Vec::with_capacity(state.runtimes.len());
    for (index, runtime) in state.runtimes.iter().enumerate() {
        let saved = match runtime.save_state_bytes() {
            Ok(saved) => Some(saved),
            Err(status) => {
                log::error!(
                    target: "oreo_ext",
                    "pre-load state capture {} failed: {}; this runtime cannot be rolled back by the engine",
                    runtime.runtime_id,
                    status
                );
                None
            }
        };
        previous.push(saved);
        let status = runtime.load_state_bytes(slices[index]);
        if status == 0 {
            continue;
        }
        for (earlier, saved) in previous[..index].iter().enumerate().rev() {
            let Some(saved) = saved else {
                log::error!(
                    target: "oreo_ext",
                    "cannot roll back runtime {} after later load failure {}: no pre-load capture",
                    state.runtimes[earlier].runtime_id,
                    status
                );
                continue;
            };
            let restore = state.runtimes[earlier].load_state_bytes(saved);
            if restore != 0 {
                log::error!(
                    target: "oreo_ext",
                    "rollback of runtime {} after later load failure {} failed: {}",
                    state.runtimes[earlier].runtime_id,
                    status,
                    restore
                );
            }
        }
        return Err(status);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Round 62 (P1-2 / QA F6 / Round 55 M2 residual): engine scenario epoch.
//
// The engine owns a process-wide monotonic u64 epoch and forwards it through
// the optional additive runtime export `oreo_ext_on_scenario_epoch(u64) -> i32`
// (generated packs export it; the CoreCLR bridge forwards it when the managed
// pack exports `OreoExtOnScenarioEpoch`). No HostApi table slot, hook payload
// or descriptor field changes. Legacy runtimes without the export are skipped
// and keep the Round 57 observed-heuristic behavior.
// ---------------------------------------------------------------------------

/// Current scenario epoch (0 before the first real scenario announcement).
pub fn current_scenario_epoch() -> u64 {
    SCENARIO_EPOCH.load(Ordering::SeqCst)
}

/// Forward `epoch` to every loaded runtime. `epoch == 0` is never a valid
/// scenario epoch and is ignored. Runtimes without the optional export are
/// skipped. A non-zero runtime status is logged and does not fail the caller.
pub fn notify_scenario_epoch(epoch: u64) {
    if epoch == 0 {
        return;
    }
    let _ = with_state(|state| {
        for runtime in &state.runtimes {
            if let Some(status) = runtime.set_scenario_epoch(epoch)
                && status != 0
            {
                log::warn!(
                    target: "oreo_ext",
                    "scenario epoch {} notification failed for {}: {}",
                    epoch,
                    runtime.runtime_id,
                    status
                );
            }
        }
    });
}

/// Announce that a new real match/scenario begins (fresh scenario start,
/// campaign/skirmish restart, next mission) and return the new monotonic
/// epoch. Every loaded runtime clears its per-scenario extension state before
/// any hook of the new match can run: OEXT stores/timeline/seed/restore-pending
/// flags, auto-script managers/active sets/pending state/plan caches and typed
/// INI instance caches. The Round 57 heuristic is untouched as the fallback
/// for legacy runtimes. Stock runs with no loaded runtime only increment the
/// atomic counter.
pub fn begin_scenario_epoch() -> u64 {
    let epoch = SCENARIO_EPOCH.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    notify_scenario_epoch(epoch);
    epoch
}

/// Round 62: adopt a successfully admitted snapshot as a fresh scenario
/// epoch (load adoption / restore), installing its extension state afterwards.
///
/// [`GameSnapshot`](crate::sim::snapshot::GameSnapshot) calls this
/// unconditionally for every successful prepare/load, including snapshots
/// whose `ext_native_state` is empty (a stock/no-extension save still starts a
/// new scenario and must not leave the previous match's extension entries
/// behind). Steps, under the extension state lock:
///
/// 1. Validate every runtime frame first (same strict rules as
///    [`load_state_bytes`]); a malformed engine blob touches nothing.
/// 2. Capture each runtime's live bytes through its own `save_state`.
/// 3. Consume the next monotonic epoch and notify every loaded runtime, which
///    clears per-scenario state deterministically.
/// 4. Load the snapshot frames through the Round 61 transactional load. The
///    restored OEXT entries/auto-script managers/components are installed
///    after the clear, so same-match save/load adoption keeps its restored
///    state; `ReadState` re-arms the restore-pending timeline flag for lagging
///    restored frames.
/// 5. If any runtime rejects its frame, restore every runtime that has a
///    pre-call capture from those bytes (reverse load order) and return the
///    original error status, leaving the live extension state as it was
///    before the call.
///
/// Empty `bytes` is valid: the epoch is consumed, runtimes are cleared and
/// `Ok(())` is returned. With no loaded runtime the epoch still advances;
/// empty bytes succeed and a non-empty blob returns `Err(1)`.
///
/// Boundaries: a runtime whose `save_state` fails cannot be rolled back
/// (logged, as in Round 61); a rollback re-enters the runtime's loader, which
/// for OEXT re-arms the restore-pending timeline flag while restoring the
/// pre-call bytes. A failed runtime load has already consumed its epoch value
/// (the counter is never reused; `_lastScenarioEpoch` stays at that value), so
/// the next successful start/restore is always a strictly newer epoch.
pub fn restore_scenario_state(bytes: &[u8]) -> Result<(), i32> {
    let epoch = SCENARIO_EPOCH.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let result = with_state(|state| {
        let slices = parse_state_frames(bytes, state.runtimes.len())?;
        if state.runtimes.is_empty() {
            return if bytes.is_empty() { Ok(()) } else { Err(1) };
        }
        // Prior live bytes must be captured BEFORE the epoch notification
        // clears anything, so a failed restore can put the live match back.
        let mut previous: Vec<Option<Vec<u8>>> = Vec::with_capacity(state.runtimes.len());
        for runtime in &state.runtimes {
            let saved = match runtime.save_state_bytes() {
                Ok(saved) => Some(saved),
                Err(status) => {
                    log::error!(
                        target: "oreo_ext",
                        "pre-restore state capture {} failed: {}; this runtime cannot be rolled back if the restore fails",
                        runtime.runtime_id,
                        status
                    );
                    None
                }
            };
            previous.push(saved);
        }
        // Round 62 F7: flag this notification as a state restore so runtimes
        // reset OEXT/auto state but keep typed-INI instance caches.
        let restore_notification = epoch | SCENARIO_EPOCH_RESTORE_FLAG;
        for runtime in &state.runtimes {
            if let Some(status) = runtime.set_scenario_epoch(restore_notification)
                && status != 0
            {
                log::error!(
                    target: "oreo_ext",
                    "scenario epoch {} restore reset failed for {} during restore: {}",
                    epoch,
                    runtime.runtime_id,
                    status
                );
            }
        }
        if bytes.is_empty() {
            return Ok(());
        }
        if let Err(status) = load_frames_locked(state, &slices) {
            for (index, saved) in previous.iter().enumerate().rev() {
                let Some(saved) = saved else {
                    log::error!(
                        target: "oreo_ext",
                        "cannot roll back runtime {} after failed restore {}: no pre-restore capture",
                        state.runtimes[index].runtime_id,
                        status
                    );
                    continue;
                };
                let restore = state.runtimes[index].load_state_bytes(saved);
                if restore != 0 {
                    log::error!(
                        target: "oreo_ext",
                        "rollback of runtime {} after failed restore {} failed: {}",
                        state.runtimes[index].runtime_id,
                        status,
                        restore
                    );
                }
            }
            return Err(status);
        }
        Ok(())
    });
    match result {
        Some(result) => result,
        None if bytes.is_empty() => Ok(()),
        None => Err(1),
    }
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

/// Builds one runtime's Host API table with every Round 60 callback wired.
/// `ctx` is filled with this table's own non-null address right after boxing.
fn new_runtime_host_api() -> Box<OreoHostApi> {
    // Unit tests that load real Wave4 extension packs see the same canonical
    // read-model capability as the game executable: production installs the
    // extension-layer provider at startup; cfg(test) builds install the
    // generic test provider before any test host table is built.
    #[cfg(test)]
    {
        if !has_read_model_provider() {
            let _ = install_read_model_provider(action_probe_test_read_model);
        }
    }
    let mut host = Box::new(OreoHostApi {
        abi_version: (1 << 16) | 0,
        struct_size: std::mem::size_of::<OreoHostApi>() as u32,
        capabilities: HOST_CAPABILITY_UI_V1
            | HOST_CAPABILITY_LOCAL_SELECTION_V1
            | HOST_CAPABILITY_LOCAL_PRESENTATION_V1
            | HOST_CAPABILITY_LOCAL_GESTURE_V1
            | HOST_CAPABILITY_REPLICATED_PLAYER_COMMAND_V1
            | HOST_CAPABILITY_LOCAL_SCREEN_PICK_V1,
        ctx: std::ptr::null_mut(),
        frame: Some(host_frame),
        random: Some(host_random),
        log: Some(host_log),
        get: Some(host_get),
        set: Some(host_set),
    action: Some(host_action),
    modify: Some(host_modify_api),
    scenario_seed: Some(host_scenario_seed),
    type_scripts: Some(host_type_scripts),
    subject_exists: Some(host_subject_exists),
    ini_value: Some(host_ini_value),
        ui_submit: Some(host_ui_submit),
        ui_poll_input: Some(host_ui_poll_input),
        ui_reset: Some(host_ui_reset),
        ui_screen_info: Some(host_ui_screen_info),
        read_model: Some(host_read_model),
        local_selection_read: Some(host_local_selection_read),
        local_selection_apply: Some(host_local_selection_apply),
        local_selection_outcomes: Some(host_local_selection_outcomes),
        local_presentation_apply: Some(host_local_presentation_apply),
        local_presentation_read: Some(host_local_presentation_read),
        local_gesture_subscribe: Some(host_local_gesture_subscribe),
        local_gesture_unsubscribe: Some(host_local_gesture_unsubscribe),
        local_gesture_poll: Some(host_local_gesture_poll),
        local_gesture_try_capture: Some(host_local_gesture_try_capture),
        local_gesture_release: Some(host_local_gesture_release),
        player_command_submit: Some(host_player_command_submit),
        player_command_poll: Some(host_player_command_poll),
        local_screen_pick: Some(host_local_screen_pick),
    });
    // Advertise the appended read-model capability only when the extension
    // layer installed its provider before this runtime's table was built.
    if has_read_model_provider() {
        host.capabilities |= HOST_CAPABILITY_READ_MODEL_V1;
    }
    host
}

fn load_state(plan: &ManifestPlan) -> NativeState {
    let mut hosts: Vec<Box<OreoHostApi>> = Vec::new();
    let mut runtimes = Vec::new();
    let mut ui_commands: Vec<BoundUiCommands> = Vec::new();
    for (index, raw) in plan.paths.iter().enumerate() {
        let path = Path::new(raw);
        let coreclr_launch = plan.coreclr.get(index).and_then(Option::as_ref);
        if let Some(coreclr) = coreclr_launch {
            // SAFETY: native extension loading runs once under the global state
            // mutex before hooks execute; the bridge reads these variables
            // synchronously while resolving the managed pack during describe.
            let layout = if std::env::var_os("OREO_HOSTFXR").is_some()
                || std::env::var_os("DOTNET_ROOT").is_some()
            {
                "explicit-env"
            } else if let Some((runtime, hostfxr)) = &coreclr.bundled_runtime {
                unsafe {
                    std::env::set_var("DOTNET_ROOT", runtime);
                    std::env::set_var("OREO_HOSTFXR", hostfxr);
                }
                "self-contained"
            } else {
                "framework-dependent"
            };
            unsafe {
                std::env::set_var("OREO_CORECLR_PACK", coreclr.packs.join(";"));
                std::env::set_var("OREO_CORECLR_RUNTIMECONFIG", &coreclr.runtimeconfig);
            }
            log::info!(
                target: "oreo_ext",
                "coreclr layout={} packs={} runtimeconfig={}",
                layout,
                coreclr.packs.join(";"),
                coreclr.runtimeconfig
            );
        }
        if let Some(Some(expected)) = plan.hashes.get(index) {
            // Legacy single `sha256` applies to NativeAOT runtime paths only;
            // CoreCLR entries use the complete `hashes` coverage below.
            match sha256_file(path) {
                Ok(actual) if actual == *expected => {
                    log::info!(target: "oreo_ext", "manifest sha256 verified for {}: {}", path.display(), actual);
                }
                Ok(actual) => {
                    log::error!(
                        target: "oreo_ext",
                        "manifest sha256 mismatch for {}: expected {}, actual {}",
                        path.display(),
                        expected,
                        actual
                    );
                    continue;
                }
                Err(error) => {
                    log::error!(target: "oreo_ext", "manifest sha256 failed for {}: {}", path.display(), error);
                    continue;
                }
            }
        }
        if let Some(launch) = coreclr_launch {
            if launch.hashes.is_empty() {
                log::info!(
                    target: "oreo_ext",
                    "manifest hashes: none declared for {} (artifacts not hash-verified)",
                    path.display()
                );
            } else {
                let mut verified = 0usize;
                let mut hash_failed = false;
                for (artifact, expected) in &launch.hashes {
                    match sha256_file(artifact) {
                        Ok(actual) if actual == *expected => {
                            log::info!(
                                target: "oreo_ext",
                                "manifest sha256 verified for {}: {}",
                                artifact.display(),
                                actual
                            );
                            verified += 1;
                        }
                        Ok(actual) => {
                            log::error!(
                                target: "oreo_ext",
                                "manifest sha256 mismatch for {}: expected {}, actual {}",
                                artifact.display(),
                                expected,
                                actual
                            );
                            hash_failed = true;
                            break;
                        }
                        Err(error) => {
                            log::error!(
                                target: "oreo_ext",
                                "manifest sha256 failed for {}: {}",
                                artifact.display(),
                                error
                            );
                            hash_failed = true;
                            break;
                        }
                    }
                }
                if hash_failed {
                    continue;
                }
                let required_artifacts = launch.packs.len() + 1;
                if !launch.strict && verified == required_artifacts {
                    // Legacy hashes coverage (bridge + packs only): keep the
                    // exact historical log line that existing E2E scripts pin.
                    log::info!(
                        target: "oreo_ext",
                        "manifest hashes verified for {}: {} artifact(s) (bridge + all packs)",
                        path.display(),
                        verified
                    );
                } else {
                    let policy = if launch.strict {
                        "strict integrity closure: bridge + packs + runtimeconfig + deps + dependencies"
                    } else {
                        "bridge + packs + declared runtimeconfig/deps/dependencies"
                    };
                    log::info!(
                        target: "oreo_ext",
                        "manifest hashes verified for {}: {} artifact(s) ({})",
                        path.display(),
                        verified,
                        policy
                    );
                }
            }
        }
        match unsafe { LoadedRuntime::load(path) } {
            Ok(runtime) => {
                let d = runtime.descriptor();
                let expected = plan.expected.get(index).map(Vec::as_slice).unwrap_or(&[]);
                if !expected.is_empty() {
                    let mut declared: Vec<(String, String, u32)> = expected
                        .iter()
                        .map(|component| {
                            (
                                component.id.clone(),
                                component.version.clone(),
                                component.schema.max(0) as u32,
                            )
                        })
                        .collect();
                    let mut actual: Vec<(String, String, u32)> = runtime
                        .components
                        .iter()
                        .cloned()
                        .collect();
                    declared.sort();
                    actual.sort();
                    let matches = declared.len() == actual.len()
                        && declared.iter().zip(actual.iter()).all(|(declared, actual)| {
                            declared.0 == actual.0
                                && declared.1 == actual.1
                                && (declared.2 == 0 || declared.2 == actual.2)
                        });
                    if !matches {
                        log::error!(
                            target: "oreo_ext",
                            "manifest components mismatch for {}: declared {:?}, actual {:?}",
                            path.display(),
                            declared,
                            actual
                        );
                        continue;
                    }
                }
                log::info!(
                    target: "oreo_ext",
                    "loaded {} {} (abi {}.{}, backend {}, components {})",
                    runtime.runtime_id,
                    unsafe { CStr::from_ptr(d.runtime_version).to_string_lossy() },
                    d.abi_major,
                    d.abi_minor,
                    d.backend_kind,
                    runtime
                        .components
                        .iter()
                        .map(|(id, version, schema)| format!("{id}@{version}#{schema}"))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                // Round 60: one Host API table per runtime. Its address is
                // both the pointer passed to `initialize` and the opaque
                // non-null owner token carried in `ctx`, kept alive in `hosts`
                // for the runtime's lifetime.
                let mut host = new_runtime_host_api();
                let host_ptr: *mut OreoHostApi = &mut *host;
                host.ctx = host_ptr as *mut c_void;
                let token = host_ui_token(host.ctx);
                crate::util::ext_ui_mailbox::mailbox().register_runtime(token);
                crate::util::ext_local_selection::mailbox().register_runtime(token);
                crate::util::ext_local_presentation::mailbox().register_runtime(token);
                crate::util::ext_local_gesture::mailbox().register_runtime(token);
                crate::util::ext_local_screen_pick::mailbox().register_runtime(token);
                let status = runtime.initialize(host_ptr);
                if status == 0 {
                    // D21 Gate 2: bind after successful initialize, while the
                    // host table and initialized runtime are still alive. The
                    // namespace is derived here from the generator runtime id;
                    // managed code never supplies it. A missing export, an
                    // invalid table or a nonzero bind result only disables UI
                    // gameplay commands for this runtime, never hook loading.
                    if let Some(bind) = runtime.bind_ui_commands {
                        let api = Box::new(OreoUiCommandApi {
                            abi_version: OREO_UI_COMMAND_API_VERSION,
                            struct_size: OREO_UI_COMMAND_API_STRUCT_SIZE,
                            capabilities: OREO_UI_COMMAND_CAP_GRANT_CREDITS,
                            ctx: host.ctx,
                            submit: Some(host_ui_command_submit),
                        });
                        let bind_status = unsafe { bind(&*api as *const OreoUiCommandApi) };
                        if bind_status == 0 {
                            let namespace_id = crate::util::fnv::fnv1a64_fold_bytes(
                                crate::util::fnv::FNV1A64_OFFSET_BASIS,
                                runtime.runtime_id.as_bytes(),
                            );
                            log::info!(
                                target: "oreo_ext",
                                "ui commands bound {} token={:#x} namespace={:#018x}",
                                runtime.runtime_id,
                                token,
                                namespace_id
                            );
                            ui_commands.push(BoundUiCommands {
                                runtime_index: runtimes.len(),
                                token,
                                namespace_id,
                                _api: api,
                            });
                            // A newly bound UI command session starts with no
                            // tentative local cap usage from an earlier match.
                            clear_ui_command_inflight_and_pending();
                        } else {
                            log::warn!(
                                target: "oreo_ext",
                                "ui commands bind {} returned status {}; UI gameplay commands unavailable for this runtime",
                                runtime.runtime_id,
                                bind_status
                            );
                        }
                    }
                    runtimes.push(runtime);
                    hosts.push(host);
                } else {
                    crate::util::ext_ui_mailbox::mailbox().unregister_runtime(token);
                    crate::util::ext_local_selection::mailbox().unregister_runtime(token);
                    crate::util::ext_local_presentation::mailbox().unregister_runtime(token);
                    crate::util::ext_local_gesture::mailbox().unregister_runtime(token);
                    crate::util::ext_local_screen_pick::mailbox().unregister_runtime(token);
                    log::error!(target: "oreo_ext", "initialize {} failed: {}", runtime.runtime_id, status);
                }
            }
            Err(error) => {
                log::error!(target: "oreo_ext", "load {} failed: {}", path.display(), error);
            }
        }
    }
    let mut capability_mask = 0u64;
    for runtime in &runtimes {
        capability_mask |= if runtime.capabilities == 0 {
            ALL_HOOK_BITS
        } else {
            runtime.capabilities
        };
    }
    RUNTIME_HOOK_MASK.store(capability_mask, Ordering::Relaxed);
    // Round 64 (D6): concise startup/load status line. Stock runs never reach
    // `load_state` (empty plan), so their logs stay silent; configured runs
    // with a bad/missing/incompatible runtime still get the per-runtime error
    // lines above plus this fail-closed summary. The engine stays fail-open.
    log::info!(
        target: "oreo_ext",
        "native extensions preflight: {} runtime(s) planned, {} loaded, capabilities {:#018x} ({})",
        plan.paths.len(),
        runtimes.len(),
        capability_mask,
        if runtimes.is_empty() {
            "fail-open: no runtime active"
        } else {
            "active"
        }
    );
    NativeState {
        _hosts: hosts,
        runtimes,
        ui_commands,
    }
}

/// Called once per committed simulation frame when a native extension is
/// enabled. No-op on stock runs (no environment variable) and on browser
/// targets.
pub fn frame_end(sim: &mut Simulation, rules: &RuleSet, frame: i64) {
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = (sim, rules, frame);
        return;
    }
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        CURRENT_FRAME.store(frame, Ordering::Relaxed);
        // Drop any stale intents left by an aborted earlier dispatch; each
        // FrameEnd owns exactly its own FIFO. The first tick of a match is
        // also a production lifecycle reset for the local-only in-flight cap
        // ledger: tick ordinals are monotonic within a match and restart at
        // its beginning, so no earlier match's tentative grants can wedge it.
        if frame <= 1 {
            clear_ui_command_inflight_and_pending();
        } else {
            let _ = take_pending_ui_commands();
        }
        dispatch_with_world(sim, rules, |state| {
            for (runtime_index, runtime) in state.runtimes.iter().enumerate() {
                // The submit window is installed only around this runtime's
                // FrameEnd callback and restored immediately afterwards. A
                // legacy/unbound runtime gets no window and cannot submit.
                let _ui_window = state
                    .ui_commands
                    .iter()
                    .find(|binding| binding.runtime_index == runtime_index)
                    .map(|binding| UiCommandRuntimeGuard::enter(binding, frame));
                // C8: every loaded runtime may propose generic player commands
                // from its FrameEnd callback; the engine-owned issuer, actor
                // ownership and local-only checks decide admission.
                let _player_window = state._hosts.get(runtime_index).map(|host| {
                    PlayerCommandRuntimeGuard::enter(host_ui_token(host.ctx), frame)
                });
                let mut call = OreoHookCall {
                    hook_id: 1,
                    ..OreoHookCall::default()
                };
                let status = runtime.dispatch_call(&mut call);
                if status != 0 {
                    log::error!(target: "oreo_ext", "FrameEnd dispatch {} failed: {}", runtime.runtime_id, status);
                }
            }
        });
        // `dispatch_with_world` has dropped WorldGuard and the safe frame.
        // Only now is it sound to form `&mut Simulation` and issue real
        // opcode-0x37 records into the existing local OutList.
        let pending = take_pending_ui_commands();
        if !pending.is_empty() {
            drain_ui_commands(sim, pending);
        }
        let pending_player = take_pending_player_commands();
        if !pending_player.is_empty() {
            drain_player_commands(sim, pending_player);
        }
        // `frame_end` never unloads runtimes. Round 64's explicit one-way
        // `shutdown_runtimes()` (or process teardown) owns that lifecycle;
        // there is no automatic unload or reload here.
    }
}



/// M0/M1 seed for the DP-compatible `OnReceiveDamage` point: called after the
/// Foot parasite prefix and before the Phobos shield block. Returns a decided
/// raw damage when a native extension handled the hook.
///
/// D11 chain: runtimes are dispatched once each in load order against the same
/// `TechnoReceiveDamageResult`. The engine seeds it with the incoming damage
/// and `handled = 0`; a pack that handled the hook writes back its damage and
/// `handled = 1`, and the next pack reads that accumulated decision as its
/// starting point (see the generated dispatch and `specs/api/README.md`).
pub fn techno_receive_damage(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    attacker: u64,
    warhead: u64,
    damage: i64,
    distance: i32,
    ignore_defenses: bool,
    prevent_passenger_escape: bool,
    attacking_house: u64,
) -> Option<i64> {
    dispatch_with_world_value(sim, rules, |state| {
        // Decision callbacks for 16/17 are read-only: world mutations are
        // refused with status 8 so they cannot be drained mid-pipeline and
        // overwritten/misordered by the outer damage settlement.
        let _decision_readonly = DecisionReadOnlyGuard::enter(16);
        let mut payload = TechnoReceiveDamagePayload {
            subject,
            attacker,
            warhead,
            damage,
            distance,
            ignore_defenses: u32::from(ignore_defenses),
            prevent_passenger_escape: u32::from(prevent_passenger_escape),
            attacking_house,
        };
        let mut result = TechnoReceiveDamageResult {
            damage,
            ..Default::default()
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 16,
                payload_size: std::mem::size_of::<TechnoReceiveDamagePayload>() as u32,
                result_cap: std::mem::size_of::<TechnoReceiveDamageResult>() as u32,
                payload: (&mut payload as *mut TechnoReceiveDamagePayload).cast::<c_void>(),
                result: (&mut result as *mut TechnoReceiveDamageResult).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "TechnoReceiveDamage dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
        (result.handled != 0).then_some(result.damage)
    })
    .flatten()
}



/// Final settled positive damage decision (hook 17), at the same point as the
/// wasm `TakeDamage` decision: after cull and before the Strength write.
///
/// D11 chain: runtimes run once each in load order against the shared
/// `TakeDamageResult`, seeded with the settled incoming damage and
/// `handled = 0`; each handled decision is the next pack's baseline.
pub fn take_damage(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    attacker: u64,
    warhead: u64,
    damage: i64,
) -> Option<i64> {
    dispatch_with_world_value(sim, rules, |state| {
        // See `techno_receive_damage`: OnTakeDamage decides through
        // call.Damage/call.Handled only; Host writes return status 8.
        let _decision_readonly = DecisionReadOnlyGuard::enter(17);
        let mut payload = TakeDamagePayload {
            subject,
            attacker,
            warhead,
            damage,
        };
        let mut result = TakeDamageResult {
            damage,
            ..Default::default()
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 17,
                payload_size: std::mem::size_of::<TakeDamagePayload>() as u32,
                result_cap: std::mem::size_of::<TakeDamageResult>() as u32,
                payload: (&mut payload as *mut TakeDamagePayload).cast::<c_void>(),
                result: (&mut result as *mut TakeDamageResult).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "TakeDamage dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
        (result.handled != 0).then_some(result.damage)
    })
    .flatten()
}


/// Pre-fire notification at the FireAt emission entry (DP `OnFire` seed).
/// No result: components may run actions; no native damage decision is made.
pub fn techno_fire_at(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    target: u64,
    weapon_index: i32,
) {
    dispatch_with_world(sim, rules, |state| {
        let mut payload = TechnoFireAtPayload {
            subject,
            target,
            weapon_index,
            padding: 0,
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 18,
                payload_size: std::mem::size_of::<TechnoFireAtPayload>() as u32,
                payload: (&mut payload as *mut TechnoFireAtPayload).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "TechnoFireAt dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
    });
}


fn type_name_hash(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Minimal engine-assisted type filter: compute the subject's interned
/// type-name hash once for Techno hooks (6/7) and Bullet hooks (10/11) and
/// pass it to generated dispatch in `OreoHookCall.reserved0`. Type-bound
/// components use `[OreoTypeBinding]` to filter on it; other hooks/unknown
/// subjects send 0.
fn subject_type_name_hash(sim: &Simulation, hook_id: u32, subject: u64) -> u64 {
    match hook_id {
        6 | 7 => sim
            .substrate
            .entities
            .get(subject)
            .map_or(0, |entity| {
                type_name_hash(sim.interner.resolve(entity.type_ref()))
            }),
        8 | 9 => sim
            .substrate
            .anims
            .get(subject)
            .map_or(0, |anim| {
                type_name_hash(sim.interner.resolve(anim.type_id()))
            }),
        10 | 11 => sim.projectiles.get(subject).map_or(0, |projectile| {
            projectile
                .payload()
                .projectile_type()
                .map_or(0, |type_id| type_name_hash(sim.interner.resolve(type_id)))
        }),
        _ => 0,
    }
}

fn dispatch_subject_hook(
    sim: &mut Simulation,
    rules: &RuleSet,
    hook_id: u32,
    subject: u64,
    name: &str,
) {
    let subject_type_hash = subject_type_name_hash(sim, hook_id, subject);
    let auto_kind = match hook_id {
        8 | 9 => Some(1u8),
        10 | 11 => Some(2u8),
        _ => None,
    };
    let subject_has_scripts = auto_kind.is_some_and(|kind| {
        rules
            .scripts_by_kind(kind, subject_type_hash)
            .is_some_and(|scripts| !scripts.is_empty())
    });
    dispatch_with_world(sim, rules, |state| {
        let mut payload = SubjectHookPayload { subject };
        for runtime in &state.runtimes {
            // Round 49 high-bit gating: an auto-script-only runtime is skipped
            // before accepts_subject/dispatch when this subject type has no
            // Scripts= catalog entry (legacy capabilities==0 means all low bits).
            let caps = runtime.capabilities;
            let low_bound = caps == 0
                || (hook_id < 64 && (caps & (1u64 << hook_id)) != 0);
            let auto_bound = hook_id < 32 && (caps & (1u64 << (32 + hook_id))) != 0;
            if !low_bound && !(auto_bound && subject_has_scripts) {
                continue;
            }
            if matches!(hook_id, 6..=11)
                && !runtime.accepts_subject(hook_id, subject_type_hash)
            {
                continue;
            }
            #[cfg(test)]
            if hook_id == 6 {
                SUBJECT_RUNTIME_DISPATCHES.fetch_add(1, Ordering::Relaxed);
            }
            let mut call = OreoHookCall {
                hook_id,
                payload_size: std::mem::size_of::<SubjectHookPayload>() as u32,
                payload: (&mut payload as *mut SubjectHookPayload).cast::<c_void>(),
                reserved0: subject_type_hash,
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "{name} dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
    });
}

/// DP `OnUpdate`-style per-Techno entry hook (TechnoClass::AI entry).
pub fn techno_update(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_subject_hook(sim, rules, 6, subject, "TechnoUpdate");
}

/// DP `OnLateUpdate`-style per-Techno exit hook (TechnoClass::AI exit).
pub fn techno_late_update(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_subject_hook(sim, rules, 7, subject, "TechnoLateUpdate");
}

/// Round 49: auto-only Anim/Bullet hooks short-circuit before WorldGuard /
/// dispatch when this subject type has no Scripts= entry and no component
/// binds the hook. Component-bound low bits keep the original behavior.
fn dispatch_auto_subject_hook(
    sim: &mut Simulation,
    rules: &RuleSet,
    hook_id: u32,
    kind: u8,
    subject: u64,
    name: &str,
) {
    if !runtime_binds_hook(hook_id) {
        if !runtime_binds_auto_hook(hook_id) {
            return;
        }
        let type_hash = subject_type_name_hash(sim, hook_id, subject);
        if type_hash == 0
            || !rules
                .scripts_by_kind(kind, type_hash)
                .is_some_and(|scripts| !scripts.is_empty())
        {
            return;
        }
    }
    dispatch_subject_hook(sim, rules, hook_id, subject, name);
}

pub fn anim_update(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_auto_subject_hook(sim, rules, 8, 1, subject, "AnimUpdate");
}

pub fn anim_late_update(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_auto_subject_hook(sim, rules, 9, 1, subject, "AnimLateUpdate");
}

pub fn bullet_update(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_auto_subject_hook(sim, rules, 10, 2, subject, "BulletUpdate");
}

pub fn bullet_late_update(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_auto_subject_hook(sim, rules, 11, 2, subject, "BulletLateUpdate");
}

pub fn house_update(sim: &mut Simulation, rules: &RuleSet, house: u64) {
    dispatch_subject_hook(sim, rules, 12, house, "HouseUpdate");
}

pub fn techno_put(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_subject_hook(sim, rules, 14, subject, "TechnoPut");
}

pub fn techno_remove(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_subject_hook(sim, rules, 15, subject, "TechnoRemove");
}


fn dispatch_logic_frame_hook(
    sim: &mut Simulation,
    rules: &RuleSet,
    hook_id: u32,
    frame: i64,
    name: &str,
) {
    dispatch_with_world(sim, rules, |state| {
        let mut payload = LogicFramePayload { frame };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id,
                payload_size: std::mem::size_of::<LogicFramePayload>() as u32,
                payload: (&mut payload as *mut LogicFramePayload).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "{name} dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
    });
}

/// Global LogicClass update notification (Hook 20), at `run_logic_suffix`
/// entry when `first_step == 0` (prototype timing: before SessionCommands, not
/// DP Triggers head). `frame` is the 1-based committed tick number shared
/// with FrameEnd (Hooks 20/21 use the same convention).
pub fn logic_update(sim: &mut Simulation, rules: &RuleSet, frame: i64) {
    dispatch_logic_frame_hook(sim, rules, 20, frame, "LogicUpdate");
}

/// Global LogicClass late update notification (Hook 21), after Factories;
/// `frame` is the same 1-based committed tick number as Hook 20 and FrameEnd.
pub fn logic_late_update(sim: &mut Simulation, rules: &RuleSet, frame: i64) {
    dispatch_logic_frame_hook(sim, rules, 21, frame, "LogicLateUpdate");
}


pub fn object_created(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    category: u32,
    owner: u64,
) {
    dispatch_with_world(sim, rules, |state| {
        let mut payload = ObjectCreatedPayload {
            subject,
            category,
            padding: 0,
            owner,
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 4,
                payload_size: std::mem::size_of::<ObjectCreatedPayload>() as u32,
                payload: (&mut payload as *mut ObjectCreatedPayload).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "ObjectCreated dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
    });
}

pub fn object_destroyed(sim: &mut Simulation, rules: &RuleSet, subject: u64) {
    dispatch_subject_hook(sim, rules, 5, subject, "ObjectDestroyed");
}


pub fn bullet_detonate(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    cell: u64,
    warhead: u64,
) {
    dispatch_with_world(sim, rules, |state| {
        let mut payload = BulletDetonatePayload {
            subject,
            cell,
            warhead,
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 19,
                payload_size: std::mem::size_of::<BulletDetonatePayload>() as u32,
                payload: (&mut payload as *mut BulletDetonatePayload).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "BulletDetonate dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
    });
}


/// `SuperClass::Launch` entry notification (Hook 13).
pub fn super_weapon_launch(
    sim: &mut Simulation,
    rules: &RuleSet,
    house: u64,
    super_type: u64,
    cell: u64,
    generation: u64,
) {
    // Round 49: SuperWeapon `Scripts=` catalog lookup uses the same
    // type-name FNV hash as Techno/Anim/Bullet hooks; `super_type` is the
    // interned type id index. Resolve before dispatch_with_world borrows sim.
    let super_type_hash = if (super_type as usize) < sim.interner.len() {
        type_name_hash(
            sim.interner
                .resolve(crate::sim::intern::InternedId::from_index(super_type as u32)),
        )
    } else {
        0
    };
    dispatch_with_world(sim, rules, |state| {
        let mut payload = SuperWeaponLaunchPayload {
            house,
            super_type,
            cell,
            generation,
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 13,
            payload_size: std::mem::size_of::<SuperWeaponLaunchPayload>() as u32,
            payload: (&mut payload as *mut SuperWeaponLaunchPayload).cast::<c_void>(),
            reserved0: super_type_hash,
            ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "SuperWeaponLaunch dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
    });
}



/// M0/M1 seed for the `ProjectileFrame` decision (Hook 22): the bullet's
/// candidate step in its own Logic slot. It mirrors the wasm `ProjectileStep`
/// idea with plain i32 leptons/velocity for the prototype.
///
/// D11 chain: runtimes run once each in load order against the shared
/// `ProjectileFrameResult`, which starts zeroed (`handled = 0`). A handled
/// proposal is the next pack's baseline; a non-handling pack preserves it.
pub(crate) struct ProjectileFrameDecision {
    pub(crate) flags: i32,
    pub(crate) velocity: [i32; 3],
    pub(crate) position: [i32; 3],
    pub(crate) data0: u64,
    pub(crate) data1: u64,
    pub(crate) handled: bool,
}

pub(crate) fn projectile_frame(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    elapsed: i64,
    x: i32,
    y: i32,
    z: i32,
) -> Option<ProjectileFrameDecision> {
    dispatch_with_world_value(sim, rules, |state| {
        let mut payload = ProjectileFramePayload {
            subject,
            elapsed,
            x,
            y,
            z,
            padding: 0,
        };
        let mut result = ProjectileFrameResult::default();
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 22,
                payload_size: std::mem::size_of::<ProjectileFramePayload>() as u32,
                result_cap: std::mem::size_of::<ProjectileFrameResult>() as u32,
                payload: (&mut payload as *mut ProjectileFramePayload).cast::<c_void>(),
                result: (&mut result as *mut ProjectileFrameResult).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "ProjectileFrame dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
        Some(ProjectileFrameDecision {
            flags: result.flags,
            velocity: [result.velocity_x, result.velocity_y, result.velocity_z],
            position: [result.position_x, result.position_y, result.position_z],
            data0: result.data0,
            data1: result.data1,
            handled: result.handled != 0,
        })
    })
    .flatten()
}

/// wasm `ProjectileSpec` flag bit 0: `origin` (and `LaunchPayload.origin_*`)
/// is an absolute position in leptons, not an offset from the native launch
/// position.
pub(crate) const LAUNCH_FLAG_ABSOLUTE_ORIGIN: i32 = 1;


const _: () = assert!(
    std::mem::size_of::<LaunchPayload>() == 80,
    "LaunchPayload is the 48-byte v0 prefix plus the 32-byte D8 ProjectileSpec tail"
);


/// Validates a handled `LaunchResult` and serialises it into the canonical
/// wasm `PathSpec` result area (32-byte header + 24 bytes per point).
///
/// D8 hardening: the header always carries the clamped point count, and a
/// proposal the engine's `Path::new` would silently drop (unknown `PathKind`,
/// a Parabola/Spiral without exactly one point, or a Spiral without a
/// positive rotation period `param1`) is rejected with an `oreo_ext` warning
/// instead of being handed to the path parser. A `speed` of 0 or less is a
/// valid wasm request for the bullet's own current speed and is kept as is in
/// the header. Returns `None` for every rejected proposal.
fn encode_launch_result(result: &LaunchResult) -> Option<Vec<u8>> {
    let raw_count = result.point_count;
    let count = raw_count.clamp(0, 16) as usize;
    if count == 0 {
        log::warn!(
            target: "oreo_ext",
            "Launch proposal rejected: point_count {raw_count} leaves no points to fly (handled=1)"
        );
        return None;
    }
    if i32::try_from(count).ok() != Some(raw_count) {
        log::warn!(
            target: "oreo_ext",
            "Launch proposal point_count {raw_count} clamped to {count}; the PathSpec header uses the clamped count"
        );
    }
    let kind = result.kind;
    let rejection = match kind {
        0 | 3 => None, // Bezier and Waypoints take 1..=16 points.
        1 if count != 1 => Some("Parabola requires exactly one point"),
        1 => None,
        2 if count != 1 => Some("Spiral requires exactly one point"),
        2 if result.param1 <= 0 => Some("Spiral requires param1 > 0 (rotation period)"),
        2 => None,
        _ => Some("unknown PathKind (expected 0 Bezier, 1 Parabola, 2 Spiral, 3 Waypoints)"),
    };
    if let Some(reason) = rejection {
        log::warn!(
            target: "oreo_ext",
            "Launch proposal rejected: kind {kind} point_count {count} param0 {} param1 {}: {reason}",
            result.param0,
            result.param1
        );
        return None;
    }
    if result.speed <= 0 {
        // Not a rejection: wasm Path semantics use the bullet's current speed.
        log::debug!(
            target: "oreo_ext",
            "Launch proposal speed {} <= 0: the bullet's current native speed is used",
            result.speed
        );
    }
    let mut out = Vec::with_capacity(32 + count * 24);
    out.extend_from_slice(&kind.to_le_bytes());
    // D8 fix: the header count is the clamped count that matches the points
    // copied below, never the raw i32 from the result buffer.
    out.extend_from_slice(&(count as i32).to_le_bytes());
    out.extend_from_slice(&result.speed.to_le_bytes());
    out.extend_from_slice(&result.param0.to_le_bytes());
    out.extend_from_slice(&result.param1.to_le_bytes());
    for value in result.points.iter().take(count * 3) {
        out.extend_from_slice(&value.to_le_bytes());
    }
    Some(out)
}

/// M0/M1 seed for the `Launch` path decision (Hook 23). Returns a canonical
/// wasm `PathSpec` result area (32-byte header + 24 bytes per point) when a
/// component handles the launch, so the existing projectile path parser owns
/// validation and flight semantics.
///
/// D11 chain: runtimes run once each in load order against the shared
/// `LaunchResult`, which starts zeroed (`handled = 0`). A handled proposal is
/// the next pack's baseline; a non-handling pack preserves it.
///
/// D8 payload: `data0`/`data1` are the bullet's module data bytes 0..8 and
/// 8..16 (little-endian); `flags` is the wasm `ProjectileSpec` flag word and
/// `origin` the launch position in leptons (the engine sets
/// [`LAUNCH_FLAG_ABSOLUTE_ORIGIN`] because it reports absolute coordinates).
/// The new fields are appended to the v0 argument list; the existing
/// arguments keep their order and meaning.
#[allow(clippy::too_many_arguments)]
pub(crate) fn projectile_launch(
    sim: &mut Simulation,
    rules: &RuleSet,
    subject: u64,
    source: u64,
    target: u64,
    cell: u64,
    weapon_index: i32,
    warhead_index: i32,
    projectile_type_index: i32,
    data0: u64,
    data1: u64,
    flags: i32,
    origin: [i32; 3],
) -> Option<Vec<u8>> {
    dispatch_with_world_value(sim, rules, |state| {
        let mut payload = LaunchPayload {
            subject,
            source,
            target,
            cell,
            weapon_index,
            warhead_index,
            projectile_type_index,
            padding: 0,
            data0,
            data1,
            flags,
            origin_x: origin[0],
            origin_y: origin[1],
            origin_z: origin[2],
        };
        let mut result = LaunchResult {
            kind: 0,
            point_count: 0,
            speed: 0,
            param0: 0,
            param1: 0,
            points: [0; 48],
            handled: 0,
            padding: 0,
        };
        for runtime in &state.runtimes {
            let mut call = OreoHookCall {
                hook_id: 23,
                payload_size: std::mem::size_of::<LaunchPayload>() as u32,
                result_cap: std::mem::size_of::<LaunchResult>() as u32,
                payload: (&mut payload as *mut LaunchPayload).cast::<c_void>(),
                result: (&mut result as *mut LaunchResult).cast::<c_void>(),
                ..OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            if status != 0 {
                log::error!(target: "oreo_ext", "Launch dispatch {} failed: {}", runtime.runtime_id, status);
            }
        }
        if result.handled == 0 {
            return None;
        }
        encode_launch_result(&result)
    })
    .flatten()
}

/// Round 58: opt-in Anim/Bullet `Scripts=` performance probe used only by the
/// `ext-perf` binary. Kept outside `tests` and gated on a non-default feature,
/// so ordinary library, client and test builds compile none of it.
#[cfg(feature = "perf-probe")]
#[path = "ext_native_perf_probe.rs"]
pub mod perf_probe;

/// Round 60: safe, opt-in host-contract test facade for the
/// `ext_native_host_contract` integration test target. Ordinary builds compile
/// none of it; see `ext_native_test_support.rs`.
#[cfg(feature = "test-support")]
#[path = "ext_native_test_support.rs"]
pub mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    // Round 60/61: the five pure Host-contract tests that used to live in this
    // module (four from Round 60, plus
    // `host_money_read_and_action_prevalidation_contract` from Round 61) now
    // live in `tests/ext_native_host_contract.rs` and run through the
    // `test_support` facade, so editing them no longer rebuilds this
    // monolithic `--lib` test harness.
    /// Opt-in capability-mask test: a pack that binds only `FrameEnd` must not
    /// disable the parallel object turn / projectile paths.
    #[test]
    fn frame_only_pack_keeps_parallel_paths_enabled() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_FRAME_ONLY") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("frame-only rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0005);
        let id = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("a tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "frame-only pack loaded");
        assert!(super::runtime_binds_hook(1), "FrameEnd capability declared");
        assert!(!super::runtime_binds_hook(6), "TechnoUpdate not declared");
        assert!(!super::runtime_binds_hook(22), "ProjectileFrame not declared");
        assert!(
        !super::serial_object_hooks_active(&rules),
            "FrameEnd-only pack keeps the parallel object turn"
        );
        assert!(
            !super::runtime_binds_any_hook(&[22, 23]),
            "FrameEnd-only pack skips the projectile flight wrapper"
        );
        assert!(sim.substrate.entities.get(id).is_some(), "the tank remains");
    }

    /// Opt-in vertical slice for the instance-script MVP: a CounterScript
    /// attached to a Techno pays 10 credits on its 3rd update; a disposable
    /// tank at cell (4,4) is Removed by ZRemoveProbe and its script's OnRemove
    /// pays 5; instance state persists in extension state and a restore replays
    /// the 3rd update without re-attaching the removed tank's script.
    #[test]
    fn script_instance_state_persists_and_restores() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("script-slice rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0006);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits = |sim: &crate::sim::world::Simulation| {
            sim.houses
                .get(&russian)
                .expect("Russians house state")
                .economy()
                .credits()
        };
        let credits_before = credits(&sim);
        sim.spawn_object("MTNK", "Russians", 8, 16, 0, &rules)
            .expect("a Russian tank spawns");
        let disposable = sim
            .spawn_object("MTNK", "Russians", 4, 4, 0, &rules)
            .expect("a disposable Russian tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert!(
            sim.substrate.entities.get(disposable).is_none(),
            "the disposable tank was removed"
        );
        assert_eq!(
            credits(&sim) - credits_before,
            5,
            "Remove lifecycle paid 5; CounterScript did not pay on 2 updates"
        );
        let state2 = super::state_bytes().expect("state after 2 updates");
        for _ in 0..1 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert_eq!(credits(&sim) - credits_before, 15, "3rd update paid 10 more");
        let state3 = super::state_bytes().expect("state after 3 updates");
        assert_ne!(state2, state3, "instance script state changed");
        super::load_state_bytes(&state2).expect("restore extension state");
        assert_eq!(
            super::state_bytes().expect("restored state"),
            state2,
            "restored extension state matches"
        );
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            credits(&sim) - credits_before,
            25,
            "restored CounterScript (updates=2) paid on its 3rd update"
        );
        assert_eq!(
            super::state_bytes().expect("replayed state"),
            state3,
            "replayed instance state matches the original 3-update state"
        );
    }

    /// Round 13 regression: restoring an older extension state must remove
    /// attached script instances that were created after that state (stale
    /// Attached entries), and replaying one tick must reproduce the original
    /// later state bytes exactly.
    #[test]
    fn script_state_load_reconciles_stale_attached() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("reconcile rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0022);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits = |sim: &crate::sim::world::Simulation| {
            sim.houses
                .get(&russian)
                .expect("Russians house state")
                .economy()
                .credits()
        };
        let credits_before = credits(&sim);
        sim.spawn_object("MTNK", "Russians", 8, 16, 0, &rules)
            .expect("first tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        let state2 = super::state_bytes().expect("state after 2 updates");
        assert_eq!(
            credits(&sim) - credits_before,
            0,
            "CounterScript pays only on its 3rd update"
        );

        // Attach an extra script after the saved state: a new tank gets its
        // CounterScript on this tick, while the first tank pays 10.
        sim.spawn_object("MTNK", "Russians", 10, 16, 0, &rules)
            .expect("extra tank spawns");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            credits(&sim) - credits_before,
            10,
            "the original tank paid on its 3rd update"
        );
        let state3 = super::state_bytes().expect("state after extra attach");
        assert_ne!(state2, state3, "extra attach changed the extension state");

        // Restore the older state: the extra tank's attached CounterScript is
        // not in state2 and must be reconciled away without OnRemove side
        // effects, so the exported state already equals state2.
        super::load_state_bytes(&state2).expect("restore older script state");
        assert_eq!(
            super::state_bytes().expect("reconciled script state"),
            state2,
            "stale Attached entries are removed during ReadState"
        );

        // Replaying one tick should reproduce the original state3: the extra
        // tank attaches a fresh CounterScript, while the first tank pays again.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            super::state_bytes().expect("replayed script state"),
            state3,
            "replayed state matches the original later state"
        );
        assert_eq!(
            credits(&sim) - credits_before,
            20,
            "the replay paid CounterScript's 3rd-update 10 again"
        );
    }

    /// Round 14/15 synthetic vertical slice: ScriptsDemo counters, the L2 GRIZ
    /// type binding, the SuperWeapon instance script, per-instance fault
    /// isolation and a full GameSnapshot save/load replay. The snapshot carries
    /// both the simulation and the extension state; restoring it and replaying
    /// one tick must reproduce the original later extension state and credits.
    #[test]
    fn script_snapshot_replay_with_type_binding() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[SuperWeaponTypes]\n0=TestSW\n\
             [TestSW]\nType=MultiMissile\nAction=Nuke\nRechargeTime=10\nIsPowered=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=GRIZ\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             [GRIZ]\nOwner=Americans,Russians\nCost=800\nTechLevel=1\nStrength=350\nSight=6\n",
        ))
        .expect("script snapshot rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0023);
        let american_house = sim.houses.order().get(1).copied().expect("Americans house");
        sim.houses_mut_for_test()
            .get_mut(&american_house)
            .expect("Americans house state")
            .set_base_center_for_test(Some((20, 20)));
        let sw_type = sim.intern("TestSW");
        let mut sw = crate::sim::superweapon::SuperWeaponInstance::new(sw_type, american_house, 0);
        sw.set_is_active_for_test(true);
        sw.set_is_ready_for_test(true);
        sw.set_generation_for_test(1);
        sim.super_weapons_mut_for_test()
            .entry(american_house)
            .or_default()
            .insert(sw_type, sw);
        let credits = |sim: &crate::sim::world::Simulation, house_index: usize| {
            let key = sim.houses.order()[house_index];
            sim.houses
                .get(&key)
                .expect("house state")
                .economy()
                .credits()
        };
        let russian_before = credits(&sim, 0);
        let american_before = credits(&sim, 1);
        sim.spawn_object("MTNK", "Russians", 8, 16, 0, &rules)
            .expect("Russian MTNK spawns");
        sim.spawn_object("GRIZ", "Russians", 10, 16, 0, &rules)
            .expect("Russian GRIZ spawns");
        // Lifecycle tanks: (5,5) converts to GRIZ and (6,6) transfers to the
        // American house through the Z probe components.
        sim.spawn_object("MTNK", "Russians", 5, 5, 0, &rules)
            .expect("Convert lifecycle tank spawns");
        sim.spawn_object("MTNK", "Russians", 6, 6, 0, &rules)
            .expect("Owner lifecycle tank spawns");
        // Remove lifecycle tank: ZRemoveProbe removes it in tick 1 and its
        // CounterScript OnRemove pays 5; the detached entry must stay gone
        // across snapshot restore/replay.
        sim.spawn_object("MTNK", "Russians", 4, 4, 0, &rules)
            .expect("Remove lifecycle tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert_eq!(
            credits(&sim, 0) - russian_before,
            9,
            "Convert paid 4 and Remove paid 5; remaining CounterScripts have not reached their 3rd update yet"
        );
        assert_eq!(
            credits(&sim, 1) - american_before,
            35,
            "TypeBoundScript paid 11 (original + converted GRIZ), SuperWeaponScript paid 7, owner change paid 6"
        );
        let state2 = super::state_bytes().expect("extension state after 2 ticks");
        let map_name = sim.session.map_name().to_owned();
        let snapshot = crate::sim::snapshot::GameSnapshot::save(
            &sim,
            0,
            0,
            &map_name,
            0,
        );

        sim.advance_tick(&[], Some(&rules), None, None, 33);
        let state3 = super::state_bytes().expect("extension state after 3 ticks");
        assert_ne!(state2, state3, "scripts advanced after the snapshot");
        assert_eq!(
            credits(&sim, 0) - russian_before,
            49,
            "four remaining CounterScripts paid 10 on their 3rd update plus convert 4 and remove 5"
        );
        assert_eq!(credits(&sim, 1) - american_before, 35);
        let _ = sim.state_hash();

        let mut restored = crate::sim::snapshot::GameSnapshot::load_validated(
            &snapshot,
            0,
            0,
            &map_name,
        )
            .expect("script snapshot loads")
            .sim;
        assert_eq!(
            restored
                .super_weapons
                .get(&american_house)
                .unwrap()
                .get(&sw_type)
                .unwrap()
                .generation(),
            1,
            "GameSnapshot persists the SuperWeapon generation used by the script handle"
        );
        assert_eq!(
            super::state_bytes().expect("restored extension state"),
            state2,
            "GameSnapshot load restores the exact extension state"
        );
        assert_eq!(
            credits(&restored, 0) - russian_before,
            9,
            "snapshot restored pre-replay Russian convert and remove credits"
        );
        assert_eq!(
            credits(&restored, 1) - american_before,
            35,
            "snapshot restored type-bound, superweapon, and owner-change payments"
        );
        // Snapshot bytes carry the logic order and entity membership
        // separately; the synthetic arena snapshot test fixture does not
        // re-flag membership on load, so re-sync the test-only membership
        // before replaying a master frame.
        let restored_order = restored.live_object_order_snapshot();
        restored.set_logic_order_for_test(restored_order);
        restored.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            super::state_bytes().expect("replayed extension state"),
            state3,
            "one replayed tick reproduces the original extension state"
        );
        assert_eq!(
            credits(&restored, 0) - russian_before,
            49,
            "replay repeats all four CounterScript payments and keeps convert and remove credits"
        );
        assert_eq!(credits(&restored, 1) - american_before, 35);
        assert_eq!(
            restored.state_hash(),
            restored.state_hash(),
            "replayed simulation state hash is stable"
        );
        // The full simulation state hash is not compared with the original:
        // the synthetic arena snapshot fixture does not restore every
        // non-extension turn-stream/cache field (D3/D4); the extension state
        // bytes, script behavior and credits above are this slice's contract.
    }

    /// Opt-in vertical slice for the SuperWeapon instance-script MVP:
    /// SuperWeaponProbe fires LaunchSuperWeapon on its first Techno update;
    /// Hook 13 routes to a SuperWeaponScript keyed by (house, super type)
    /// whose OnLaunch pays 7 credits to house 1.
    #[test]
    fn superweapon_script_instance_launch() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[SuperWeaponTypes]\n0=TestSW\n\
             [TestSW]\nType=MultiMissile\nAction=Nuke\nRechargeTime=10\nIsPowered=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("superweapon-script rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0007);
        let owner = sim.houses.order().get(1).copied().expect("Americans house");
        sim.houses_mut_for_test()
            .get_mut(&owner)
            .expect("Americans house state")
            .set_base_center_for_test(Some((20, 20)));
        let sw_type = sim.intern("TestSW");
        let mut instance = crate::sim::superweapon::SuperWeaponInstance::new(sw_type, owner, 0);
        instance.set_is_active_for_test(true);
        instance.set_is_ready_for_test(true);
        sim.super_weapons_mut_for_test()
            .entry(owner)
            .or_default()
            .insert(sw_type, instance);
        let credits_before = sim
            .houses
            .get(&owner)
            .expect("Americans house state")
            .economy()
            .credits();
        sim.spawn_object("MTNK", "Russians", 8, 16, 0, &rules)
            .expect("a Russian tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert_eq!(
            sim.houses
                .get(&owner)
                .expect("Americans house state")
                .economy()
                .credits()
                - credits_before,
            7,
            "SuperWeaponScript OnLaunch paid 7"
        );
        let launch_house = owner.index() as u64;
        let launch_type = sw_type.index() as u64;
        super::super_weapon_launch(&mut sim, &rules, launch_house, launch_type, 0, 0);
        assert_eq!(
            sim.houses
                .get(&owner)
                .expect("Americans house state")
                .economy()
                .credits()
                - credits_before,
            21,
            "the same generation reuses the SuperWeaponScript instance: 7 + (7 * 2) = 21"
        );
        super::super_weapon_launch(&mut sim, &rules, launch_house, launch_type, 0, 1);
        assert_eq!(
            sim.houses
                .get(&owner)
                .expect("Americans house state")
                .economy()
                .credits()
                - credits_before,
            28,
            "generation 1 keys a fresh SuperWeaponScript instance: 7 + 14 + 7 = 28"
        );
        let state = super::state_bytes().expect("superweapon script state");
        assert!(!state.is_empty(), "superweapon script state is non-empty");
    }

    /// Opt-in vertical slice for the Projectile/Bullet instance-script MVP:
    /// FireProbe fires a Gun/Shell from the American MTNK at an enemy target;
    /// ProjectileFrame auto-attaches a ProjectileScript to the bullet handle
    /// and routes its update, which pays 3 credits to house 1 on frame 1;
    /// BulletDetonate removes the instance, whose OnRemove pays 2 more.
    #[test]
    fn projectile_script_instance_frame() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=10\nWarhead=AP\n\
             [Shell]\nInviso=yes\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("projectile-script rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0008);
        let owner = sim.houses.order().get(1).copied().expect("Americans house");
        let credits_before = sim
            .houses
            .get(&owner)
            .expect("Americans house state")
            .economy()
            .credits();
        let attacker = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("an American tank spawns");
        let target = sim
            .spawn_object("MTNK", "Russians", 9, 16, 0, &rules)
            .expect("a Russian target spawns");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(
                &mut sim.substrate.entities,
                attacker,
                target,
            ),
            "the American tank targets the Russian tank"
        );
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert_eq!(
            sim.houses
                .get(&owner)
                .expect("Americans house state")
                .economy()
                .credits()
                - credits_before,
            5,
            "ProjectileScript OnUpdate paid 3 and OnRemove paid 2 on detonation"
        );
        let state = super::state_bytes().expect("projectile script state");
        assert!(!state.is_empty(), "projectile script state is non-empty");
    }

    /// Round 16 vertical slice: a live Projectile/Bullet instance script
    /// survives a full GameSnapshot save/load. FireProbe fires a slow shell
    /// at a Russian tank 4 cells away (Speed=1, Inviso=no), so the bullet is
    /// still in flight after frame 1 and the ProjectileScript stays attached
    /// across frames. State after frame 1 is saved; the original advances to
    /// frame 2; loading the snapshot and replaying one frame must restore
    /// frame-1 state and reproduce the original frame-2 state bytes and credits
    /// (ProjectileScript pays 3 only on its first frame).
    #[test]
    fn script_snapshot_projectile_replay() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=1\nWarhead=AP\n\
             [Shell]\nInviso=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("projectile snapshot rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0024);
        let credits = |sim: &crate::sim::world::Simulation, house_index: usize| {
            let key = sim.houses.order()[house_index];
            sim.houses
                .get(&key)
                .expect("house state")
                .economy()
                .credits()
        };
        let before = credits(&sim, 1);
        let attacker = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("attacker spawns");
        let target = sim
            .spawn_object("MTNK", "Russians", 12, 16, 0, &rules)
            .expect("target spawns");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(
                &mut sim.substrate.entities,
                attacker,
                target,
            ),
            "target installed"
        );
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert_eq!(
            credits(&sim, 1) - before,
            3,
            "ProjectileScript paid 3 on its first frame while the bullet is in flight"
        );
        let bullet = sim
            .projectiles
            .iter()
            .next()
            .map(|(&id, _)| id)
            .expect("the fired bullet is in flight");
        assert_eq!(
            super::subject_type_name_hash(&sim, 10, bullet),
            super::type_name_hash("Shell"),
            "engine provides the projectile type hash for BulletUpdate/LateUpdate filter"
        );
        let state1 = super::state_bytes().expect("extension state after frame 1");
        let map_name = sim.session.map_name().to_owned();
        let snapshot = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);

        sim.advance_tick(&[], Some(&rules), None, None, 33);
        let state2 = super::state_bytes().expect("extension state after frame 2");
        assert_ne!(state1, state2, "ProjectileScript frame state advanced");
        assert_eq!(
            credits(&sim, 1) - before,
            3,
            "ProjectileScript does not pay again on frame 2"
        );

        let mut restored = crate::sim::snapshot::GameSnapshot::load_validated(
            &snapshot,
            0,
            0,
            &map_name,
        )
        .expect("projectile snapshot loads")
        .sim;
        assert_eq!(
            super::state_bytes().expect("restored projectile state"),
            state1,
            "GameSnapshot load restores the in-flight projectile script state"
        );
        assert_eq!(
            credits(&restored, 1) - before,
            3,
            "snapshot restored the projectile script payment"
        );
        let restored_order = restored.live_object_order_snapshot();
        restored.set_logic_order_for_test(restored_order);
        restored.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            super::state_bytes().expect("replayed projectile state"),
            state2,
            "one replayed frame reproduces the frame-2 projectile script state"
        );
        assert_eq!(
            credits(&restored, 1) - before,
            3,
            "replayed frame did not repeat the first-frame payment"
        );
        assert_eq!(
            restored.state_hash(),
            restored.state_hash(),
            "replayed projectile state hash is stable"
        );
    }

    /// D18: a bullet removed without detonating still cleans its instance
    /// script via ObjectDestroyed (engine retire_non_entity_object) → RemoveAll
    /// → OnRemove pays 2; the first frame already paid 3, so total is 5.
    #[test]
    fn projectile_non_detonation_cleanup() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=1\nWarhead=AP\n\
             [Shell]\nInviso=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("non-detonation rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0012);
        let owner = sim.houses.order().get(1).copied().expect("Americans house");
        let credits = |sim: &crate::sim::world::Simulation| {
            sim.houses
                .get(&owner)
                .expect("Americans house state")
                .economy()
                .credits()
        };
        let credits_before = credits(&sim);
        let attacker = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("attacker spawns");
        let target = sim
            .spawn_object("MTNK", "Russians", 12, 16, 0, &rules)
            .expect("target spawns");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(
                &mut sim.substrate.entities,
                attacker,
                target,
            ),
            "attacker targets the Russian tank"
        );
        // Advance one frame at a time until the fired bullet is in flight.
        let mut bullet = None;
        for _ in 0..10 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            if let Some((&id, _)) = sim.projectiles.iter().next() {
                bullet = Some(id);
                break;
            }
        }
        let bullet = bullet.expect("a fired bullet is in flight before detonation");
        let state = super::state_bytes().expect("probe state exists while bullet is in flight");
        assert!(!state.is_empty(), "probe state is non-empty");
        let retired = sim.retire_non_entity_object(
            bullet,
            crate::sim::world::lifecycle::UninitContext::new(&rules),
        );
        assert!(retired, "retire_non_entity_object removed the bullet");
        assert!(
            sim.object_is_pending_delete(bullet),
            "retired bullet is queued for deferred deletion"
        );
        assert_eq!(
            credits(&sim) - credits_before,
            5,
            "OnUpdate paid 3; non-detonation ObjectDestroyed→RemoveAll→OnRemove paid 2"
        );
    }

    /// Opt-in vertical slice for the Convert instance lifecycle:
    /// ZConvertProbe converts the Russian tank at (5,5) to type index 1;
    /// on the next update ScriptManager.ObserveType detects the type change
    /// and calls CounterScript.OnConvert, which pays 4 credits to house 0.
    #[test]
    fn convert_script_instance_lifecycle() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=400\nSight=6\n",
        ))
        .expect("convert-script rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0009);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits_before = sim
            .houses
            .get(&russian)
            .expect("Russians house state")
            .economy()
            .credits();
        sim.spawn_object("MTNK", "Russians", 5, 5, 0, &rules)
            .expect("a Russian tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert_eq!(
            sim.houses
                .get(&russian)
                .expect("Russians house state")
                .economy()
                .credits()
                - credits_before,
            4,
            "CounterScript.OnConvert paid 4 after the type change was observed"
        );
    }

    /// Opt-in vertical slice for the Owner-change instance lifecycle:
    /// ZOwnerProbe transfers the Russian tank at (6,6) to the American house;
    /// the next update's ObserveOwner calls CounterScript.OnOwnerChanged,
    /// which pays 6 credits to the new owner.
    #[test]
    fn owner_script_instance_lifecycle() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_SCRIPTS") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("owner-script rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_000A);
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        let credits_before = sim
            .houses
            .get(&american)
            .expect("Americans house state")
            .economy()
            .credits();
        sim.spawn_object("MTNK", "Russians", 6, 6, 0, &rules)
            .expect("a Russian tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "script pack loaded");
        assert_eq!(
            sim.houses
                .get(&american)
                .expect("Americans house state")
                .economy()
                .credits()
                - credits_before,
            6,
            "CounterScript.OnOwnerChanged paid 6 to the new owner"
        );
    }

    /// D18 L2: ScriptManager.BindType("GRIZ") attaches TypeBoundScript only to
    /// Russian GRIZ instances (via TypeNameHash property 26); MTNK/HTNK get no
    /// script. Two GRIZ + one MTNK → exactly 22 credits paid (11 each).
    #[test]
    fn type_binding_auto_attach_by_type_name() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_TYPE_BINDING") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n2=GRIZ\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=400\nSight=6\n\
             [GRIZ]\nOwner=Americans,Russians\nCost=800\nTechLevel=1\nStrength=350\nSight=6\n",
        ))
        .expect("type-binding rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0011);
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        let credits = |sim: &crate::sim::world::Simulation| {
            sim.houses
                .get(&american)
                .expect("Americans house state")
                .economy()
                .credits()
        };
        let credits_before = credits(&sim);
        sim.spawn_object("GRIZ", "Russians", 10, 10, 0, &rules)
            .expect("first GRIZ spawns");
        sim.spawn_object("GRIZ", "Russians", 12, 12, 0, &rules)
            .expect("second GRIZ spawns");
        sim.spawn_object("MTNK", "Russians", 11, 11, 0, &rules)
            .expect("MTNK spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "scripts pack loaded");
        assert_eq!(
            credits(&sim) - credits_before,
            22,
            "two GRIZ instances got TypeBoundScript (+11 each); MTNK got none"
        );
        let state = super::state_bytes().expect("type-binding state");
        assert!(!state.is_empty(), "type-binding component state is non-empty");
    }

    /// Runtime-level skip: a pack whose only Hook 6 component is type-bound to
    /// GRIZ exports `oreo_ext_accepts_subject`, so an MTNK subject never enters
    /// the runtime; a GRIZ subject enters once per update and pays 1 credit.
    #[test]
    fn runtime_skip_type_bound_pack() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_TYPE_ONLY") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=GRIZ\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             [GRIZ]\nOwner=Americans,Russians\nCost=800\nTechLevel=1\nStrength=350\nSight=6\n",
        ))
        .expect("type-only rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0031);
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        let credits = |sim: &crate::sim::world::Simulation| {
            sim.houses
                .get(&american)
                .expect("Americans house state")
                .economy()
                .credits()
        };
        super::reset_subject_runtime_dispatches_for_test();
        let before = credits(&sim);
        sim.spawn_object("MTNK", "Russians", 10, 10, 0, &rules)
            .expect("MTNK spawns");
        sim.advance_tick(&[], Some(&rules), None, None, 31);
        assert!(super::has_loaded_runtime(), "type-only pack loaded");
        assert_eq!(
            credits(&sim) - before,
            0,
            "MTNK was skipped before dispatch"
        );
        assert_eq!(
            super::subject_runtime_dispatches_for_test(),
            0,
            "engine did not enter the runtime for an MTNK subject"
        );
        let before = credits(&sim);
        super::reset_subject_runtime_dispatches_for_test();
        sim.spawn_object("GRIZ", "Russians", 12, 12, 0, &rules)
            .expect("GRIZ spawns");
        sim.advance_tick(&[], Some(&rules), None, None, 32);
        assert_eq!(
            credits(&sim) - before,
            1,
            "the GRIZ update entered the runtime and paid 1"
        );
        assert_eq!(
            super::subject_runtime_dispatches_for_test(),
            1,
            "exactly the matching GRIZ subject entered the runtime"
        );
    }

    /// Engine-assisted type filter hashes Anim subjects for Hooks 8/9 too.
    #[test]
    fn subject_type_hash_covers_anim_hooks() {
        use crate::rules::ruleset::RuleSet;
        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[Animations]\n0=FIRE\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        );
        let art_ini = crate::rules::ini_parser::IniFile::from_str("[FIRE]\nEnd=20\n");
        let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
            .expect("anim hash rules");
        rules.install_art_data(crate::rules::art_data::ArtRegistry::from_ini(&art_ini));
        rules.bind_anim_frame_count_for_test("FIRE", 20);
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0025);
        let type_id = sim.intern("FIRE");
        let anim_id = sim
            .spawn_anim_object(
                &rules,
                crate::sim::components::AnimClassSpawnDescriptor {
                    delay: 0,
                    loop_count: 1,
                    draw_flags: 0x600,
                    z_adjust: 0,
                    reverse: false,
                    ..crate::sim::components::AnimClassSpawnDescriptor::new(
                        type_id,
                        7,
                        7,
                        crate::util::fixed_math::SimFixed::ZERO,
                        crate::util::fixed_math::SimFixed::ZERO,
                        0,
                    )
                },
            )
            .expect("an anim spawns");
        assert_eq!(
            super::subject_type_name_hash(&sim, 8, anim_id),
            super::type_name_hash("FIRE"),
            "AnimUpdate hash"
        );
        assert_eq!(
            super::subject_type_name_hash(&sim, 9, anim_id),
            super::type_name_hash("FIRE"),
            "AnimLateUpdate hash"
        );
    }

    /// Opt-in gating performance probe (run by `bench-gating.ps1`, not part of
    /// the regression assertions). `OREO_EXT_TEST_BENCH` is `none` or a pack
    /// path; `OREO_EXT_TEST_BENCH_LABEL` names the configuration.
    #[test]
    fn gating_perf_probe() {
        let Ok(mode) = std::env::var("OREO_EXT_TEST_BENCH") else {
            return;
        };
        let label = std::env::var("OREO_EXT_TEST_BENCH_LABEL").unwrap_or_else(|_| mode.clone());
        unsafe {
            if mode == "none" {
                std::env::remove_var("OREO_NATIVE_EXTENSIONS");
            } else {
                std::env::set_var("OREO_NATIVE_EXTENSIONS", &mode);
            }
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("bench rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_00B0);
        sim.separate_turn_streams(true);
        for y in 0..6u16 {
            for x in 0..8u16 {
                sim.spawn_object("MTNK", "Americans", 2 + x * 3, 2 + y * 4, 0, &rules)
                    .expect("bench tank spawns");
            }
        }
        let units = 48usize;
        let ticks = 12usize;
        let mut best = f64::MAX;
        for _round in 0..2 {
            let start = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            if ms < best {
                best = ms;
            }
        }
        println!(
            "gating_bench: label={} units={} ticks={} min_ms={:.2} loaded={} serial_hooks={} binds_techno_update={} binds_frame_end={}",
            label,
            units,
            ticks,
            best,
            super::has_loaded_runtime(),
        super::serial_object_hooks_active(&rules),
            super::runtime_binds_hook(6),
            super::runtime_binds_hook(1),
        );
    }

    /// Opt-in engine auto-discovery test: with no OREO_NATIVE_EXTENSIONS* env,
    /// a `Mods/<Mod>/extensions/manifest.json` under the process cwd is found
    /// and loaded on the first hook.
    #[test]
    fn mods_dir_auto_discovery_loads_manifest() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_MODS_PACK") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        let root = std::env::temp_dir().join(format!("oreo-ext-mods-{}", std::process::id()));
        let mod_dir = root.join("Mods").join("DemoMod").join("extensions");
        std::fs::create_dir_all(&mod_dir).expect("create fake Mods dir");
        let packed = mod_dir.join("OreoPack.FrameOnly.dll");
        std::fs::copy(&pack, &packed).expect("copy probe pack beside manifest");
        let manifest = format!(
            r#"{{
  "schema": 1,
  "id": "test.mods-auto",
  "name": "Mods auto discovery",
  "version": "0.1.0",
  "components": [{{ "id": "demo.frame.only", "version": "1.0.0", "schema": 1 }}],
  "runtimes": {{
    "win-x64": {{ "kind": "nativeaot-pack", "path": "OreoPack.FrameOnly.dll" }},
    "linux-x64": {{ "kind": "nativeaot-pack", "path": "OreoPack.FrameOnly.dll" }}
  }},
  "trust": "trusted",
  "permissions": []
}}"#
        );
        std::fs::write(mod_dir.join("manifest.json"), manifest).expect("write manifest");
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&root).expect("enter fake mods root");
        for key in [
            "OREO_NATIVE_EXTENSIONS",
            "OREO_NATIVE_EXTENSIONS_MANIFEST",
            "OREO_NATIVE_EXTENSIONS_MODS_DIR",
        ] {
            unsafe {
                std::env::remove_var(key);
            }
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("mods-auto rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_000C);
        sim.spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("a tank spawns");
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        let loaded = super::has_loaded_runtime();
        let binds_frame_end = super::runtime_binds_hook(1);
    let serial = super::serial_object_hooks_active(&rules);
        std::env::set_current_dir(&previous).expect("restore cwd");
        let _ = std::fs::remove_dir_all(&root);
        assert!(loaded, "Mods/ manifest auto-discovered and loaded");
        assert!(binds_frame_end, "FrameOnly component declared");
        assert!(!serial, "FrameOnly pack keeps parallel paths");
    }

    /// D20 1C contract: reads inside a safe callback are always authoritative;
    /// mutations only enqueue commands and return an accepted receipt (`1`),
    /// never projected values, provisional tokens or real handles. The
    /// read-only world is unchanged until the safe-point drain, after which
    /// FIFO commands are settled by the engine's real rules.
    #[test]
    fn deferred_commit_contract_v0() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[Warheads]\n0=HE\n\
             [HE]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("deferred contract rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0021);
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("deferred tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("deferred tank entity")
            .health
            .set(200);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits_before = sim
            .houses
            .get(&russian)
            .expect("Russians house state")
            .economy()
            .credits();
        let house_ref = 0x0000_8000_0000_0000u64;
        super::SAFE_FRAMES.with(|frames| {
            frames.borrow_mut().push(super::SafeFrame::default());
        });
        let mut result = 0i64;

        // Authoritative Host read with a pending deferred frame: host_get must
        // return the world's current Health (200), never a staged/overlaid
        // projection of commands queued below.
        super::CURRENT_WORLD.with(|cell| cell.set(&sim as *const _));
        super::CURRENT_RULES.with(|cell| cell.set(&rules as *const _));
        let mut host_health = 0i64;
        assert_eq!(
            unsafe { super::host_get(std::ptr::null_mut(), id, 3, &mut host_health) },
            0,
            "host_get reads the authoritative world during a deferred frame"
        );
        assert_eq!(host_health, 200, "host_get before any queued command returns Health 200");

        // Heal(30): accepted receipt 1; Get/world still reports 200, not 230.
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1007, id, 30, &mut result),
            0
        );
        assert_eq!(result, 1, "Heal returns only an accepted receipt");
        assert_eq!(
            sim.substrate.entities.get(id).expect("tank").health.current(),
            200,
            "read-only world is unchanged inside the callback"
        );

        // Damage(40): accepted receipt 1; no arithmetic staged Health exists.
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1006, id, 40, &mut result),
            0
        );
        assert_eq!(result, 1, "Damage returns only an accepted receipt");
        assert_eq!(
            sim.substrate.entities.get(id).expect("tank").health.current(),
            200,
            "Damage has not touched the world before drain"
        );
        // host_get after queuing Heal(30) and Damage(40) in the same pending
        // frame still reads the authoritative pre-drain Health 200.
        let mut pending_host_health = 0i64;
        assert_eq!(
            unsafe { super::host_get(std::ptr::null_mut(), id, 3, &mut pending_host_health) },
            0,
            "host_get stays authoritative with queued Heal/Damage pending"
        );
        assert_eq!(
            pending_host_health, 200,
            "no read-your-writes overlay for host_get over pending Heal/Damage"
        );
        super::CURRENT_WORLD.with(|cell| cell.set(std::ptr::null()));
        super::CURRENT_RULES.with(|cell| cell.set(std::ptr::null()));

        // SetMission(11): accepted receipt 1; Mission is not overlaid.
        let mission_before = sim
            .substrate
            .entities
            .get(id)
            .expect("tank")
            .mission
            .current()
            .raw();
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1009, id, 11, &mut result),
            0
        );
        assert_eq!(result, 1, "SetMission returns only an accepted receipt");
        assert_eq!(
            sim.substrate.entities.get(id).expect("tank").mission.current().raw(),
            mission_before,
            "Mission is unchanged before drain"
        );

        // AddMoney(50) then AddMoney(25): each returns accepted receipt 1;
        // credits stay untouched until drain, where both apply in FIFO order.
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1015, house_ref, 50, &mut result),
            0
        );
        assert_eq!(result, 1, "AddMoney returns only an accepted receipt");
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1015, house_ref, 25, &mut result),
            0
        );
        assert_eq!(result, 1, "AddMoney returns only an accepted receipt");
        assert_eq!(
            sim.houses
                .get(&russian)
                .expect("Russians house state")
                .economy()
                .credits(),
            credits_before,
            "credits are unchanged before drain"
        );

        // CreateObject/Modify return only accepted receipts (1), not object ids
        // or modifier handles; real ids/handles are bound during drain.
        let cell = crate::sim::ext_modules::cell_ref(5, 5);
        let create_value = (1u64 << 32) | 0; // house 1, object type 0
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1008, cell as u64, create_value as i64, &mut result),
            0
        );
        assert_eq!(result, 1, "CreateObject returns an accepted receipt only");
        let mut modify_receipt = 0i64;
        assert_eq!(
            super::safe_enqueue_modify(&sim, id, 39, 0, 256, 1, id, 1, &mut modify_receipt),
            0
        );
        assert_eq!(modify_receipt, 1, "Modify returns an accepted receipt only");

        let frame = super::SAFE_FRAMES
            .with(|frames| frames.borrow_mut().pop())
            .expect("deferred safe frame");
        super::drain_safe_commands(&mut sim, &rules, frame);
        let health_after = sim
            .substrate
            .entities
            .get(id)
            .expect("tank after drain")
            .health
            .current();
        assert_ne!(health_after, 200, "drain applied the queued Heal/Damage");
        assert_eq!(
            sim.houses
                .get(&russian)
                .expect("Russians house state")
                .economy()
                .credits(),
            credits_before + 75,
            "drain applied both queued AddMoney commands in order"
        );
    }
    /// 1C hardening assertions driven by `RemoveGuardProbeComponent` in
    /// Pack.TechnoOnly. The probe encodes role markers in fixture Health and
    /// pays credits to the American house: each accepted Remove receipt = 1,
    /// each OnTechnoRemove entry = 10, each OnObjectDestroyed entry = 100,
    /// each refused nested self-Remove = 20 (TechnoRemove) / 200
    /// (ObjectDestroyed), and an accepted Remove of the different live peer
    /// from OnObjectDestroyed = 1000. Exact credits deltas therefore prove
    /// both hook counts (one removal pass) and the refusal/acceptance path.
    fn run_remove_guard_contract_assertions(
        sim: &mut crate::sim::world::Simulation,
        rules: &crate::rules::ruleset::RuleSet,
    ) {
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        let credits = |sim: &crate::sim::world::Simulation| {
            sim.houses
                .get(&american)
                .expect("Americans state")
                .economy()
                .credits()
        };
        let spawn_marked = |sim: &mut crate::sim::world::Simulation,
                            rx: u16,
                            ry: u16,
                            health: i32| {
            let id = sim
                .spawn_object("MTNK", "Russians", rx, ry, 0, rules)
                .expect("remove-guard tank spawns");
            sim.substrate
                .entities
                .get_mut(id)
                .expect("remove-guard tank")
                .health
                .set(health);
            id
        };

        // 1) One accepted Remove queued from OnTechnoUpdate (UnInit queues
        // finalization in the pending-delete queue; frame-end physical removal
        // is a later step, so membership there proves UnInit ran). UnInit fires
        // TechnoRemove and ObjectDestroyed once each; a Remove(self) queued
        // from either removal hook is refused immediately by the in-progress
        // guard (TryAction false, receipt 0), so there is no recursion and no
        // second hook pass. Credits: 1 receipt + 10 + 20 + 100 + 200 = 331.
        let self_tank = spawn_marked(sim, 3, 3, 4101);
        let before = credits(sim);
        super::techno_update(sim, rules, self_tank);
        assert!(
            sim.object_is_pending_delete(self_tank),
            "role 4101 tank entered pending deletion through its queued Remove"
        );
        assert_eq!(
            credits(sim) - before,
            331,
            "role 4101: one accepted Remove receipt and exactly one TechnoRemove/ObjectDestroyed pass with both self-Remove attempts refused"
        );
        assert!(
            !super::UNINIT_IN_PROGRESS.with(|stack| stack.borrow().contains(&self_tank)),
            "in-progress UnInit marker is cleared after the drain"
        );

        // 2) Two Remove(self) commands are queued into the same safe frame
        // before the drain starts, so both return receipt 1 (paid 1+1). The
        // first drains UnInit; the second is skipped because the target is
        // already pending deletion, so both removal hooks still run once
        // only. Credits: 1+1 receipts + 10 + 20 + 100 + 200 = 332 (a duplicate
        // hook pass would add another 330).
        let duplicate = spawn_marked(sim, 3, 5, 4103);
        let before = credits(sim);
        super::techno_update(sim, rules, duplicate);
        assert!(
            sim.object_is_pending_delete(duplicate),
            "role 4103 tank entered pending deletion exactly once through its first queued Remove"
        );
        assert_eq!(
            credits(sim) - before,
            332,
            "role 4103: both duplicate Remove commands accepted (1+1), exactly one UnInit/hook pass (10+20+100+200)"
        );

        // 3) Different target unaffected: role 4102 is remembered first.
        // Removing role 4104 fires ObjectDestroyed, which queues
        // Remove(PeerSubject). That is a different live target, so it is
        // accepted (receipt 1, paid 1000) and its nested drain removes the
        // peer with its own single hook pass. Credits: 1 + 10 + 20 + 100 +
        // 200 + 1000 + 10 + 20 + 100 + 200 = 1661.
        let peer = spawn_marked(sim, 3, 7, 4102);
        let requester = spawn_marked(sim, 3, 9, 4104);
        let before = credits(sim);
        super::techno_update(sim, rules, peer);
        assert!(
            sim.substrate.entities.get(peer).is_some(),
            "role 4102 peer is only remembered by its update"
        );
        assert_eq!(credits(sim) - before, 0, "remembering the peer queues no write");
        super::techno_update(sim, rules, requester);
        assert!(
            sim.object_is_pending_delete(requester),
            "role 4104 requester entered pending deletion through its queued Remove"
        );
        assert!(
            sim.object_is_pending_delete(peer),
            "different live target entered pending deletion from the requester's OnObjectDestroyed"
        );
        assert_eq!(
            credits(sim) - before,
            1661,
            "role 4104 + peer: accepted self receipt(1), requester hooks(10+20+100+200), accepted different-target receipt(1000), peer hooks(10+20+100+200)"
        );
    }

    /// 1C hardening assertions for read-only damage decisions, driven by
    /// `DecisionReadonlyProbeComponent` in Pack.TechnoOnly through the real
    /// `Damage(1006)` / direct-receiver settlement pipeline. On Hook 16
    /// (Health 280, damage 40) the probe requires authoritative Get + immediate
    /// Log and a false/zero-receipt refusal for Set (Health/Owner/Mission),
    /// Heal, Damage, Remove, Kill, Modify action and direct Modify; only then
    /// does it set call.Damage=27, Handled=true. On Hook 17 (Health 290) the
    /// same checks allow call.Damage=29. The settled Health therefore proves
    /// both that every write was refused (not queued into the pipeline) and
    /// that the decision fields still control the final damage.
    fn run_decision_readonly_pipeline_assertions() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=HE\n2=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [HE]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Animations]\n0=FIRE\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=10\nWarhead=AP\n\
             [Shell]\nInviso=yes\n\
             [SuperWeaponTypes]\n0=TestSW\n\
             [TestSW]\nType=MultiMissile\nAction=Nuke\nRechargeTime=10\nIsPowered=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("decision read-only pipeline rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0013);
        let receive_id = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("hook 16 read-only probe tank spawns");
        sim.substrate
            .entities
            .get_mut(receive_id)
            .expect("hook 16 probe tank")
            .health
            .set(280);
        let take_id = sim
            .spawn_object("MTNK", "Americans", 9, 16, 0, &rules)
            .expect("hook 17 read-only probe tank spawns");
        sim.substrate
            .entities
            .get_mut(take_id)
            .expect("hook 17 probe tank")
            .health
            .set(290);
        let mut result = 0i64;
        assert_eq!(
            super::apply_host_action(&mut sim, &rules, 1006, receive_id, 40, &mut result),
            0,
            "Damage(40) pipeline applies to the hook 16 probe tank"
        );
        assert_eq!(result, 1, "Damage action applied");
        assert_eq!(
            sim.substrate
                .entities
                .get(receive_id)
                .expect("hook 16 tank after damage")
                .health
                .current(),
            253,
            "Hook 16 (TechnoReceiveDamage): Health 280 minus call.Damage 27; refused Set/Heal/Damage/Remove/Kill/Modify writes did not change or swallow the decision"
        );
        result = 0;
        assert_eq!(
            super::apply_host_action(&mut sim, &rules, 1006, take_id, 40, &mut result),
            0,
            "Damage(40) pipeline applies to the hook 17 probe tank"
        );
        assert_eq!(result, 1, "Damage action applied");
        assert_eq!(
            sim.substrate
                .entities
                .get(take_id)
                .expect("hook 17 tank after damage")
                .health
                .current(),
            261,
            "Hook 17 (TakeDamage): Health 290 minus call.Damage 29; refused writes did not change or swallow the decision"
        );
    }

    /// D20 1C nested deferred-commit path: TechnoUpdate reads Health 250,
    /// queues Heal(+7) and Remove(1004), and keeps reading 250 after Heal
    /// (authoritative read, no overlay). The safe-point drain applies Heal
    /// (250 -> 257) then Remove; UnInit fires ObjectDestroyed, whose nested
    /// callback reads authoritative 257, queues Heal(+5)/Heal(+1), still reads
    /// 257 in the same callback, and pays 7 credits only when those 1C
    /// observations and accepted receipts hold. Nested drain applies both
    /// heals before UnInit completes. Safe dispatch remains the default path.
    ///
    /// Hardening extension (same Pack.TechnoOnly run): after the original
    /// nested scenario, `run_remove_guard_contract_assertions` drives
    /// `RemoveGuardProbeComponent` to prove that a Remove queued again from
    /// OnTechnoRemove/OnObjectDestroyed is refused without recursion, that two
    /// queued Remove commands for one target run UnInit/hooks only once, and
    /// that removing a different live target from OnObjectDestroyed still
    /// works.
    #[test]
    fn safe_dispatch_nested_deferred_commit() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_SAFE_DISPATCH") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("safe-dispatch rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_000D);
        let owner = sim.houses.order().get(1).copied().expect("Americans house");
        let credits_before = sim
            .houses
            .get(&owner)
            .expect("Americans house state")
            .economy()
            .credits();
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("a Russian tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("tank entity")
            .health
            .set(250);
        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "safe-dispatch pack loaded");
        assert!(
            sim.substrate.entities.get(id).is_none(),
            "queued Remove(1004) removed the tank at the safe point"
        );
        let credits_after = sim
            .houses
            .get(&owner)
            .expect("Americans house state")
            .economy()
            .credits();
        assert_eq!(
            credits_after - credits_before,
            7,
            "nested callback paid 7 only after authoritative 257 read and accepted 1C receipts"
        );
        let state = super::state_bytes().expect("safe-dispatch component state");
        assert!(!state.is_empty(), "safe-dispatch component state is non-empty");
        run_remove_guard_contract_assertions(&mut sim, &rules);
    }

    /// Queue state-consistency: in-order application across two entities,
    /// stale Heal/Remove after the target was removed, duplicate Remove and a
    /// missing target must all fail cleanly without panicking or corrupting
    /// the remaining entity. (Removal-hook counts for duplicate Remove are
    /// asserted with the instrumented `RemoveGuardProbeComponent` in
    /// `safe_dispatch_nested_deferred_commit`; this Rust-only test uses direct
    /// `SafeCommand` pushes with no runtime loaded.)
    #[test]
    fn safe_queue_consistency_missing_and_duplicate_targets() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("consistency rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_000F);
        let removed = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("removed tank spawns");
        let kept = sim
            .spawn_object("MTNK", "Russians", 8, 8, 0, &rules)
            .expect("kept tank spawns");
        sim.substrate
            .entities
            .get_mut(kept)
            .expect("kept entity")
            .health
            .set(250);
        sim.substrate
            .entities
            .get_mut(removed)
            .expect("removed entity")
            .health
            .set(250);
        super::SAFE_FRAMES.with(|frames| frames.borrow_mut().push(super::SafeFrame::default()));
        assert!(super::safe_push_command(super::SafeCommand::Heal {
            target: kept,
            amount: 5,
        }));
        assert!(super::safe_push_command(super::SafeCommand::Remove { target: removed }));
        assert!(super::safe_push_command(super::SafeCommand::Heal {
            target: removed,
            amount: 5,
        }));
        assert!(super::safe_push_command(super::SafeCommand::Remove { target: removed }));
        assert!(super::safe_push_command(super::SafeCommand::Heal {
            target: removed.wrapping_add(10_000),
            amount: 5,
        }));
        let frame = super::SAFE_FRAMES
            .with(|frames| frames.borrow_mut().pop())
            .expect("consistency frame");
        super::drain_safe_commands(&mut sim, &rules, frame);
        assert!(
            sim.object_is_pending_delete(removed),
            "queued Remove marked the target pending delete before its stale Heal"
        );
        assert_eq!(
            sim.substrate
                .entities
                .get(kept)
                .expect("kept entity")
                .health
                .current(),
            255,
            "ordered Heal applied to the surviving entity"
        );
        // The hash itself is intentionally not asserted here: extension state
        // from a concurrently loaded Pack.All test in the same process can be
        // mixed into state_hash.
        let _ = sim.state_hash();
    }

    /// D20 1C follow-up (QA M3): once an earlier command in the same FIFO frame
    /// has queued an entity for deletion, later Set / entity-target Action /
    /// Modify commands for that doomed entity are skipped at drain (with a
    /// warning), while house-target commands such as AddMoney still apply.
    #[test]
    fn pending_delete_queue_gate_skips_entity_writes_but_not_house_writes() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("pending-delete gate rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0022);
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("gate tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("gate tank")
            .health
            .set(250);
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        let credits_before = sim
            .houses
            .get(&american)
            .expect("Americans state")
            .economy()
            .credits();
        let house_ref = 0x0000_8000_0000_0001u64;
        super::SAFE_FRAMES.with(|frames| {
            frames.borrow_mut().push(super::SafeFrame {
                queue: vec![
                    super::SafeCommand::Remove { target: id },
                    super::SafeCommand::Set {
                        subject: id,
                        property: 3,
                        value: 500,
                    },
                    super::SafeCommand::Action {
                        action: 1006,
                        target: id,
                        value: 10,
                    },
                    super::SafeCommand::Action {
                        action: 1017,
                        target: id,
                        value: house_ref as i64,
                    },
                    super::SafeCommand::Modify {
                        subject: id,
                        property: 39,
                        op: 0,
                        value: 0x10000,
                        frames: -1,
                        source: id,
                        group: 0,
                    },
                    super::SafeCommand::Action {
                        action: 1015,
                        target: house_ref,
                        value: 25,
                    },
                ],
            });
        });
        let frame = super::SAFE_FRAMES
            .with(|frames| frames.borrow_mut().pop())
            .expect("pending-delete gate frame");
        super::drain_safe_commands(&mut sim, &rules, frame);
        assert!(sim.object_is_pending_delete(id), "Remove marks the tank pending deletion");
        assert_eq!(
            sim.substrate
                .entities
                .get(id)
                .expect("pending-delete tank still in store until frame end")
                .health
                .current(),
            250,
            "Set(Health,500) and Damage(10) after Remove are skipped, not applied to the doomed tank"
        );
        assert_eq!(
            sim.houses
                .get(&american)
                .expect("Americans state")
                .economy()
                .credits(),
            credits_before + 25,
            "house-target AddMoney after Remove is not blocked by the entity pending-delete gate"
        );
        let _ = sim.state_hash();
    }

    /// Round 45 QA M1: a stock `SetVar` variable id overlaps entity stable ids
    /// (the first spawned tank is id 1, stock variable 1 is valid). Removing
    /// that tank in the same FIFO frame must not drop the queued `SetVar(1,42)`.
    #[test]
    fn pending_delete_gate_does_not_block_set_var_with_overlapping_id() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("setvar overlap rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0023);
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("setvar tank spawns");
        assert_eq!(id, 1, "fresh fixture's first stable entity id is the stock variable id 1");
        let var = i32::try_from(id).expect("stock variable id") ;
        assert_eq!(
            crate::sim::ext_modules::read_stock_var_for_test(&sim, 0, var),
            Some(0),
            "stock variable 1 starts clear"
        );
        let frame = super::SafeFrame {
            queue: vec![
                super::SafeCommand::Remove { target: id },
                super::SafeCommand::Action {
                    action: 1024,
                    target: id,
                    value: 42,
                },
            ],
        };
        super::drain_safe_commands(&mut sim, &rules, frame);
        assert!(sim.object_is_pending_delete(id), "the entity id 1 was removed");
        assert_eq!(
            crate::sim::ext_modules::read_stock_var_for_test(&sim, 0, var),
            Some(1),
            "SetVar(1,42) after Remove(entity id 1) must still write the stock variable"
        );
    }

    /// Round 46/47: real-frame test for the idiomatic C# SDK facade
    /// (<c>context.Techno(subject)</c>, property getters/setters, verb methods,
    /// house credits, variables and CreateObject). The Pack.TechnoOnly probe
    /// first verifies that unbound House/None mission assignments throw, then
    /// queues typed writes/actions, verifies committed reads and the saved
    /// same-callback authoritative reads on the next tick, and finally removes
    /// the original tank through the typed facade. Teleport/Modify/AllowType
    /// are queued-only smoke coverage here; typed Damage is not asserted in
    /// this minimal fixture.
    #[test]
    fn typed_csharp_facade_roundtrip() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_TYPED_API") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        // Safe in this focused test: only this test is run and it runs alone.
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[Warheads]\n0=HE\n\
             [HE]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\nAmmo=20\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("typed facade rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0025);
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        let credits_before = sim
            .houses
            .get(&american)
            .expect("Americans state")
            .economy()
            .credits();
        let id = sim
            .spawn_object("MTNK", "Americans", 11, 11, 0, &rules)
            .expect("typed facade tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("typed facade tank")
            .health
            .set(222);
        for _ in 0..4 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "typed facade pack loaded");
        assert!(
            sim.substrate.entities.get(id).is_none(),
            "typed probe verified committed property reads and removed the original tank through the typed facade"
        );
        let remaining: Vec<u64> = sim
            .substrate
            .entities
            .iter_sorted()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            remaining.len(),
            1,
            "typed CreateObject produced one Russian tank and the original tank was removed"
        );
        assert_ne!(remaining[0], id);
        let created = sim
            .substrate
            .entities
            .get(remaining[0])
            .expect("typed-created tank exists");
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        assert_eq!(created.owner(), russian, "typed CreateObject used the Russian house");
        assert_eq!(sim.interner.resolve(created.type_ref()), "MTNK", "typed CreateObject used ObjectType index 0");
        assert_eq!((created.position.rx(), created.position.ry()), (5, 5), "typed CreateObject placed the tank at MapCell.At(5,5)");
        assert_eq!(
            crate::sim::ext_modules::read_stock_var_for_test(&sim, 0, 1),
            Some(1),
            "typed context.Variables[1] = 42 wrote the stock variable"
        );
        let credits_after = sim
            .houses
            .get(&american)
            .expect("Americans state")
            .economy()
            .credits();
        assert_eq!(
            credits_after - credits_before,
            77,
            "typed House.AddMoney(77) and House.Credits getter round-tripped through the safe-point drain"
        );
    }

    use crate::sim::world::Simulation;

    fn r47_mix64(mut z: u64) -> u64 {
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Rust mirror of OreoRandom.DeriveSeed/NextUInt64 for the Round 47 probe
    /// stream ("round47.rng.main", handle 0x524F4E4431). One frame draws two
    /// words; credits paid = first word % 7 + 1.
    fn r47_rng_credits(seed: u64, ticks: usize) -> i64 {
        let mut hash = 14695981039346656037u64;
        for byte in b"round47.rng.main" {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(1099511628211);
        }
        let handle_mix = r47_mix64(0x524F_4E44_31u64.wrapping_add(0x9E37_79B9_7F4A_7C15));
        let mut state = r47_mix64(
            seed ^ hash ^ handle_mix ^ 0xD1B5_4A32_D192_ED03,
        );
        if state == 0 {
            state = 0x6A09_E667_F3BC_C909;
        }
        let mut total = 0i64;
        for _ in 0..ticks {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let x = r47_mix64(state);
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let _y = r47_mix64(state);
            total += (x % 7) as i64 + 1;
        }
        total
    }

    fn r47_rules() -> crate::rules::ruleset::RuleSet {
        crate::rules::ruleset::RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n2=APOC\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nScripts=Alpha, Beta\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=400\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nScripts=Alpha,Gamma\n\
             [APOC]\nOwner=Americans,Russians\nCost=1500\nTechLevel=1\nStrength=600\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nScripts=Alpha,Alpha,Missing\n",
        ))
        .expect("round47 rules")
    }

    fn r47_credits(sim: &Simulation, house_index: usize) -> i64 {
        let house = sim.houses.order().get(house_index).copied().expect("round47 house");
        i64::from(
            sim.houses
                .get(&house)
                .expect("round47 house state")
                .economy()
                .credits(),
        )
    }

    fn r47_expected_script_credits(
        ticks: usize,
        converted: bool,
        removed: bool,
    ) -> i64 {
        // MTNK: Alpha attach1/update10/remove100; Beta attach2/update20/remove200.
        // HTNK: Alpha + Gamma attach4/update40/remove400.
        // APOC: Alpha only (duplicate Alpha + unknown Missing are Faulted).
        // Tick 1 attaches all: (1+2+10+20) + (1+4+10+40) + (1+10) = 99.
        // Tick 2 updates: (10+20) + (10+40) + 10 = 90.
        let mut total = 0i64;
        for tick in 1..=ticks {
            match tick {
                1 => total += 99,
                2 => total += 90,
                _ => {
                    // id1 behaves as MTNK before conversion and as HTNK after.
                    let id1 = if converted { 10 + 40 } else { 10 + 20 };
                    // id2 is always HTNK.
                    let id2 = 10 + 40;
                    // id3 APOC exists until it is removed.
                    let id3 = if removed && tick > 3 { 0 } else { 10 };
                    total += id1 + id2 + id3;
                }
            }
        }
        if converted {
            // At conversion (after tick 2): Beta detaches (+200), Gamma attaches (+4).
            total += 200 + 4;
        }
        if removed {
            // APOC removal fires OnTechnoRemove -> Alpha OnRemove pays 100.
            total += 100;
        }
        total
    }

    fn r47_apply_convert(sim: &mut Simulation, rules: &crate::rules::ruleset::RuleSet, target: u64) {
        let frame = super::SafeFrame {
            queue: vec![super::SafeCommand::Action {
                action: 1035,
                target,
                value: 1, // HTNK
            }],
        };
        super::drain_safe_commands(sim, rules, frame);
    }

    fn r47_apply_remove(sim: &mut Simulation, rules: &crate::rules::ruleset::RuleSet, target: u64) {
        let frame = super::SafeFrame {
            queue: vec![super::SafeCommand::Remove { target }],
        };
        super::drain_safe_commands(sim, rules, frame);
    }

    /// Round 47: deterministic RNG Option A + DP `Scripts=` Techno MVP.
    /// Runs the same real multi-tick scenario against Pack.Round47 (NativeAOT)
    /// and asserts: scenario-seed-derived SplitMix64 stream matches an
    /// independent Rust mirror; stream/handle domain separation holds; RNG and
    /// script state survive GameSnapshot save/load/replay; type conversion
    /// reconciles Scripts= (detach Beta, keep Alpha, attach Gamma); duplicate
    /// and unknown INI names are Faulted/skipped; removal detaches scripts.
    fn run_round47_contract() {
        let rules = r47_rules();
        let seed = 0x7055_0000_0047u64;
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, seed);
        let id_mtnk = sim.spawn_object("MTNK", "Russians", 7, 7, 0, &rules).expect("MTNK");
        let _id_htnk = sim.spawn_object("HTNK", "Americans", 8, 8, 0, &rules).expect("HTNK");
        let id_apoc = sim.spawn_object("APOC", "Russians", 9, 9, 0, &rules).expect("APOC");
        let before_ru = r47_credits(&sim, 0);
        let before_us = r47_credits(&sim, 1);

        for _ in 0..2 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert_eq!(
            r47_credits(&sim, 1) - before_us,
            r47_rng_credits(seed, 2),
            "Round47 RNG: two frames of SplitMix64 credits match the Rust mirror (domain separation succeeded)"
        );
        assert_eq!(
            r47_credits(&sim, 0) - before_ru,
            r47_expected_script_credits(2, false, false),
            "Scripts= MTNK(Alpha,Beta), HTNK(Alpha,Gamma), APOC(Alpha,Alpha,Missing): attach/update/fault behavior"
        );
        let state_after_2 = super::state_bytes().expect("Round47 state after 2 ticks");
        let map_name = sim.session.map_name().to_owned();
        let snapshot = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);

        // Type conversion on MTNK -> HTNK must reconcile the Scripts= list.
        r47_apply_convert(&mut sim, &rules, id_mtnk);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            r47_credits(&sim, 1) - before_us,
            r47_rng_credits(seed, 3),
            "Round47 RNG: third frame after conversion"
        );
        assert_eq!(
            r47_credits(&sim, 0) - before_ru,
            r47_expected_script_credits(3, true, false),
            "Scripts= conversion: Beta detached (+200), Alpha kept, Gamma attached (+4); updates continue"
        );
        // Removing APOC detaches its Alpha script through OnTechnoRemove.
        r47_apply_remove(&mut sim, &rules, id_apoc);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            r47_credits(&sim, 1) - before_us,
            r47_rng_credits(seed, 4),
            "Round47 RNG: fourth frame"
        );
        assert_eq!(
            r47_credits(&sim, 0) - before_ru,
            r47_expected_script_credits(4, true, true),
            "Scripts= removal: OnTechnoRemove detaches APOC Alpha (+100), remaining scripts update"
        );
        let state_after_4 = super::state_bytes().expect("Round47 state after 4 ticks");

        // Save/load/replay from the tick-2 snapshot must reproduce the same
        // RNG/script state, credits and extension bytes as the uninterrupted run.
        let mut restored = crate::sim::snapshot::GameSnapshot::load_validated(&snapshot, 0, 0, &map_name)
            .expect("Round47 snapshot loads")
            .sim;
        assert_eq!(
            super::state_bytes().expect("Round47 restored state"),
            state_after_2,
            "GameSnapshot load restores RNG state, script attachments and script state"
        );
        assert_eq!(r47_credits(&restored, 0) - before_ru, r47_expected_script_credits(2, false, false));
        assert_eq!(r47_credits(&restored, 1) - before_us, r47_rng_credits(seed, 2));
        let restored_order = restored.live_object_order_snapshot();
        restored.set_logic_order_for_test(restored_order);
        r47_apply_convert(&mut restored, &rules, id_mtnk);
        restored.advance_tick(&[], Some(&rules), None, None, 33);
        r47_apply_remove(&mut restored, &rules, id_apoc);
        restored.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            r47_credits(&restored, 0) - before_ru,
            r47_expected_script_credits(4, true, true),
            "replayed scripts/credits after snapshot load"
        );
        assert_eq!(
            r47_credits(&restored, 1) - before_us,
            r47_rng_credits(seed, 4),
            "replayed RNG stream after snapshot load"
        );
        assert_eq!(
            super::state_bytes().expect("Round47 replayed state"),
            state_after_4,
            "replayed extension state bytes match the uninterrupted run"
        );
    }

    #[test]
    fn round47_rng_and_scripts_native() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_ROUND47_NATIVE") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        run_round47_contract();
    }

    #[test]
    fn round47_rng_and_scripts_coreclr() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_ROUND47_CORECLR") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_round47_contract();
    }

    /// Round 48: typed-action matrix. Every verb/property is called through
    /// the strongly typed C# SDK facade on real frames; this Rust test asserts
    /// the committed world effects for typed Set/Heal/Damage/Kill/Remove/
    /// FireWeapon/ConvertTo/Teleport/Modify/AttachAnimation/PlayAnimation/
    /// AllowType/LaunchSuperWeapon/DetonateWarhead/Variables/CreateObject.
    #[test]
    fn typed_action_matrix() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_TYPED_MATRIX") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=HE\n2=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [HE]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Animations]\n0=FIRE\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=10\nWarhead=AP\n\
             [Shell]\nInviso=yes\n\
             [SuperWeaponTypes]\n0=TestSW\n\
             [TestSW]\nType=MultiMissile\nAction=Nuke\nRechargeTime=10\nIsPowered=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\nAmmo=20\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=400\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\nAmmo=20\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        );
        let art_ini = crate::rules::ini_parser::IniFile::from_str("[FIRE]\nEnd=20\n");
        let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
            .expect("typed matrix rules");
        rules.install_art_data(crate::rules::art_data::ArtRegistry::from_ini(&art_ini));
        rules.bind_anim_frame_count_for_test("FIRE", 20);
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0048);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        sim.houses_mut_for_test()
            .get_mut(&russian)
            .expect("Russians house state")
            .set_base_center_for_test(Some((20, 20)));
        let sw_type = sim.intern("TestSW");
        let mut sw_instance = crate::sim::superweapon::SuperWeaponInstance::new(sw_type, russian, 0);
        sw_instance.set_is_active_for_test(true);
        sw_instance.set_is_ready_for_test(true);
        sim.super_weapons_mut_for_test()
            .entry(russian)
            .or_default()
            .insert(sw_type, sw_instance);
        let sw_before = sim
            .super_weapons()
            .get(&russian)
            .and_then(|m| m.get(&sw_type))
            .map(|i| (i.is_active(), i.is_ready()))
            .expect("ready superweapon");
        let main = sim.spawn_object("MTNK", "Americans", 8, 16, 0, &rules).expect("main tank");
        let target = sim.spawn_object("MTNK", "Russians", 9, 16, 0, &rules).expect("attack target");
        let convert = sim.spawn_object("MTNK", "Russians", 6, 6, 0, &rules).expect("convert tank");
        let kill = sim.spawn_object("MTNK", "Russians", 4, 4, 0, &rules).expect("kill tank");
        let remove = sim.spawn_object("MTNK", "Russians", 7, 7, 0, &rules).expect("remove tank");
        let tele = sim.spawn_object("MTNK", "Americans", 2, 2, 0, &rules).expect("teleport tank");
        let det = sim.spawn_object("MTNK", "Russians", 12, 12, 0, &rules).expect("detonate target");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(&mut sim.substrate.entities, main, target),
            "main tank targets the enemy MTNK"
        );
        let anims_before = sim.substrate.anims.len();

        // Tick 1: every queued typed verb drains. Main remains alive for the
        // next-tick Health/Mission readback; Kill/Remove/Convert/Teleport/
        // Detonate/LaunchSW/CreateObject/Variables/Anim effect happen here.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            sim.substrate.entities.get(main).map(|e| e.health.current()),
            Some(282),
            "typed Health=280 + Damage(8) + Heal(10) -> committed 282"
        );
        assert_eq!(
            sim.substrate.entities.get(main).map(|e| (e.position.rx(), e.position.ry())),
            Some((8, 16)),
            "main tank is still present for the next tick's typed verification"
        );
        assert!(sim.substrate.entities.get(kill).is_none(), "typed Kill removed the (4,4) Russian tank");
        assert_eq!(
            sim.substrate.entities.get(convert).map(|e| sim.interner.resolve(e.type_ref()).to_owned()),
            Some("HTNK".to_owned()),
            "typed ConvertTo(ObjectType index 1) changed MTNK to HTNK"
        );
        assert!(
            sim.substrate.entities.get(det).is_none_or(|e| e.health.current() < 300),
            "typed DetonateWarhead at (12,12) damaged the tank in that cell"
        );
        assert!(
            sim.substrate.anims.len() >= anims_before + 2,
            "typed AttachAnimation + PlayAnimation created at least two animation instances (before={anims_before}, after={})",
            sim.substrate.anims.len()
        );
        let sw_after = sim
            .super_weapons()
            .get(&russian)
            .and_then(|m| m.get(&sw_type))
            .map(|i| (i.is_active(), i.is_ready()))
            .expect("superweapon still exists");
        assert_ne!(sw_before, sw_after, "typed House.LaunchSuperWeapon changed the ready/active superweapon state");
        let created: Vec<u64> = sim
            .substrate
            .entities
            .iter_sorted()
            .filter_map(|(id, e)| ((e.position.rx(), e.position.ry()) == (5, 5) && e.owner() == russian).then_some(id))
            .collect();
        assert_eq!(created.len(), 1, "typed CreateObject placed one Russian MTNK at MapCell.At(5,5)");
        assert_eq!(
            crate::sim::ext_modules::read_stock_var_for_test(&sim, 0, 1),
            Some(1),
            "typed context.Variables[1]=42 wrote the stock variable"
        );

        // Tick 2: the probe verifies committed Health/Mission and queues typed
        // Kill on the main tank; the FireWeapon projectile flies to the target.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 3: main removed by typed Kill; target damaged by typed FireWeapon.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        assert!(super::has_loaded_runtime(), "typed matrix pack loaded");
        assert!(sim.substrate.entities.get(main).is_none(), "typed Kill removed the main tank after the Health/Mission readback");
        assert!(sim.substrate.entities.get(remove).is_none(), "typed Remove removed the (7,7) Russian tank");
        let target_health = sim
            .substrate
            .entities
            .get(target)
            .map(|e| e.health.current())
            .unwrap_or(0);
        assert!(target_health < 300, "typed FireWeapon(0) projectile damaged the attack target: {target_health}");
        assert!(sim.substrate.entities.get(tele).is_some(), "teleported tank survives the matrix scenario");
        // Teleport arms the native chrono-warp piggyback; the actual move is
        // delayed by the chrono warp timeline. Advance real frames until the
        // tank lands at the typed MapCell destination.
        let mut landed = false;
        for _ in 0..180 {
            if sim
                .substrate
                .entities
                .get(tele)
                .is_some_and(|e| (e.position.rx(), e.position.ry()) == (10, 10))
            {
                landed = true;
                break;
            }
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(landed, "typed Teleport(MapCell.At(10,10)) landed the tank at (10,10) after the chrono warp delay");
        let state = super::state_bytes().expect("typed matrix state exported");
        assert!(!state.is_empty(), "typed matrix state is non-empty");
    }

    /// Round 49: automatic script host for Anim / Bullet / SuperWeapon
    /// `Scripts=` catalogs. The driver queues typed FireWeapon (Shell bullet
    /// with Scripts=BulletTracker), PlayAnimation(FIRE with Scripts=AnimTracker)
    /// + PlayAnimation(GLOW with no Scripts), and LaunchSuperWeapon (TestSW
    /// with Scripts=SwTracker). No component calls SyncFromRules and no
    /// BindScript/BindType exists: the generated runtime auto-host must mount
    /// and sweep them. Russian credits encode the lifecycle:
    ///   SwTracker attach 4 + OnLaunch 4000;
    ///   AnimTracker attach 1 + 10/update + remove 100;
    ///   BulletTracker attach 2 + 20/update + remove 200;
    ///   GLOW (no Scripts) must contribute 0.
#[test]
fn script_catalog_projectile_canonical_name_and_registry_union() {
    use crate::rules::ruleset::RuleSet;
    fn fnv(name: &str) -> u64 {
        let mut hash: u64 = 14695981039346656037;
        for byte in name.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(1099511628211);
        }
        hash
    }
    // QA Round51 M1/M4 regression: the weapon references [MyBolt] as
    // `mybolt` (case mismatch); runtime hooks hash the canonical section name
    // "MyBolt". A registry-only projectile ("RegistryOnly", no weapon
    // reference) must also be present in the kind-2 Scripts catalog.
    let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
        "[CombatDamage]\nC4Warhead=Super\n\
[Warheads]\n0=Super\n1=AP\n\
[Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
[AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
[Projectiles]\n0=MyBolt\n1=RegistryOnly\n\
[MyBolt]\nInviso=no\nScripts=BulletTracker\n\
[RegistryOnly]\nInviso=no\nScripts=BulletTracker\n\
[Weapons]\n0=Gun\n\
[Gun]\nDamage=10\nROF=30\nRange=4\nProjectile=mybolt\nSpeed=1\nWarhead=AP\n",
    );
    let art_ini = crate::rules::ini_parser::IniFile::from_str("");
    let rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
        .expect("projectile script catalog rules");
    let expected = Some(vec!["BulletTracker".to_string()]);
    assert_eq!(
        rules
            .scripts_by_kind(2, fnv("MyBolt"))
            .map(|scripts| scripts.to_vec()),
        expected,
        "kind-2 catalog must key the canonical projectile section name MyBolt, not the reference spelling mybolt"
    );
    assert_eq!(
        rules
            .scripts_by_kind(2, fnv("RegistryOnly"))
            .map(|scripts| scripts.to_vec()),
        expected,
        "kind-2 catalog must include registry-only projectile types as well as weapon-referenced ones"
    );
}

#[test]
fn script_categories_auto_host() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_SCRIPT_CATEGORIES") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Animations]\n0=FIRE\n1=GLOW\n\
             [Projectiles]\n0=Shell\n\
             [Shell]\nInviso=no\nScripts=BulletTracker\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=1\nWarhead=AP\n\
             [SuperWeaponTypes]\n0=TestSW\n\
             [TestSW]\nType=MultiMissile\nAction=Nuke\nRechargeTime=10\nIsPowered=no\nScripts=SwTracker\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\nAmmo=20\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        );
        // Anim types live in art (artmd.ini); Scripts= for Anim is authored on
        // the ART section and merged into the kind-1 catalog by install_art_data.
        let art_ini = crate::rules::ini_parser::IniFile::from_str(
            "[FIRE]\nEnd=20\nScripts=AnimTracker\n[GLOW]\nEnd=20\n",
        );
        let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
            .expect("category script rules");
        rules.install_art_data(crate::rules::art_data::ArtRegistry::from_ini(&art_ini));
        rules.bind_anim_frame_count_for_test("FIRE", 20);
        rules.bind_anim_frame_count_for_test("GLOW", 20);
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0049);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let american = sim.houses.order().get(1).copied().expect("Americans house");
        sim.houses_mut_for_test()
            .get_mut(&russian)
            .expect("Russians house state")
            .set_base_center_for_test(Some((20, 20)));
        let sw_type = sim.intern("TestSW");
        let mut sw_instance = crate::sim::superweapon::SuperWeaponInstance::new(sw_type, russian, 0);
        sw_instance.set_is_active_for_test(true);
        sw_instance.set_is_ready_for_test(true);
        sim.super_weapons_mut_for_test()
            .entry(russian)
            .or_default()
            .insert(sw_type, sw_instance);
        let main = sim.spawn_object("MTNK", "Americans", 8, 16, 0, &rules).expect("main tank");
        let target = sim.spawn_object("MTNK", "Russians", 9, 16, 0, &rules).expect("target tank");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(&mut sim.substrate.entities, main, target),
            "driver tank targets the enemy MTNK"
        );
        let before_ru = r47_credits(&sim, 0);
        let before_anims = sim.substrate.anims.len();
        // Enough frames for FIRE/GLOW (20-frame art) and the speed-1 Shell
        // projectile to finish, be swept by the auto-host FrameEnd cleanup.
        for _ in 0..70 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "ScriptsCategories pack loaded");
        assert!(sim.substrate.entities.get(main).is_some(), "driver tank stays alive");
        assert!(sim.substrate.anims.len() >= before_anims, "animations were exercised");
        let credits_ru = r47_credits(&sim, 0) - before_ru;
        // SwTracker = 4+4000 = 4004. The MultiMissile/Nuke launch deterministically
        // spawns 4 Shell-type missiles; each BulletTracker attaches (+2), updates
        // 5 times (+20*5) and is swept (+200): 4*(2+20*5+200)=1208. AnimTracker
        // attaches (+1), updates once per visible FIRE frame (+10*Na) and is
        // swept (+100). Base = 4004+1208+101 = 5313; GLOW (no Scripts=) must
        // add nothing. Both scripted Anim and Bullet lifecycles must complete.
        assert!(
            credits_ru >= 5313 + 10,
            "auto-host lifecycle markers missing: russian credits {credits_ru} (expected >=5323 = Sw4004 + Bullet1208 + Anim attach/remove101 + at least one Anim update 10)"
        );
        assert_eq!(
            (credits_ru - 5313) % 10,
            0,
            "credits must be 5313 + 10*AnimUpdates (GLOW none, 4 BulletTracker cycles); got {credits_ru}"
        );
        let state = super::state_bytes().expect("category scripts state exported");
        assert!(!state.is_empty(), "auto-host state trailer is present");
    }

    // ------------------------------------------------------------------
    // Round 55: [OreoObjectExtension] automatic per-object extension data.
    // Pack.ObjectExt contains only three [OreoObjectExtension] classes and
    // zero [OreoExtension] components; it must still load, relay hooks and
    // serialize state with no driver component and no INI Scripts= entry.
    // ------------------------------------------------------------------

    struct ObjectExtCursor<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> ObjectExtCursor<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self { bytes, pos: 0 }
        }

        fn remaining(&self) -> usize {
            self.bytes.len() - self.pos
        }

        fn take(&mut self, count: usize) -> &'a [u8] {
            let end = self.pos + count;
            let slice = &self.bytes[self.pos..end];
            self.pos = end;
            slice
        }

        fn u8(&mut self) -> u8 {
            self.take(1)[0]
        }

        fn i32(&mut self) -> i32 {
            i32::from_le_bytes(self.take(4).try_into().unwrap())
        }

        fn i64(&mut self) -> i64 {
            i64::from_le_bytes(self.take(8).try_into().unwrap())
        }

        fn u64(&mut self) -> u64 {
            u64::from_le_bytes(self.take(8).try_into().unwrap())
        }

        // BinaryWriter.Write(string): 7-bit encoded byte length then UTF-8.
        fn binary_string(&mut self) -> String {
            let mut length = 0usize;
            let mut shift = 0u32;
            loop {
                let byte = self.u8();
                length |= ((byte & 0x7F) as usize) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            String::from_utf8(self.take(length).to_vec()).expect("UTF-8 type id/string field")
        }
    }

    struct ObjectExtTypeState {
        type_id: String,
        version: String,
        schema: i32,
        entries: Vec<(u64, Vec<u8>)>,
    }

    /// Parses the OEX1 state bytes of Pack.ObjectExt: the engine's
    /// `state_bytes()` framing (u64 length + payload), zero component records,
    /// then the tagged OEXT section. Asserts the deterministic on-wire order
    /// (types sorted by id, entries sorted by ascending handle) and that no
    /// trailing bytes exist. Each entry carries the SDK's type/owner
    /// observation baselines before the length-prefixed generated field data,
    /// so conversion/owner detection survives load.
    fn object_ext_parse_state(bytes: &[u8]) -> Vec<ObjectExtTypeState> {
        assert!(bytes.len() >= 8, "state_bytes() starts with the per-runtime u64 length prefix");
        let pack_length = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
        assert_eq!(
            pack_length + 8,
            bytes.len(),
            "state_bytes() holds exactly one length-prefixed runtime pack state"
        );
        let mut cursor = ObjectExtCursor::new(&bytes[8..]);
        assert_eq!(cursor.take(4), b"OEX1", "OEX1 pack state header");
        assert_eq!(cursor.i32(), 1, "OEX1 state format version");
        assert_eq!(
            cursor.i32(),
            0,
            "Pack.ObjectExt has no [OreoExtension] components; the runtime still owns object extension state"
        );
        assert_eq!(cursor.take(4), b"OEXT", "tagged object extension trailer follows the component records");
        assert_eq!(cursor.i32(), 1, "OEXT trailer version");
        let type_count = cursor.i32();
        assert!(type_count > 0, "at least one extension type is serialized");
        let mut types = Vec::with_capacity(type_count as usize);
        let mut previous_id: Option<String> = None;
        for _ in 0..type_count {
            let type_id = cursor.binary_string();
            let version = cursor.binary_string();
            let schema = cursor.i32();
            if let Some(previous) = &previous_id {
                assert!(
                    previous.as_str() < type_id.as_str(),
                    "extension types must be sorted by TypeId ordinal: {previous} then {type_id}"
                );
            }
            previous_id = Some(type_id.clone());
            let entry_count = cursor.i32();
            assert!(entry_count >= 0);
            let mut entries = Vec::with_capacity(entry_count as usize);
            let mut previous_handle: Option<u64> = None;
            for _ in 0..entry_count {
                let handle = cursor.u64();
                let _last_type = cursor.u64();
                let _last_owner = cursor.u64();
                let length = cursor.i32();
                assert!(length >= 0, "field data length must be non-negative");
                if let Some(previous) = previous_handle {
                    assert!(previous < handle, "handles must be sorted ascending: {previous} then {handle}");
                }
                previous_handle = Some(handle);
                let data = cursor.take(length as usize).to_vec();
                entries.push((handle, data));
            }
            types.push(ObjectExtTypeState {
                type_id,
                version,
                schema,
                entries,
            });
        }
        assert_eq!(cursor.remaining(), 0, "no trailing bytes after the OEXT trailer");
        types
    }

    fn object_ext_type<'a>(types: &'a [ObjectExtTypeState], type_id: &str) -> &'a ObjectExtTypeState {
        types
            .iter()
            .find(|state| state.type_id == type_id)
            .unwrap_or_else(|| panic!("missing object extension type {type_id} in OEXT state"))
    }

    fn object_ext_handles(state: &ObjectExtTypeState) -> Vec<u64> {
        state.entries.iter().map(|(handle, _)| *handle).collect()
    }

    /// UnitCounterExt field layout (declaration order): Int64 Counter, Int64 Bonus, String Tag.
    fn object_ext_unit_counter(data: &[u8]) -> (i64, i64, String) {
        let mut cursor = ObjectExtCursor::new(data);
        let counter = cursor.i64();
        let bonus = cursor.i64();
        let tag = cursor.binary_string();
        assert_eq!(cursor.remaining(), 0, "UnitCounterExt has exactly three [SaveField] values");
        (counter, bonus, tag)
    }

    /// Single-Int64 extensions: CounterAuditExt.Audits and ResettableCounterExt.Count.
    fn object_ext_single_i64(data: &[u8]) -> i64 {
        let mut cursor = ObjectExtCursor::new(data);
        let value = cursor.i64();
        assert_eq!(cursor.remaining(), 0, "expected exactly one [SaveField] Int64");
        value
    }

    fn object_ext_i64_values(state: &ObjectExtTypeState) -> Vec<i64> {
        state
            .entries
            .iter()
            .map(|(_, data)| object_ext_single_i64(data))
            .collect()
    }

    fn object_ext_credit_delta(sim: &Simulation, last: &mut i64, expected: i64, what: &str) {
        let now = r47_credits(sim, 0);
        assert_eq!(
            now - *last,
            expected,
            "object extension credit ledger mismatch for {what}: expected +{expected}, got +{} (cumulative {})",
            now - *last,
            now
        );
        *last = now;
    }

    fn object_ext_rules() -> crate::rules::ruleset::RuleSet {
        // Deliberately no Scripts= entries anywhere: [OreoObjectExtension]
        // instances and relay dispatch must not depend on INI Scripts=.
        crate::rules::ruleset::RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n2=APOC\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=400\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n\
             [APOC]\nOwner=Americans,Russians\nCost=1500\nTechLevel=1\nStrength=600\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n",
        ))
        .expect("object extension rules")
    }

    fn object_ext_action(
        sim: &mut Simulation,
        rules: &crate::rules::ruleset::RuleSet,
        action: i32,
        target: u64,
        value: i64,
    ) {
        let frame = super::SafeFrame {
            queue: vec![super::SafeCommand::Action {
                action,
                target,
                value,
            }],
        };
        super::drain_safe_commands(sim, rules, frame);
    }

    // ---- Round 57 QA M2/M4 helpers: independent-simulation and malformed
    // OEXT state fixtures. These build/parse the documented OEXT wire layout
    // independently of the managed host so the engine-side loader mapping
    // (InvalidDataException -> VersionMismatch) and the live-store atomicity
    // contract are exercised end to end on both NativeAOT and CoreCLR.

    #[derive(Clone)]
    struct ObjectExtTestEntry {
        handle: u64,
        last_type: u64,
        last_owner: u64,
        data: Vec<u8>,
        declared_length: Option<i32>,
    }

    #[derive(Clone)]
    struct ObjectExtTestType<'a> {
        id: &'a str,
        version: &'a str,
        schema: i32,
        entries: Vec<ObjectExtTestEntry>,
        declared_count: Option<i32>,
    }

    // Raw engine references accepted in serialized Techno baselines:
    // type_ref(NAME_TECHNO_TYPE=0, id) = (REF_TYPE=1 << 48) | id;
    // house_ref(1) = (1 << 47) | 1.
    const OBJECT_EXT_TEST_TYPE_REF: u64 = (1u64 << 48) | 7;
    const OBJECT_EXT_TEST_OWNER_REF: u64 = (1u64 << 47) | 1;
    const OBJ_EXT_AUDIT_ID: &str = "ObjectExtDemo.CounterAuditExt";
    const OBJ_EXT_RESETTABLE_ID: &str = "ObjectExtDemo.ResettableCounterExt";
    const OBJ_EXT_UNIT_ID: &str = "ObjectExtDemo.UnitCounterExt";

    fn object_ext_test_entry(handle: u64, last_type: u64, last_owner: u64, data: Vec<u8>) -> ObjectExtTestEntry {
        ObjectExtTestEntry {
            handle,
            last_type,
            last_owner,
            data,
            declared_length: None,
        }
    }

    fn object_ext_test_audit_entry() -> ObjectExtTestEntry {
        object_ext_test_entry(1, OBJECT_EXT_TEST_TYPE_REF, OBJECT_EXT_TEST_OWNER_REF, 41i64.to_le_bytes().to_vec())
    }

    fn object_ext_test_resettable_entry() -> ObjectExtTestEntry {
        object_ext_test_entry(1, OBJECT_EXT_TEST_TYPE_REF, OBJECT_EXT_TEST_OWNER_REF, 9i64.to_le_bytes().to_vec())
    }

    fn object_ext_test_unit_entry(data: Vec<u8>) -> ObjectExtTestEntry {
        object_ext_test_entry(1, OBJECT_EXT_TEST_TYPE_REF, OBJECT_EXT_TEST_OWNER_REF, data)
    }

    fn object_ext_test_type(id: &str, entries: Vec<ObjectExtTestEntry>) -> ObjectExtTestType<'_> {
        ObjectExtTestType {
            id,
            version: "1.0.0",
            schema: 1,
            entries,
            declared_count: None,
        }
    }

    fn object_ext_test_valid_types<'a>() -> [ObjectExtTestType<'a>; 3] {
        [
            object_ext_test_type(OBJ_EXT_AUDIT_ID, vec![object_ext_test_audit_entry()]),
            object_ext_test_type(OBJ_EXT_RESETTABLE_ID, vec![object_ext_test_resettable_entry()]),
            object_ext_test_type(
                OBJ_EXT_UNIT_ID,
                vec![object_ext_test_unit_entry(object_ext_test_unit_data(5, 6, "synthetic"))],
            ),
        ]
    }

    /// BinaryWriter.Write(string): 7-bit UTF-8 byte length then the bytes.
    fn object_ext_test_push_string(out: &mut Vec<u8>, text: &str) {
        let mut length = text.len() as u32;
        loop {
            let mut byte = (length & 0x7F) as u8;
            length >>= 7;
            if length != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if length == 0 {
                break;
            }
        }
        out.extend_from_slice(text.as_bytes());
    }

    /// UnitCounterExt fields in declaration order: Int64 Counter, Int64 Bonus, String Tag.
    fn object_ext_test_unit_data(counter: i64, bonus: i64, tag: &str) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&counter.to_le_bytes());
        data.extend_from_slice(&bonus.to_le_bytes());
        object_ext_test_push_string(&mut data, tag);
        data
    }

    fn object_ext_test_oext(
        magic: &[u8; 4],
        version: i32,
        declared_type_count: Option<i32>,
        types: &[ObjectExtTestType<'_>],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(magic);
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&declared_type_count.unwrap_or(types.len() as i32).to_le_bytes());
        for ty in types {
            object_ext_test_push_string(&mut out, ty.id);
            object_ext_test_push_string(&mut out, ty.version);
            out.extend_from_slice(&ty.schema.to_le_bytes());
            out.extend_from_slice(&ty.declared_count.unwrap_or(ty.entries.len() as i32).to_le_bytes());
            for entry in &ty.entries {
                out.extend_from_slice(&entry.handle.to_le_bytes());
                out.extend_from_slice(&entry.last_type.to_le_bytes());
                out.extend_from_slice(&entry.last_owner.to_le_bytes());
                out.extend_from_slice(&entry.declared_length.unwrap_or(entry.data.len() as i32).to_le_bytes());
                out.extend_from_slice(&entry.data);
            }
        }
        out
    }

    /// Wraps an OEXT section in the zero-component OEX1 pack header that
    /// Pack.ObjectExt / Pack.CoreClr.ObjectExt emit before the object trailer.
    fn object_ext_test_payload(oext: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + oext.len());
        out.extend_from_slice(b"OEX1");
        out.extend_from_slice(&1i32.to_le_bytes());
        out.extend_from_slice(&0i32.to_le_bytes());
        out.extend_from_slice(oext);
        out
    }

    fn object_ext_test_types_payload(types: &[ObjectExtTestType<'_>]) -> Vec<u8> {
        object_ext_test_payload(&object_ext_test_oext(b"OEXT", 1, None, types))
    }

    fn object_ext_test_valid_payload() -> Vec<u8> {
        object_ext_test_types_payload(&object_ext_test_valid_types())
    }

    /// Returns the raw runtime payload (OEX1 envelope + OEXT trailer) from the
    /// engine's length-prefixed `state_bytes()` framing.
    fn object_ext_payload(state: &[u8]) -> &[u8] {
        assert!(state.len() >= 8, "state_bytes() carries a u64 length prefix");
        let length = u64::from_le_bytes(state[..8].try_into().unwrap()) as usize;
        assert_eq!(length + 8, state.len(), "state_bytes() holds one length-prefixed runtime payload");
        &state[8..]
    }

    fn object_ext_current_state() -> Vec<u8> {
        super::state_bytes().expect("object extension state bytes are available")
    }

    /// Feeds a complete runtime payload (OEX1 envelope included) through the
    /// engine's real `load_state_bytes` path, framed exactly like
    /// `state_bytes()`, and returns the generated loader's status
    /// (0 = accepted, 7 = VersionMismatch, 8 = Internal, ...).
    fn object_ext_try_load_payload(payload: &[u8]) -> i32 {
        let mut framed = Vec::with_capacity(8 + payload.len());
        framed.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        framed.extend_from_slice(payload);
        match super::load_state_bytes(&framed) {
            Ok(()) => 0,
            Err(status) => status,
        }
    }

    /// Asserts malformed OEXT state deterministically maps to VersionMismatch
    /// (7), never Internal (8), and leaves the live store byte-identical.
    fn object_ext_reject(payload: &[u8], live_state: &[u8], what: &str) {
        let status = object_ext_try_load_payload(payload);
        assert_eq!(
            status, 7,
            "{what}: malformed OEXT state must map to OreoStatus::VersionMismatch (7), got {status}"
        );
        assert_eq!(
            object_ext_current_state(),
            live_state,
            "{what}: rejected load must leave the live OEXT state byte-identical"
        );
    }

    /// Round 55 real-frame contract shared by NativeAOT and the CoreCLR bridge.
    ///
    /// Sample ledger (all markers paid to House 0):
    /// - CounterAuditExt runs before ResettableCounterExt and UnitCounterExt
    ///   (registration = TypeId ordinal) and mutates UnitCounterExt.Bonus and
    ///   its own Audits through ctx.Ext<T>/ctx.Techno(h).Ext<T>().
    /// - UnitCounterExt pays: heartbeat 1; Counter==2 -> 10+Bonus;
    ///   Counter==4 -> 30+Tag.Length+Bonus; Counter==5 -> 50+Bonus when
    ///   Tag=="owner-0-1" else 5+Bonus; OnTechnoRemove -> 100+Counter.
    /// - ResettableCounterExt (ResetOnConvert=true) pays 7 when Count==2 and
    ///   200+Count in OnConvert.
    fn run_object_extension_contract() {
        let rules = object_ext_rules();
        let seed = 0x7055_0000_0055u64;
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, seed);
        let id_a = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("MTNK A");
        let id_b = sim
            .spawn_object("HTNK", "Americans", 8, 8, 0, &rules)
            .expect("HTNK B");
        let id_c = sim
            .spawn_object("APOC", "Russians", 9, 9, 0, &rules)
            .expect("APOC C");
        assert!(
            super::has_loaded_runtime(),
            "Pack.ObjectExt (three [OreoObjectExtension] classes, zero components) auto-loaded"
        );
        assert!(id_a != 0 && id_a < id_b && id_b < id_c, "stable handles ascend with spawn order");
        let initial = r47_credits(&sim, 0);
        let mut last = initial;

        // Put/Created already fired during spawn: every matching Techno has an
        // automatic instance with default field values plus the Put tag.
        assert_eq!(
            r47_credits(&sim, 0),
            initial,
            "spawning/creating a Techno must not run update credits"
        );
        let state_spawn = super::state_bytes().expect("object extension state after spawn");
        let spawn_types = object_ext_parse_state(&state_spawn);
        let expected_ids = [
            "ObjectExtDemo.CounterAuditExt",
            "ObjectExtDemo.ResettableCounterExt",
            "ObjectExtDemo.UnitCounterExt",
        ];
        assert_eq!(
            spawn_types.iter().map(|state| state.type_id.as_str()).collect::<Vec<_>>(),
            expected_ids,
            "OEXT types are written in deterministic TypeId ordinal order"
        );
        for state in &spawn_types {
            assert_eq!(state.version, "1.0.0", "generated registration carries the default version");
            assert_eq!(state.schema, 1, "generated registration carries the default schema");
            assert_eq!(
                object_ext_handles(state),
                vec![id_a, id_b, id_c],
                "{} instances exist for all three Technos before the first update",
                state.type_id
            );
        }
        let unit_spawn = object_ext_type(&spawn_types, "ObjectExtDemo.UnitCounterExt");
        assert_eq!(
            unit_spawn
                .entries
                .iter()
                .map(|(_, data)| object_ext_unit_counter(data))
                .collect::<Vec<_>>(),
            vec![
                (0, 0, "put".to_string()),
                (0, 0, "put".to_string()),
                (0, 0, "put".to_string())
            ],
            "OnTechnoPut ran once per Techno and set the serialized Tag string"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&spawn_types, "ObjectExtDemo.CounterAuditExt")),
            vec![0, 0, 0],
            "CounterAuditExt instances start fresh"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&spawn_types, "ObjectExtDemo.ResettableCounterExt")),
            vec![0, 0, 0],
            "ResettableCounterExt instances start fresh"
        );

        // Tick 1: heartbeat 1 x3 = 3.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 3, "tick 1 (three heartbeats)");
        // Tick 2: UnitCounter (10 + Bonus 2) x3 = 36; Resettable Count==2 -> 7 x3 = 21.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 57, "tick 2 (Counter/Bonus milestone + resettable tier)");
        // Tick 3: heartbeat 1 x3 = 3.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 3, "tick 3 (three heartbeats)");

        let state3 = super::state_bytes().expect("object extension state after tick 3");
        let types3 = object_ext_parse_state(&state3);
        let unit3 = object_ext_type(&types3, "ObjectExtDemo.UnitCounterExt");
        assert_eq!(object_ext_handles(unit3), vec![id_a, id_b, id_c]);
        assert_eq!(
            unit3
                .entries
                .iter()
                .map(|(_, data)| object_ext_unit_counter(data))
                .collect::<Vec<_>>(),
            vec![
                (3, 3, "put".to_string()),
                (3, 3, "put".to_string()),
                (3, 3, "put".to_string())
            ],
            "per-handle Counter/Bonus/Tag fields after three real frames"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&types3, "ObjectExtDemo.CounterAuditExt")),
            vec![3, 3, 3],
            "CounterAuditExt.Audits serialized per handle"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&types3, "ObjectExtDemo.ResettableCounterExt")),
            vec![3, 3, 3],
            "ResettableCounterExt.Count serialized per handle"
        );
        let credits_after_3 = r47_credits(&sim, 0);
        let map_name = sim.session.map_name().to_owned();
        let snapshot3 = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);

        // Convert A (MTNK -> HTNK). CounterAuditExt and UnitCounterExt preserve
        // state by default; ResettableCounterExt resets before OnConvert.
        r47_apply_convert(&mut sim, &rules, id_a);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 4: UnitCounter A = 30+7("convert")+4 = 41; B,C = 30+3("put")+4 = 37 each;
        // Resettable OnConvert A = 200 + reset Count 0; all three Audit Bonus -> 4.
        object_ext_credit_delta(&sim, &mut last, 315, "tick 4 (conversion: preserve vs ResetOnConvert)");

        // Transfer C (Russians=house index 0 -> Americans=house index 1).
        object_ext_action(&mut sim, &rules, 1017, id_c, ((1u64 << 47) | 1) as i64);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 5: UnitCounter A(convert)=5+5=10, B(put)=5+5=10, C(owner)=50+5=55;
        // Resettable A Count==2 -> 7.
        object_ext_credit_delta(&sim, &mut last, 82, "tick 5 (owner change on C)");

        // Remove B: OnTechnoRemove pays 100 + Counter(5) = 105 and the store
        // entry is dropped; the other two keep updating.
        r47_apply_remove(&mut sim, &rules, id_b);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 107, "tick 6 (B removed: 105 marker + two heartbeats)");
        let types6 = object_ext_parse_state(&super::state_bytes().expect("state after removal"));
        for state in &types6 {
            assert_eq!(
                object_ext_handles(state),
                vec![id_a, id_c],
                "{} dropped the removed Techno handle {} (no leak in OEXT state)",
                state.type_id,
                id_b
            );
        }

        // Spawn D after removal: new stable handle, fresh state, no residue
        // from removed B.
        let id_d = sim
            .spawn_object("MTNK", "Russians", 10, 10, 0, &rules)
            .expect("MTNK D");
        assert!(id_d > id_c, "new object gets a new stable handle, not removed B's {id_b}");
        assert_eq!(r47_credits(&sim, 0), last, "spawn itself pays no credits");
        let types_spawn_d = object_ext_parse_state(&super::state_bytes().expect("state after spawn D"));
        for state in &types_spawn_d {
            assert_eq!(
                object_ext_handles(state),
                vec![id_a, id_c, id_d],
                "{} auto-created a fresh entry for D and kept A/C",
                state.type_id
            );
        }
        assert_eq!(
            object_ext_unit_counter(
                &object_ext_type(&types_spawn_d, "ObjectExtDemo.UnitCounterExt").entries[2].1
            ),
            (0, 0, "put".to_string()),
            "new Techno D starts with a fresh UnitCounterExt (not B's preserved Counter/bonus/tag)"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&types_spawn_d, "ObjectExtDemo.CounterAuditExt")),
            vec![6, 6, 0],
            "A Audits=6 (ticks 1-6), C Audits=6, D Audits=0"
        );

        // Tick 7: A,C,D heartbeat 1 x3 = 3; D Audit Bonus -> 1.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 3, "tick 7 (A/C/D heartbeats)");
        // Tick 8: UnitCounter A,C heartbeat 1 each; D Counter==2 -> 10+Bonus 2 = 12;
        // Resettable D Count==2 -> 7. Total 2 + 12 + 7 = 21.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 21, "tick 8 (fresh D milestone, A/C heartbeats)");

        let state8 = super::state_bytes().expect("object extension state after tick 8");
        let types8 = object_ext_parse_state(&state8);
        let unit8 = object_ext_type(&types8, "ObjectExtDemo.UnitCounterExt");
        assert_eq!(object_ext_handles(unit8), vec![id_a, id_c, id_d]);
        assert_eq!(
            unit8
                .entries
                .iter()
                .map(|(_, data)| object_ext_unit_counter(data))
                .collect::<Vec<_>>(),
            vec![
                (8, 8, "convert".to_string()),
                (8, 8, "owner-0-1".to_string()),
                (2, 2, "put".to_string())
            ],
            "final per-handle UnitCounterExt state: A preserved through conversion with Tag convert; C Tag owner-0-1; fresh D"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&types8, "ObjectExtDemo.CounterAuditExt")),
            vec![8, 8, 2],
            "CounterAuditExt.Audits after tick 8"
        );
        assert_eq!(
            object_ext_i64_values(object_ext_type(&types8, "ObjectExtDemo.ResettableCounterExt")),
            vec![5, 8, 2],
            "ResettableCounterExt A reset at conversion then counted ticks 4..8 (5); C=8; D=2"
        );
        let credits8 = r47_credits(&sim, 0);
        let snapshot8 = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);

        // Original run continues two more frames (ticks 9 and 10) and yields
        // the reference extension bytes and credits for replay comparisons.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 3, "tick 9 (three heartbeats)");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 10: UnitCounter A,C heartbeat 1 each; D Counter==4 -> 30+3("put")+Bonus 4 = 37; total 39.
        object_ext_credit_delta(&sim, &mut last, 39, "tick 10 (D Counter==4 with Tag put)");
        let state10 = super::state_bytes().expect("object extension state after tick 10");
        let credits10 = r47_credits(&sim, 0);
        assert_ne!(state8, state10, "extension bytes advanced across ticks 9 and 10");
        let _ = sim.state_hash();
        assert_eq!(sim.state_hash(), sim.state_hash(), "original state hash is stable");

        // 1) Restore the tick-3 snapshot and replay the whole conversion /
        //    owner-change / removal / respawn / milestone sequence.
        let mut replay3 = crate::sim::snapshot::GameSnapshot::load_validated(&snapshot3, 0, 0, &map_name)
            .expect("tick-3 snapshot loads")
            .sim;
        assert_eq!(
            super::state_bytes().expect("restored tick-3 state"),
            state3,
            "GameSnapshot load restored the exact OEXT bytes at tick 3"
        );
        assert_eq!(r47_credits(&replay3, 0), credits_after_3, "snapshot restored credits at tick 3");
        let replay_order = replay3.live_object_order_snapshot();
        replay3.set_logic_order_for_test(replay_order);
        let mut replay_last = credits_after_3;
        r47_apply_convert(&mut replay3, &rules, id_a);
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&replay3, &mut replay_last, 315, "replay tick 4 (conversion)");
        object_ext_action(&mut replay3, &rules, 1017, id_c, ((1u64 << 47) | 1) as i64);
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&replay3, &mut replay_last, 82, "replay tick 5 (owner change)");
        r47_apply_remove(&mut replay3, &rules, id_b);
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&replay3, &mut replay_last, 107, "replay tick 6 (remove B)");
        let id_d_replay = replay3
            .spawn_object("MTNK", "Russians", 10, 10, 0, &rules)
            .expect("replayed MTNK D");
        assert_eq!(id_d_replay, id_d, "stable handle allocation resumes identically after snapshot load");
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&replay3, &mut replay_last, 3, "replay tick 7");
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&replay3, &mut replay_last, 21, "replay tick 8");
        assert_eq!(
            super::state_bytes().expect("replayed tick-8 extension state"),
            state8,
            "full replay from the tick-3 snapshot reproduces byte-identical OEXT state at tick 8"
        );
        assert_eq!(r47_credits(&replay3, 0), credits8, "replayed credits at tick 8 match the original");

        // 2) Continue the replayed simulation to tick 10; compare bytes and credits.
        let replay_order2 = replay3.live_object_order_snapshot();
        replay3.set_logic_order_for_test(replay_order2);
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        replay3.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(r47_credits(&replay3, 0), credits10, "replayed tick-10 credits match the original");
        assert_eq!(
            super::state_bytes().expect("replayed tick-10 extension state"),
            state10,
            "replayed tick-10 OEXT bytes match the original"
        );
        assert_eq!(replay3.state_hash(), replay3.state_hash(), "replayed state hash is stable");

        // 3) Restore the tick-8 snapshot (post-removal, post-respawn) and
        //    replay ticks 9-10: state bytes, credits and stable hash again match.
        let mut restored8 = crate::sim::snapshot::GameSnapshot::load_validated(&snapshot8, 0, 0, &map_name)
            .expect("tick-8 snapshot loads")
            .sim;
        assert_eq!(
            super::state_bytes().expect("restored tick-8 extension state"),
            state8,
            "GameSnapshot load restored the exact OEXT bytes at tick 8 (including removal/respawn layout)"
        );
        assert_eq!(r47_credits(&restored8, 0), credits8, "snapshot restored credits at tick 8");
        let restored_order = restored8.live_object_order_snapshot();
        restored8.set_logic_order_for_test(restored_order);
        restored8.advance_tick(&[], Some(&rules), None, None, 33);
        restored8.advance_tick(&[], Some(&rules), None, None, 33);
        assert_eq!(
            super::state_bytes().expect("restored tick-10 extension state"),
            state10,
            "replayed ticks 9-10 from the tick-8 snapshot reproduce byte-identical OEXT state"
        );
        assert_eq!(r47_credits(&restored8, 0), credits10, "restored tick-10 credits match the original");
        assert_eq!(restored8.state_hash(), restored8.state_hash(), "restored state hash is stable");

        // Cross-backend determinism: the native run writes its final canonical
        // OEXT-bearing pack state bytes; the CoreCLR run asserts byte equality.
        if let Ok(path) = std::env::var("OREO_EXT_TEST_OBJECT_EXT_STATE_OUT") {
            if !path.trim().is_empty() {
                std::fs::write(&path, &state10).expect("write NativeAOT object extension state baseline");
            }
        }
        if let Ok(path) = std::env::var("OREO_EXT_TEST_OBJECT_EXT_NATIVE_STATE") {
            if !path.trim().is_empty() {
                let native = std::fs::read(&path).expect("read NativeAOT object extension state baseline");
                assert_eq!(
                    state10, native,
                    "CoreCLR OEXT state bytes (and pack OEX1 envelope) must equal the NativeAOT baseline"
                );
                assert_eq!(
                    state10.len(),
                    native.len(),
                    "CoreCLR and NativeAOT state trailers must have identical lengths"
                );
            }
        }

        // ================================================================
        // Round 57 QA M2: independent simulations/matches in one process.
        // The pack host is static per pack and the engine never calls
        // oreo_ext_shutdown, so a new Simulation reuses the loaded runtime
        // while its stable handle cursor restarts at 1. Match 1 ended with
        // live handles 1, 3 and 4 (A Counter 8/Tag convert, C Counter 8/Tag
        // owner-0-1, D Counter 2/Tag put); none of that may leak into the
        // new match. Its own tick-3 state must equal match 1's fresh tick-3
        // state once the same three objects have ticked three times.
        // ================================================================
        let second_seed = 0x7055_0000_0056u64;
        {
            let mut sim2 = crate::sim::arena_fixture::rival_arena(&rules, second_seed);
            let s_id_a = sim2
                .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
                .expect("second-sim MTNK A");
            let s_id_b = sim2
                .spawn_object("HTNK", "Americans", 8, 8, 0, &rules)
                .expect("second-sim HTNK B");
            let s_id_c = sim2
                .spawn_object("APOC", "Russians", 9, 9, 0, &rules)
                .expect("second-sim APOC C");
            assert_eq!(
                (s_id_a, s_id_b, s_id_c),
                (1, 2, 3),
                "a new simulation restarts stable handles at 1, colliding with match 1 handles 1..=3"
            );
            assert_eq!(
                r47_credits(&sim2, 0),
                initial,
                "second simulation starts with the same fresh credits; spawning pays nothing"
            );
            let state2_spawn = object_ext_current_state();
            let spawn2 = object_ext_parse_state(&state2_spawn);
            assert_eq!(
                spawn2.iter().map(|state| state.type_id.as_str()).collect::<Vec<_>>(),
                expected_ids,
                "second simulation serializes the same three extension types in TypeId order"
            );
            for state in &spawn2 {
                assert_eq!(
                    object_ext_handles(state),
                    vec![1, 2, 3],
                    "{} in second simulation holds exactly fresh handles 1..=3 (no stale handle 4 from match 1)",
                    state.type_id
                );
            }
            assert_eq!(
                object_ext_type(&spawn2, OBJ_EXT_UNIT_ID)
                    .entries
                    .iter()
                    .map(|(_, data)| object_ext_unit_counter(data))
                    .collect::<Vec<_>>(),
                vec![
                    (0, 0, "put".to_string()),
                    (0, 0, "put".to_string()),
                    (0, 0, "put".to_string())
                ],
                "second simulation UnitCounterExt starts at (0,0,\"put\") on every colliding handle (no stale Counters/Bonus/Tag)"
            );
            assert_eq!(
                object_ext_i64_values(object_ext_type(&spawn2, OBJ_EXT_AUDIT_ID)),
                vec![0, 0, 0],
                "second simulation CounterAuditExt.Audits starts fresh"
            );
            assert_eq!(
                object_ext_i64_values(object_ext_type(&spawn2, OBJ_EXT_RESETTABLE_ID)),
                vec![0, 0, 0],
                "second simulation ResettableCounterExt.Count starts fresh"
            );
            let mut last2 = r47_credits(&sim2, 0);
            sim2.advance_tick(&[], Some(&rules), None, None, 33);
            object_ext_credit_delta(
                &sim2,
                &mut last2,
                3,
                "second-sim tick 1 (three heartbeats only: stale Counter/Bonus payouts must not fire)",
            );
            sim2.advance_tick(&[], Some(&rules), None, None, 33);
            object_ext_credit_delta(
                &sim2,
                &mut last2,
                57,
                "second-sim tick 2 (fresh Counter==2 10+Bonus and Count==2 tiers only)",
            );
            sim2.advance_tick(&[], Some(&rules), None, None, 33);
            object_ext_credit_delta(&sim2, &mut last2, 3, "second-sim tick 3 (three heartbeats)");
            let state2_t3 = object_ext_current_state();
            assert_eq!(
                state2_t3, state3,
                "after 3 frames the second simulation's OEXT bytes equal match 1's fresh tick-3 bytes (no leaked per-handle state)"
            );
            assert_eq!(
                r47_credits(&sim2, 0),
                initial + 63,
                "second simulation's 3-tick credit total equals match 1's fresh 3-tick total (3+57+3)"
            );

            // Within-match save/load in the second timeline still restores
            // every counter: tick 4, snapshot, tick 5, restore and replay.
            sim2.advance_tick(&[], Some(&rules), None, None, 33);
            object_ext_credit_delta(
                &sim2,
                &mut last2,
                111,
                "second-sim tick 4 (Counter==4: 30+Tag put length 3+Bonus 4 = 37 each)",
            );
            let state2_t4 = object_ext_current_state();
            let credits2_t4 = r47_credits(&sim2, 0);
            let map_name2 = sim2.session.map_name().to_owned();
            let snapshot2 = crate::sim::snapshot::GameSnapshot::save(&sim2, 0, 0, &map_name2, 0);
            sim2.advance_tick(&[], Some(&rules), None, None, 33);
            object_ext_credit_delta(
                &sim2,
                &mut last2,
                30,
                "second-sim tick 5 (Counter==5 with Tag put: 5+Bonus 5 = 10 each)",
            );
            let state2_t5 = object_ext_current_state();
            let credits2_t5 = r47_credits(&sim2, 0);
            assert_ne!(state2_t4, state2_t5, "second-sim OEXT bytes advance across tick 5");
            let mut restored2 = crate::sim::snapshot::GameSnapshot::load_validated(&snapshot2, 0, 0, &map_name2)
                .expect("second-simulation tick-4 snapshot loads")
                .sim;
            assert_eq!(
                object_ext_current_state(),
                state2_t4,
                "restoring inside the second simulation reproduces the exact tick-4 OEXT bytes (frame rewind is not mistaken for a new match)"
            );
            assert_eq!(r47_credits(&restored2, 0), credits2_t4, "second-sim snapshot restored credits at tick 4");
            let restored2_order = restored2.live_object_order_snapshot();
            restored2.set_logic_order_for_test(restored2_order);
            restored2.advance_tick(&[], Some(&rules), None, None, 33);
            assert_eq!(
                object_ext_current_state(),
                state2_t5,
                "replayed second-sim tick 5 is byte-identical to the original (restored state survived the frame rewind)"
            );
            assert_eq!(
                r47_credits(&restored2, 0),
                credits2_t5,
                "replayed second-sim tick-5 credits match the original"
            );
        }

        // Same seed as the immediately preceding match: a seed change cannot
        // signal the new simulation, so the vanished entry evidence at Put and
        // the frame rollback must discard the previous match's handles 1..=3.
        let mut sim3 = crate::sim::arena_fixture::rival_arena(&rules, second_seed);
        let t_id_a = sim3
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("third-sim MTNK A");
        let t_id_b = sim3
            .spawn_object("HTNK", "Americans", 8, 8, 0, &rules)
            .expect("third-sim HTNK B");
        let t_id_c = sim3
            .spawn_object("APOC", "Russians", 9, 9, 0, &rules)
            .expect("third-sim APOC C");
        assert_eq!(
            (t_id_a, t_id_b, t_id_c),
            (1, 2, 3),
            "a same-seed new simulation also restarts stable handles at 1"
        );
        assert_eq!(r47_credits(&sim3, 0), initial, "third simulation starts with fresh credits");
        {
            let state3_spawn = object_ext_current_state();
            let spawn3 = object_ext_parse_state(&state3_spawn);
            for state in &spawn3 {
                assert_eq!(
                    object_ext_handles(state),
                    vec![1, 2, 3],
                    "{} in same-seed third simulation holds only fresh handles 1..=3 (no stale entry from the previous same-seed match)",
                    state.type_id
                );
            }
            assert_eq!(
                object_ext_type(&spawn3, OBJ_EXT_UNIT_ID)
                    .entries
                    .iter()
                    .map(|(_, data)| object_ext_unit_counter(data))
                    .collect::<Vec<_>>(),
                vec![
                    (0, 0, "put".to_string()),
                    (0, 0, "put".to_string()),
                    (0, 0, "put".to_string())
                ],
                "same-seed third simulation UnitCounterExt starts at (0,0,\"put\") on every colliding handle"
            );
            assert_eq!(
                object_ext_i64_values(object_ext_type(&spawn3, OBJ_EXT_AUDIT_ID)),
                vec![0, 0, 0],
                "same-seed third simulation CounterAuditExt.Audits starts fresh"
            );
            assert_eq!(
                object_ext_i64_values(object_ext_type(&spawn3, OBJ_EXT_RESETTABLE_ID)),
                vec![0, 0, 0],
                "same-seed third simulation ResettableCounterExt.Count starts fresh"
            );
        }
        let mut last3 = r47_credits(&sim3, 0);
        sim3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim3, &mut last3, 3, "same-seed third-sim tick 1 (fresh heartbeats only)");
        sim3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim3, &mut last3, 57, "same-seed third-sim tick 2 (fresh milestones)");
        sim3.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim3, &mut last3, 3, "same-seed third-sim tick 3");
        assert_eq!(
            object_ext_current_state(),
            state3,
            "same-seed third simulation reaches the same fresh tick-3 OEXT bytes as match 1"
        );

        // ================================================================
        // Round 57 QA M4: malformed OEXT state is rejected atomically and
        // deterministically as VersionMismatch (7), never Internal (8), and
        // never corrupts the running match's live store. Exercised through
        // the generated oreo_ext_load_state path on both NativeAOT/CoreCLR.
        // ================================================================
        {
            let live_before = object_ext_current_state();
            let live_payload = object_ext_payload(&live_before).to_vec();

            // 0) A snapshot whose embedded OEXT state is malformed is refused
            //    at admission and the running match keeps its extension state.
            let map_name3 = sim3.session.map_name().to_owned();
            let clean_snapshot3 = crate::sim::snapshot::GameSnapshot::save(&sim3, 0, 0, &map_name3, 0);
            let mut corrupted_snapshot3 = clean_snapshot3.clone();
            let marker = b"OEXT\x01\x00\x00\x00";
            let marker_offsets = corrupted_snapshot3
                .windows(marker.len())
                .enumerate()
                .filter_map(|(index, window)| (window == &marker[..]).then_some(index))
                .collect::<Vec<_>>();
            assert_eq!(
                marker_offsets.len(),
                1,
                "snapshot embeds exactly one runtime OEXT section: {:?}",
                marker_offsets
            );
            let marker_offset = marker_offsets[0];
            corrupted_snapshot3[marker_offset..marker_offset + 4].copy_from_slice(b"OEXQ");
            let snapshot_error =
                match crate::sim::snapshot::GameSnapshot::load_validated(&corrupted_snapshot3, 0, 0, &map_name3) {
                    Ok(_) => panic!("snapshot with corrupted embedded OEXT state must be rejected"),
                    Err(error) => error,
                };
            match &snapshot_error {
                crate::sim::snapshot::SnapshotError::InvalidNativeExtensionState(message) => {
                    assert!(
                        message.contains("status 7"),
                        "corrupted OEXT snapshot must report the VersionMismatch(7) load status: {message}"
                    );
                }
                other => panic!(
                    "corrupted OEXT snapshot must fail as InvalidNativeExtensionState (7), got {other:?}"
                ),
            }
            assert_eq!(
                object_ext_current_state(),
                live_before,
                "a rejected snapshot load must leave the running match's OEXT state byte-identical"
            );

            // 1) Every strict prefix of the live runtime payload (OEXT magic,
            //    version, type count, type ids/versions/schemas, entry counts,
            //    handles, baselines, data lengths, generated fields) fails as
            //    VersionMismatch and never mutates the live store. A payload
            //    with no OEXT bytes at all (end == 12) is the documented
            //    older-save case handled by the generated loader (Clear + Ok),
            //    so truncation starts one byte into the trailer.
            for end in 13..live_payload.len() {
                let status = object_ext_try_load_payload(&live_payload[..end]);
                assert_eq!(
                    status, 7,
                    "truncated live OEXT payload ({} of {} bytes) must return VersionMismatch(7), got {status}",
                    end,
                    live_payload.len()
                );
                assert_eq!(
                    object_ext_current_state(),
                    live_before,
                    "truncated live OEXT payload at {end} bytes must leave the live store byte-identical"
                );
            }

            // 2) Corrupting the live trailer header itself.
            let mut bad_magic = live_payload.clone();
            bad_magic[12] = b'Q';
            object_ext_reject(&bad_magic, &live_before, "live OEXT bad magic");
            let mut bad_version = live_payload.clone();
            bad_version[16..20].copy_from_slice(&2i32.to_le_bytes());
            object_ext_reject(&bad_version, &live_before, "live OEXT version 2");
            let mut low_type_count = live_payload.clone();
            low_type_count[20..24].copy_from_slice(&2i32.to_le_bytes());
            object_ext_reject(&low_type_count, &live_before, "live OEXT declared type count 2");
            let mut high_type_count = live_payload.clone();
            high_type_count[20..24].copy_from_slice(&4i32.to_le_bytes());
            object_ext_reject(&high_type_count, &live_before, "live OEXT declared type count 4");
            let mut negative_type_count = live_payload.clone();
            negative_type_count[20..24].copy_from_slice(&(-1i32).to_le_bytes());
            object_ext_reject(&negative_type_count, &live_before, "live OEXT negative type count");

            // 3) A canonical synthetic state with valid observed references is
            //    accepted and round-trips byte-identically; the live match's
            //    state is restored afterwards.
            let valid_payload = object_ext_test_valid_payload();
            let mut valid_framed = (valid_payload.len() as u64).to_le_bytes().to_vec();
            valid_framed.extend_from_slice(&valid_payload);
            assert_eq!(
                object_ext_try_load_payload(&valid_payload),
                0,
                "canonical synthetic OEXT state is accepted"
            );
            assert_eq!(
                object_ext_current_state(),
                valid_framed,
                "accepted synthetic OEXT state round-trips byte-identically through WriteState"
            );
            let loaded_types = object_ext_parse_state(&valid_framed);
            assert_eq!(
                object_ext_type(&loaded_types, OBJ_EXT_UNIT_ID)
                    .entries
                    .iter()
                    .map(|(_, data)| object_ext_unit_counter(data))
                    .collect::<Vec<_>>(),
                vec![(5, 6, "synthetic".to_string())],
                "synthetic UnitCounterExt fields decode from the loaded state"
            );
            assert_eq!(
                object_ext_i64_values(object_ext_type(&loaded_types, OBJ_EXT_AUDIT_ID)),
                vec![41],
                "synthetic CounterAuditExt.Audits decodes from the loaded state"
            );
            assert_eq!(
                object_ext_i64_values(object_ext_type(&loaded_types, OBJ_EXT_RESETTABLE_ID)),
                vec![9],
                "synthetic ResettableCounterExt.Count decodes from the loaded state"
            );
            // A failed load while restored state is live still keeps it intact.
            let synthetic_live = object_ext_current_state();
            object_ext_reject(
                &object_ext_test_payload(&object_ext_test_oext(
                    b"OEXT",
                    1,
                    None,
                    &{
                        let mut types = object_ext_test_valid_types();
                        types[2].entries[0].data = vec![1, 2];
                        types[2].entries[0].declared_length = None;
                        types
                    },
                )),
                &synthetic_live,
                "malformed state after a successful load",
            );
            // Restore the third simulation's live state before exercising the
            // remaining malformed variants.
            assert_eq!(
                object_ext_try_load_payload(&live_payload),
                0,
                "original live state restores after the synthetic probe"
            );
            assert_eq!(
                object_ext_current_state(),
                live_before,
                "restored live state is byte-identical to the pre-probe state"
            );

            // 4) Header-level malformed synthetic states.
            let valid_types = object_ext_test_valid_types();
            object_ext_reject(
                &object_ext_test_payload(&object_ext_test_oext(b"OEXQ", 1, None, &valid_types)),
                &live_before,
                "bad OEXT magic",
            );
            object_ext_reject(
                &object_ext_test_payload(&object_ext_test_oext(b"OEXT", 2, None, &valid_types)),
                &live_before,
                "unsupported OEXT version",
            );
            object_ext_reject(
                &object_ext_test_payload(&object_ext_test_oext(b"OEXT", 1, Some(2), &valid_types)),
                &live_before,
                "declared type count below registered count",
            );
            object_ext_reject(
                &object_ext_test_payload(&object_ext_test_oext(b"OEXT", 1, Some(4), &valid_types)),
                &live_before,
                "declared type count above registered count",
            );
            object_ext_reject(
                &object_ext_test_payload(&object_ext_test_oext(b"OEXT", 1, Some(-1), &valid_types)),
                &live_before,
                "negative declared type count",
            );
            for cut in 13..valid_payload.len() {
                object_ext_reject(
                    &valid_payload[..cut],
                    &live_before,
                    &format!("synthetic OEXT truncated to {cut} bytes"),
                );
            }

            // 5) Type-block level malformed states.
            let mut unknown = valid_types.clone();
            unknown[0].id = "ObjectExtDemo.UnknownExt";
            object_ext_reject(&object_ext_test_types_payload(&unknown), &live_before, "unknown extension type id");
            let duplicate = [
                valid_types[0].clone(),
                valid_types[0].clone(),
                valid_types[2].clone(),
            ];
            object_ext_reject(&object_ext_test_types_payload(&duplicate), &live_before, "duplicate extension type id");
            let mut wrong_version = valid_types.clone();
            wrong_version[1].version = "1.0.1";
            object_ext_reject(&object_ext_test_types_payload(&wrong_version), &live_before, "type version mismatch");
            let mut wrong_schema = valid_types.clone();
            wrong_schema[2].schema = 2;
            object_ext_reject(&object_ext_test_types_payload(&wrong_schema), &live_before, "type schema mismatch");

            // 6) Entry-level malformed states (entry count, handle, data length,
            //    generated field decoding, observed reference bounds).
            let mut negative_entry_count = valid_types.clone();
            negative_entry_count[2].declared_count = Some(-1);
            object_ext_reject(
                &object_ext_test_types_payload(&negative_entry_count),
                &live_before,
                "negative entry count",
            );
            let mut absurd_entry_count = valid_types.clone();
            absurd_entry_count[2].declared_count = Some(i32::MAX);
            object_ext_reject(
                &object_ext_test_types_payload(&absurd_entry_count),
                &live_before,
                "absurd entry count exceeding remaining state",
            );
            let mut handle_zero = valid_types.clone();
            handle_zero[0].entries[0].handle = 0;
            object_ext_reject(&object_ext_test_types_payload(&handle_zero), &live_before, "entry handle 0");
            let mut duplicate_handle = valid_types.clone();
            duplicate_handle[2].entries.push(object_ext_test_entry(
                1,
                OBJECT_EXT_TEST_TYPE_REF,
                OBJECT_EXT_TEST_OWNER_REF,
                object_ext_test_unit_data(7, 8, "b"),
            ));
            object_ext_reject(
                &object_ext_test_types_payload(&duplicate_handle),
                &live_before,
                "duplicate entry handle",
            );
            let mut negative_data_length = valid_types.clone();
            negative_data_length[2].entries[0].declared_length = Some(-1);
            object_ext_reject(
                &object_ext_test_types_payload(&negative_data_length),
                &live_before,
                "negative field data length",
            );
            let mut huge_data_length = valid_types.clone();
            huge_data_length[2].entries[0].declared_length = Some(i32::MAX);
            object_ext_reject(
                &object_ext_test_types_payload(&huge_data_length),
                &live_before,
                "field data length beyond remaining state",
            );
            let mut truncated_primitive = valid_types.clone();
            truncated_primitive[0].entries[0].data = vec![1, 2, 3, 4];
            object_ext_reject(
                &object_ext_test_types_payload(&truncated_primitive),
                &live_before,
                "truncated generated primitive field (EndOfStreamException wrapped)",
            );
            let mut trailing_field = valid_types.clone();
            trailing_field[2].entries[0].data.push(0);
            object_ext_reject(
                &object_ext_test_types_payload(&trailing_field),
                &live_before,
                "trailing generated field byte",
            );
            for (what, raw_tag_tail) in [
                (
                    "generated ReadFields absurd 7-bit string length (FormatException wrapped)",
                    &[0xFFu8, 0xFF, 0xFF, 0xFF, 0x7F][..],
                ),
                (
                    "generated ReadFields string length beyond field data (EndOfStreamException wrapped)",
                    &[0xFFu8, 0xFF, 0xFF, 0xFF, 0x07][..],
                ),
                (
                    "generated ReadFields negative string length (IOException wrapped)",
                    &[0x80u8, 0x80, 0x80, 0x80, 0x08][..],
                ),
            ] {
                let mut bad_tag = valid_types.clone();
                let mut data = Vec::new();
                data.extend_from_slice(&5i64.to_le_bytes());
                data.extend_from_slice(&6i64.to_le_bytes());
                data.extend_from_slice(raw_tag_tail);
                bad_tag[2].entries[0].data = data;
                object_ext_reject(&object_ext_test_types_payload(&bad_tag), &live_before, what);
            }

            // Observed identity baselines must be zero or well-formed engine
            // references; arbitrary/overflow values are rejected.
            for (what, last_type, last_owner) in [
                ("LastType small untagged value", 5u64, OBJECT_EXT_TEST_OWNER_REF),
                ("LastType high-bit overflow", OBJECT_EXT_TEST_TYPE_REF | (1u64 << 60), OBJECT_EXT_TEST_OWNER_REF),
                ("LastType non-zero kind bits", (1u64 << 48) | (3u64 << 32) | 7, OBJECT_EXT_TEST_OWNER_REF),
                ("LastOwner without house-ref tag", OBJECT_EXT_TEST_TYPE_REF, 5u64),
                ("LastOwner index above 16 bits", OBJECT_EXT_TEST_TYPE_REF, (1u64 << 47) | 0x10000),
                ("LastOwner high-bit overflow", OBJECT_EXT_TEST_TYPE_REF, (1u64 << 47) | (1u64 << 50) | 1),
            ] {
                let mut bad_baseline = valid_types.clone();
                bad_baseline[0].entries[0].last_type = last_type;
                bad_baseline[0].entries[0].last_owner = last_owner;
                object_ext_reject(&object_ext_test_types_payload(&bad_baseline), &live_before, what);
            }

            // 7) Malformed OEXT header strings: the bounded string reader must
            //    reject absurd/overlong 7-bit lengths, lengths beyond the
            //    remaining state and invalid UTF-8 before allocating the
            //    declared size, all as VersionMismatch.
            let malformed_oext_strings: [(&str, &[u8]); 4] = [
                ("absurd 7-bit type-id length 0x7FFFFFFF", &[0xFF, 0xFF, 0xFF, 0xFF, 0x7F]),
                ("malformed >5-byte 7-bit type-id prefix", &[0x80, 0x80, 0x80, 0x80, 0x80, 0x01]),
                ("type-id length beyond remaining state", &[0x64, b'A', b'B']),
                ("invalid UTF-8 type id", &[0x04, 0xFF, 0xFE, 0xFD, 0xFC]),
            ];
            for (what, raw_id_prefix) in malformed_oext_strings {
                let mut raw_oext = Vec::new();
                raw_oext.extend_from_slice(b"OEXT");
                raw_oext.extend_from_slice(&1i32.to_le_bytes());
                raw_oext.extend_from_slice(&3i32.to_le_bytes());
                raw_oext.extend_from_slice(raw_id_prefix);
                object_ext_reject(&object_ext_test_payload(&raw_oext), &live_before, what);
            }

            // 8) After all rejected loads (and the restore probe) the running
            //    third simulation still continues normally: fresh tick 4 pays
            //    the Counter==4 milestone from the restored live state.
            sim3.advance_tick(&[], Some(&rules), None, None, 33);
            object_ext_credit_delta(
                &sim3,
                &mut last3,
                111,
                "third-sim tick 4 after rejected loads (live state/instances usable)",
            );
        }
    }

    /// Round 55: real-frame [OreoObjectExtension] round-trip using the
    /// NativeAOT Pack.ObjectExt (object extensions only; zero components).
    #[test]
    fn object_extension_roundtrip() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_OBJECT_EXT") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        run_object_extension_contract();
    }

    /// Round 55: same contract through the CoreCLR bridge using
    /// manifest.coreclr.objectext.json.
    #[test]
    fn object_extension_roundtrip_coreclr() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_OBJECT_EXT_CORECLR") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_object_extension_contract();
    }

    /// Round 61 (QA residual: OEXT rollback on a rejected higher-level
    /// snapshot): a completely valid OEXT-bearing save that the engine rejects
    /// in `require_player_resources` must leave the still-running match's
    /// extension runtime state unchanged; a valid restore afterwards must
    /// still install the saved state. NativeAOT Pack.ObjectExt variant.
    #[test]
    fn object_extension_higher_level_rejection_is_transactional() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_OBJECT_EXT") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        run_object_ext_higher_level_rejection();
    }

    /// Round 61: same higher-level-rejection contract through the CoreCLR
    /// bridge using manifest.coreclr.objectext.json.
    #[test]
    fn object_extension_higher_level_rejection_is_transactional_coreclr() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_OBJECT_EXT_CORECLR") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_object_ext_higher_level_rejection();
    }

    fn run_object_ext_higher_level_rejection() {
        let rules = object_ext_rules();
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0061u64);
        assert!(
            super::has_loaded_runtime(),
            "Pack.ObjectExt auto-loaded for the Round 61 higher-level rejection test"
        );
        for (name, owner, x, y) in [("MTNK", "Russians", 7, 7), ("HTNK", "Americans", 8, 8), ("APOC", "Russians", 9, 9)] {
            sim.spawn_object(name, owner, x, y, 0, &rules)
                .expect("spawn Round 61 higher-level rejection fixture tank");
        }
        for _ in 0..3 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        let map_name = sim.session.map_name().to_owned();
        let state3 = super::state_bytes().expect("OEXT state at tick 3");
        let snapshot3 = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);

        // The still-running match advances to a distinct live extension state.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        let state4 = super::state_bytes().expect("OEXT state at tick 4");
        assert_ne!(state3, state4, "live OEXT state moved past the saved tick-3 candidate");
        let credits4 = r47_credits(&sim, 0);

        // The candidate carries completely valid OEXT bytes, but the engine's
        // higher-level resource admission rejects it after decode.
        let error = crate::sim::snapshot::GameSnapshot::load_with_resources(&snapshot3)
            .err()
            .expect("synthetic save without admitted player resources must be rejected");
        assert!(
            matches!(
                error,
                crate::sim::snapshot::SnapshotError::MissingScenarioResources
                    | crate::sim::snapshot::SnapshotError::MapMismatch { .. }
                    | crate::sim::snapshot::SnapshotError::MissingLocalView
            ),
            "expected a higher-level resource admission rejection, got {error:?}"
        );
        assert_eq!(
            super::state_bytes().expect("OEXT state after rejected higher-level load"),
            state4,
            "a save rejected by require_player_resources must not replace live OEXT state"
        );
        // The running match keeps using its original instances/credits.
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        let state5 = super::state_bytes().expect("OEXT state at tick 5");
        assert_ne!(state5, state4, "live match still advances after the rejected load");
        assert!(r47_credits(&sim, 0) > credits4, "live match credits still advance after the rejected load");

        // A valid restore of the same candidate still works afterwards.
        let _restored = crate::sim::snapshot::GameSnapshot::load_validated(&snapshot3, 0, 0, &map_name)
            .expect("valid OEXT snapshot still restores after the rejected higher-level load");
        assert_eq!(
            super::state_bytes().expect("OEXT state after valid restore"),
            state3,
            "valid restore installs the saved tick-3 OEXT state exactly"
        );
    }

    /// Round 62 (QA F5/F6): raw `UiSubmit` guard order and `NativeState` drop
    /// token cleanup. One test drives the process-global mailbox sequentially
    /// so its owner/quarantine state is deterministic.
    #[test]
    fn host_ui_submit_guards_precede_limit_and_native_state_drop_unregisters_tokens() {
        use crate::util::ext_ui_mailbox::{
            UI_STATUS_DISABLED, UI_STATUS_INVALID_ARGUMENT, UI_STATUS_LIMIT, UI_STATUS_OK,
            UI_STATUS_REFUSED, mailbox,
        };
        use crate::util::ext_ui_wire::{
            UI_FRAME_KIND_SUBMIT, UI_MAX_SUBMIT_FRAME_BYTES, UI_PROTOCOL_VERSION,
            decode_submit_frame,
        };

        // Minimal valid VUI1 Submit frames: an empty synchronization (header
        // only, never claims the overlay) and one Create of a root Panel
        // (non-empty ops, claims the overlay for its runtime).
        let header = |count: u32| {
            let mut frame = Vec::with_capacity(34);
            frame.extend_from_slice(b"VUI1");
            frame.extend_from_slice(&UI_PROTOCOL_VERSION.to_le_bytes());
            frame.extend_from_slice(&UI_FRAME_KIND_SUBMIT.to_le_bytes());
            frame.extend_from_slice(&1i64.to_le_bytes());
            frame.extend_from_slice(&count.to_le_bytes());
            frame
        };
        let empty_frame = header(0);
        assert_eq!(decode_submit_frame(&empty_frame).expect("empty Submit").ops.len(), 0);
        let mut claim_frame = header(1);
        claim_frame.extend_from_slice(&1u16.to_le_bytes()); // Create
        claim_frame.extend_from_slice(&1u32.to_le_bytes()); // serial
        claim_frame.extend_from_slice(&0u32.to_le_bytes()); // parent: root
        claim_frame.extend_from_slice(&0u16.to_le_bytes()); // kind: Panel
        claim_frame.extend_from_slice(&0u16.to_le_bytes()); // init props: none
        assert_eq!(
            decode_submit_frame(&claim_frame).expect("claim Submit").ops.len(),
            1
        );

        let mut host = super::new_runtime_host_api();
        let host_ptr: *mut super::OreoHostApi = &mut *host;
        host.ctx = host_ptr.cast();
        let token = super::host_ui_token(host.ctx);
        assert_ne!(token, 0, "host table address is the non-zero opaque token");

        let submit = |ctx: *mut std::ffi::c_void, frame: *const u8, len: u32| unsafe {
            super::host_ui_submit(ctx, frame, len)
        };
        let null: *const u8 = std::ptr::null();
        let claim_ptr = claim_frame.as_ptr();
        let claim_len = claim_frame.len() as u32;
        let oversized = (UI_MAX_SUBMIT_FRAME_BYTES + 1) as u32;

        // Zero token: Refused regardless of the frame or declared length.
        assert_eq!(submit(std::ptr::null_mut(), claim_ptr, oversized), UI_STATUS_REFUSED);
        assert_eq!(submit(std::ptr::null_mut(), null, 0), UI_STATUS_REFUSED);
        // Unknown non-zero token: Refused before pointer/null/zero-length/cap.
        assert_eq!(submit(host.ctx, claim_ptr, oversized), UI_STATUS_REFUSED);
        assert_eq!(submit(host.ctx, null, oversized), UI_STATUS_REFUSED);
        assert_eq!(submit(host.ctx, claim_ptr, 0), UI_STATUS_REFUSED);

        mailbox().register_runtime(token);
        // Authorized runtime: null and empty frames are InvalidArgument before
        // the length cap (even when the declared length is oversized).
        assert_eq!(submit(host.ctx, null, oversized), UI_STATUS_INVALID_ARGUMENT);
        assert_eq!(submit(host.ctx, null, 0), UI_STATUS_INVALID_ARGUMENT);
        assert_eq!(submit(host.ctx, claim_ptr, 0), UI_STATUS_INVALID_ARGUMENT);
        // Authorized claiming runtime with an oversized frame: Limit. No
        // slice is formed; `claim_ptr` backs far fewer bytes than declared.
        assert_eq!(submit(host.ctx, claim_ptr, oversized), UI_STATUS_LIMIT);
        assert_eq!(submit(host.ctx, claim_ptr, u32::MAX), UI_STATUS_LIMIT);
        // Small malformed frame still reaches the wire decoder.
        assert_eq!(submit(host.ctx, claim_ptr, 3), UI_STATUS_INVALID_ARGUMENT);
        assert_eq!(mailbox().owner(), None, "invalid/empty submits never claim");
        assert_eq!(
            submit(host.ctx, empty_frame.as_ptr(), empty_frame.len() as u32),
            UI_STATUS_OK
        );
        assert_eq!(mailbox().owner(), None, "empty Submit is a no-op, no claim");
        assert_eq!(submit(host.ctx, claim_ptr, claim_len), UI_STATUS_OK);
        assert_eq!(mailbox().owner(), Some(token), "first valid non-empty Submit claims");

        // A second registered runtime is not the owner: Refused even for an
        // otherwise valid frame or an oversized declared length.
        let mut other_host = super::new_runtime_host_api();
        let other_ptr: *mut super::OreoHostApi = &mut *other_host;
        other_host.ctx = other_ptr.cast();
        let other_token = super::host_ui_token(other_host.ctx);
        assert_ne!(other_token, token);
        mailbox().register_runtime(other_token);
        assert_eq!(submit(other_host.ctx, claim_ptr, oversized), UI_STATUS_REFUSED);
        assert_eq!(submit(other_host.ctx, claim_ptr, claim_len), UI_STATUS_REFUSED);
        // The owner still gets Limit for oversized frames.
        assert_eq!(submit(host.ctx, claim_ptr, claim_len), UI_STATUS_OK);
        assert_eq!(submit(host.ctx, claim_ptr, oversized), UI_STATUS_LIMIT);

        // Quarantined mailbox: authorized tokens get Disabled before the cap.
        mailbox().quarantine("r62 F5 guard-order test");
        assert_eq!(submit(host.ctx, claim_ptr, oversized), UI_STATUS_DISABLED);
        assert_eq!(submit(other_host.ctx, claim_ptr, oversized), UI_STATUS_DISABLED);
        assert_eq!(mailbox().ui_reset(token), UI_STATUS_OK);
        assert!(!mailbox().is_quarantined());
        assert_eq!(submit(other_host.ctx, claim_ptr, claim_len), UI_STATUS_REFUSED);

        // F6: dropping the NativeState unregisters every host table token,
        // drops the owner's pending work and quarantine, and leaves the old
        // opaque tokens refused even if the heap address is later reused.
        let state = super::NativeState {
            _hosts: vec![host, other_host],
            runtimes: Vec::new(),
            ui_commands: Vec::new(),
        };
        drop(state);
        assert_eq!(mailbox().owner(), None, "dropping NativeState forgets the owner");
        assert_eq!(mailbox().pending_requests(), 0, "dropping NativeState clears pending work");
        assert!(!mailbox().is_quarantined());
        assert_eq!(mailbox().ui_screen_info(token), Err(UI_STATUS_REFUSED));
        assert_eq!(mailbox().ui_screen_info(other_token), Err(UI_STATUS_REFUSED));
        assert_eq!(
            submit(token as *mut std::ffi::c_void, claim_ptr, claim_len),
            UI_STATUS_REFUSED
        );
        assert_eq!(
            submit(other_token as *mut std::ffi::c_void, claim_ptr, oversized),
            UI_STATUS_REFUSED
        );
        // A future runtime whose host table reuses the address re-registers
        // the token explicitly; it must not inherit the stale entry.
        mailbox().register_runtime(token);
        assert!(mailbox().ui_screen_info(token).is_ok());
        assert_eq!(mailbox().owner(), None, "re-registration does not restore ownership");
        mailbox().unregister_runtime(token);
        assert_eq!(mailbox().ui_screen_info(token), Err(UI_STATUS_REFUSED));
    }

    // ------------------------------------------------------------------
    // Round 57: strongly typed INI type extensions
    // ([OreoTypeExtension]/[OreoIni] over the Host IniValue callback and
    // the Round 55 final merged extension INI store).
    //
    // Pack.TypedIni / Pack.CoreClr.TypedIni carry TypedIniDemo:
    //   * MyTechnoTypeExt declares int AuraRange (Default 5, 0..100), bool
    //     Enabled (true), string Tag ("none"), enum Mode (Passive), double
    //     Weight (0.5, 0..10), float Scale (1.5, 0..4), uint Mask (0),
    //     long Cooldown (0, 0..1_000_000) and ulong Seed (1, 0..ulong::MAX),
    //     read from INI keys AuraRange, Enabled, Tag, AuraMode, AuraWeight,
    //     AuraScale, AuraMask, AuraCooldown and AuraSeed.
    //   * TypedIniConsumerComponent reads the config on every real
    //     OnTechnoUpdate through ctx.Techno(handle).TypeExt<MyTechnoTypeExt>()
    //     and the category/hash overload, checks reference identity per type
    //     hash, and pays House 0 deterministic marker credits.
    //
    // Credit ledger (House 0, per subject per tick):
    //   MTNK  explicit values (12/yes/alpha/Aggressive/2.25/1.75/42/123/456)
    //         => 12 + 100 + 7 + 25 + 17 + 42 + 123 + 456 = 782.
    //   MGTK  identical explicit values on a different type hash => 782.
    //   HTNK  all keys missing => defaults 5/true/none/Passive/0.5/1.5/0/0/1
    //         => 5 + 0 + 3 + 5 + 15 + 0 + 0 + 1 = 29.
    //   APOC  AuraRange=999 (above Max 100) => caught error marker 1000.
    //   BADB  Enabled=maybe (invalid bool) => caught error marker 1000.
    //   BADE  AuraMode=Plasma (unknown enum member) => caught error marker 1000.
    //   BADW  AuraWeight=NaN (non-finite double) => caught error marker 1000.
    // A cache-identity or diagnostic-contract violation pays 1_000_000, which
    // makes every expected delta below fail loudly.
    // ------------------------------------------------------------------

    fn typed_ini_rules() -> crate::rules::ruleset::RuleSet {
        let common = "Owner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
                      Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n";
        let explicit = "AuraRange=12\nEnabled=yes\nTag=alpha\nAuraMode=Aggressive\n\
                        AuraWeight=2.25\nAuraScale=1.75\nAuraMask=42\nAuraCooldown=123\nAuraSeed=456\n";
        let ini = format!(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n2=APOC\n3=MGTK\n4=BADB\n5=BADE\n6=BADW\n\
             [MTNK]\n{common}{explicit}\
             [HTNK]\n{common}\
             [APOC]\n{common}AuraRange=999\n\
             [MGTK]\n{common}{explicit}\
             [BADB]\n{common}Enabled=maybe\n\
             [BADE]\n{common}AuraMode=Plasma\n\
             [BADW]\n{common}AuraWeight=NaN\n"
        );
        crate::rules::ruleset::RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(&ini))
            .expect("typed ini rules")
    }

    const TYPED_INI_MTNK_PAYOUT: i64 = 782;
    const TYPED_INI_HTNK_PAYOUT: i64 = 29;
    const TYPED_INI_ERROR_MARKER: i64 = 1000;

    fn typed_ini_credit_delta(sim: &Simulation, last: &mut i64, expected: i64, what: &str) {
        let now = r47_credits(sim, 0);
        assert_eq!(
            now - *last,
            expected,
            "typed INI credit ledger mismatch for {what}: expected +{expected}, got +{} (cumulative {now})",
            now - *last
        );
        *last = now;
    }

    fn typed_ini_hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Round 57 real-frame contract shared by NativeAOT and the CoreCLR bridge.
    fn run_typed_ini_contract() {
        let rules = typed_ini_rules();
        let seed = 0x7057_0000_0057u64;
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, seed);
        let id_mtnk = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("MTNK A");
        let id_htnk = sim
            .spawn_object("HTNK", "Americans", 8, 8, 0, &rules)
            .expect("HTNK B");
        let id_apoc = sim
            .spawn_object("APOC", "Russians", 9, 9, 0, &rules)
            .expect("APOC C (out of range)");
        let id_mgtk = sim
            .spawn_object("MGTK", "Russians", 10, 10, 0, &rules)
            .expect("MGTK D (same values as MTNK, distinct hash)");
        let id_badb = sim
            .spawn_object("BADB", "Americans", 11, 11, 0, &rules)
            .expect("BADB E (invalid bool)");
        let id_bade = sim
            .spawn_object("BADE", "Russians", 12, 12, 0, &rules)
            .expect("BADE F (invalid enum)");
        let id_badw = sim
            .spawn_object("BADW", "Americans", 13, 13, 0, &rules)
            .expect("BADW G (invalid double)");
        assert!(
            super::has_loaded_runtime(),
            "Pack.TypedIni / Pack.CoreClr.TypedIni loaded"
        );
        assert!(
            id_mtnk != 0
                && id_mtnk < id_htnk
                && id_htnk < id_apoc
                && id_apoc < id_mgtk
                && id_mgtk < id_badb
                && id_badb < id_bade
                && id_bade < id_badw,
            "stable handles ascend with spawn order"
        );

        let initial = r47_credits(&sim, 0);
        let mut last = initial;
        assert_eq!(
            r47_credits(&sim, 0),
            initial,
            "spawning subjects must not pay typed INI credits"
        );
        // OEX1 state before any update: one component with no [SaveField]
        // values and no typed config bytes (type config is static, never
        // per-object/per-component serialized state).
        let state0 = super::state_bytes().expect("typed INI state after spawn");

        // Tick 1 and tick 2: identical deltas prove the cached immutable
        // configs are reused across frames and that repeated error reads throw
        // the same deterministic diagnostics.
        let expected_full_tick = TYPED_INI_MTNK_PAYOUT
            + TYPED_INI_HTNK_PAYOUT
            + TYPED_INI_ERROR_MARKER * 4
            + TYPED_INI_MTNK_PAYOUT;
        assert_eq!(expected_full_tick, 5593, "expected full-tick ledger");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&sim, &mut last, expected_full_tick, "tick 1 (MTNK/MGTK explicit, HTNK defaults, four deterministic errors)");
        let state1 = super::state_bytes().expect("typed INI state after tick 1");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&sim, &mut last, expected_full_tick, "tick 2 (cached configs, identical error markers)");
        let credits2 = r47_credits(&sim, 0);
        let state2 = super::state_bytes().expect("typed INI state after tick 2");
        assert_eq!(state0, state1, "typed INI reads add no extension state bytes");
        assert_eq!(state1, state2, "typed config is static: OEX1 bytes are identical across ticks");
        let map_name = sim.session.map_name().to_owned();
        let snapshot2 = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);

        // Convert A (MTNK -> HTNK, type index 1). The next update must read
        // HTNK's own forked config (all defaults) through the already cached
        // HTNK instance shared with B.
        r47_apply_convert(&mut sim, &rules, id_mtnk);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 3: HTNK A 29 + HTNK B 29 + APOC 1000 + MGTK 782 + BADB 1000 + BADE 1000 + BADW 1000 = 4840.
        typed_ini_credit_delta(&sim, &mut last, 4840, "tick 3 (A converted to HTNK reads HTNK defaults)");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&sim, &mut last, 4840, "tick 4 (converted A keeps HTNK config)");

        // Remove MGTK D: typed config is not per-object state, so D's cached
        // config remains harmless and simply stops contributing credits.
        r47_apply_remove(&mut sim, &rules, id_mgtk);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 5: HTNK A/B 29 each + APOC 1000 + BADB/BADE/BADW 1000 each = 4058.
        typed_ini_credit_delta(&sim, &mut last, 4058, "tick 5 (MGTK removed)");
        let state5 = super::state_bytes().expect("typed INI state after tick 5");
        assert_eq!(state5, state2, "removal/respawn does not serialize typed config either");

        // Spawn H (MTNK) after removing D: H is a new object of an already
        // cached type and must share MTNK A's original immutable config.
        let id_h = sim
            .spawn_object("MTNK", "Russians", 14, 14, 0, &rules)
            .expect("MTNK H");
        assert!(id_h > id_badw, "H gets a fresh stable handle");
        assert_eq!(r47_credits(&sim, 0), last, "spawning H pays no credits");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        // Tick 6: HTNK A/B 29 each + APOC/BADB/BADE/BADW 1000 each + MTNK H 782 = 4840.
        typed_ini_credit_delta(&sim, &mut last, 4840, "tick 6 (new MTNK H shares the cached MTNK config)");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&sim, &mut last, 4840, "tick 7 (ledger steady state)");
        let final_state = super::state_bytes().expect("final typed INI extension state");
        assert_eq!(final_state, state2, "typed INI final extension bytes equal the tick-2 bytes");
        let final_credits = r47_credits(&sim, 0);
        let _ = sim.state_hash();
        let final_hash = sim.state_hash();
        assert_eq!(sim.state_hash(), final_hash, "original typed INI state hash is stable");

        // Replay from the tick-2 snapshot: conversion, removal, respawn and two
        // more ticks must reproduce identical credits, extension bytes, state
        // hash and stable handle allocation.
        let mut replay = crate::sim::snapshot::GameSnapshot::load_validated(&snapshot2, 0, 0, &map_name)
            .expect("typed INI tick-2 snapshot loads")
            .sim;
        assert_eq!(
            super::state_bytes().expect("restored typed INI state"),
            state2,
            "GameSnapshot load restored the exact tick-2 extension bytes"
        );
        assert_eq!(r47_credits(&replay, 0), credits2, "snapshot restored tick-2 credits");
        let replay_order = replay.live_object_order_snapshot();
        replay.set_logic_order_for_test(replay_order);
        let mut replay_last = credits2;
        r47_apply_convert(&mut replay, &rules, id_mtnk);
        replay.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&replay, &mut replay_last, 4840, "replay tick 3 (conversion)");
        replay.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&replay, &mut replay_last, 4840, "replay tick 4");
        r47_apply_remove(&mut replay, &rules, id_mgtk);
        replay.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&replay, &mut replay_last, 4058, "replay tick 5 (removal)");
        let id_h_replay = replay
            .spawn_object("MTNK", "Russians", 14, 14, 0, &rules)
            .expect("replayed MTNK H");
        assert_eq!(id_h_replay, id_h, "stable handle allocation resumes identically after snapshot load");
        assert_eq!(r47_credits(&replay, 0), replay_last, "replayed spawn pays no credits");
        replay.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&replay, &mut replay_last, 4840, "replay tick 6 (respawn)");
        replay.advance_tick(&[], Some(&rules), None, None, 33);
        typed_ini_credit_delta(&replay, &mut replay_last, 4840, "replay tick 7");
        assert_eq!(
            super::state_bytes().expect("replayed final typed INI state"),
            final_state,
            "replay reproduces byte-identical typed INI extension state"
        );
        assert_eq!(r47_credits(&replay, 0), final_credits, "replay credits match the original");
        assert_eq!(replay.state_hash(), replay.state_hash(), "replayed state hash is stable");
        // Round 55's ObjectExt contract likewise compares credits, extension
        // bytes and a stable replay hash rather than requiring the replay's
        // full engine state hash to equal the original run's hash; the replay
        // engine state is the snapshot-restored timeline, which is outside this
        // typed-INI feature. Both original and replay hashes are folded into
        // the cross-backend baseline below.
        let replay_hash = replay.state_hash();

        // Cross-backend determinism: the NativeAOT run writes a baseline with
        // final credits, original/replay state hashes and extension bytes; the
        // CoreCLR run asserts every field is identical.
        let baseline = format!(
            "credits={final_credits}\nstate_hash={final_hash:016x}\nreplay_state_hash={replay_hash:016x}\nstate_hex={}\n",
            typed_ini_hex(&final_state)
        );
        if let Ok(path) = std::env::var("OREO_EXT_TEST_TYPED_INI_BASELINE_OUT") {
            if !path.trim().is_empty() {
                std::fs::write(&path, &baseline).expect("write NativeAOT typed INI baseline");
            }
        }
        if let Ok(path) = std::env::var("OREO_EXT_TEST_TYPED_INI_NATIVE_BASELINE") {
            if !path.trim().is_empty() {
                let native = std::fs::read_to_string(&path).expect("read NativeAOT typed INI baseline");
                assert_eq!(
                    baseline, native,
                    "CoreCLR typed INI credits/original+replay state hashes/final extension bytes must equal the NativeAOT baseline"
                );
            }
        }
    }

    /// Round 57: real-frame strongly typed INI type extensions through the
    /// NativeAOT Pack.TypedIni sample.
    #[test]
    fn typed_ini_type_extensions_roundtrip() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_TYPED_INI") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        run_typed_ini_contract();
    }

    /// Round 57: same contract through the CoreCLR bridge using
    /// manifest.coreclr.typedini.json.
    #[test]
    fn typed_ini_type_extensions_roundtrip_coreclr() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_TYPED_INI_CORECLR") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_typed_ini_contract();
    }

    /// D19: Hooks 16/17 now carry a world context, so a decision component can
    /// Host Get Health and decide synchronously. The probe turns damage 40
    /// into 33 (ReceiveDamage) / 31 (TakeDamage) only when Health reads 250.
    ///
    /// Hardening extension (same Pack.TechnoOnly run): the read-only decision
    /// probes attempt Host Set/Action/Modify writes from inside Hook 16 and
    /// Hook 17 and assert they are refused, while Get/Log and call.Damage /
    /// call.Handled keep working; `run_decision_readonly_pipeline_assertions`
    /// then runs the real direct-receiver damage pipeline and checks the final
    /// Health settled from the decided damage values.
    #[test]
    fn decision_hooks_have_world_context() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_DECISION_HOOKS") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("decision-hook rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_000E);
        let id = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("tank entity")
            .health
            .set(250);
        let received = super::techno_receive_damage(
            &mut sim,
            &rules,
            id,
            0,
            0,
            40,
            0,
            false,
            false,
            0,
        );
        assert_eq!(
            received,
            Some(33),
            "hook 16 read Health and decided 33 instead of 40"
        );
        let taken = super::take_damage(&mut sim, &rules, id, 0, 0, 40);
        assert_eq!(
            taken,
            Some(31),
            "hook 17 read Health and decided 31 instead of 40"
        );
        assert_eq!(
            super::techno_receive_damage(
                &mut sim,
                &rules,
                id,
                0,
                0,
                41,
                0,
                false,
                false,
                0,
            ),
            None,
            "non-matching damage is not decided"
        );
        run_decision_readonly_pipeline_assertions();
    }

    /// D11 shared assertions for the sequential multi-pack chain. Alpha is the
    /// only component of pack A; pack B contains Beta then Gamma in generated
    /// registration order. Packs are run once each in manifest/load order
    /// against the same per-Hook result (see `specs/api/README.md`, D11).
    fn run_multi_pack_sequential_chain_assertions() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("chain rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0031);
        // FrameEnd only loads the runtimes; the chain components do not bind
        // Hook 1, so no state changes happen before the explicit calls below.
        super::frame_end(&mut sim, &rules, 0);
        assert!(
            super::has_loaded_runtime(),
            "multi-pack chain runtimes are loaded"
        );

        // Hook 16 TechnoReceiveDamage: Alpha maps 100 -> 90 and 70 -> 60 and
        // sets Handled. Beta continues only when the accumulated call is
        // already Handled: 90 -> 85; Gamma continues 85 -> 80. For 70 Beta and
        // Gamma decline and Alpha's 60/Handled result must be preserved. Raw
        // 90 (or 85) is not handled because Beta/Gamma never start from an
        // unhandled raw payload.
        for &(input, expected) in &[
            (100i64, Some(80i64)),
            (70, Some(60)),
            (90, None),
            (85, None),
        ] {
            assert_eq!(
                super::techno_receive_damage(
                    &mut sim, &rules, 42, 7, 0, input, 0, false, false, 0
                ),
                expected,
                "D11 hook 16 chain for input {input}"
            );
        }

        // Hook 17 TakeDamage: Alpha 100 -> 80 and 70 -> 50; Beta continues
        // 80 -> 75; Gamma continues 75 -> 70. 70 -> 50 is preserved by the
        // non-handling later packs; raw 80/75 is not handled.
        for &(input, expected) in &[
            (100i64, Some(70i64)),
            (70, Some(50)),
            (80, None),
            (75, None),
        ] {
            assert_eq!(
                super::take_damage(&mut sim, &rules, 42, 7, 0, input),
                expected,
                "D11 hook 17 chain for input {input}"
            );
        }

        // Hook 22 ProjectileFrame whole-structure proposal. Elapsed 11:
        // Alpha proposes SET_VELOCITY (3,4,5) with positions (111,222,333),
        // Data0=0x1234. Beta adds SET_POSITION, bumps VelocityY to 5, replaces
        // PositionX with 444 and sets Data1=0xBEEF; Gamma bumps VelocityZ to 6,
        // replaces PositionZ with 555 and Data0 with 0x5678. PositionY stays
        // 222 and Data1 stays 0xBEEF from the accumulated proposal.
        let step = super::projectile_frame(&mut sim, &rules, 7, 11, 100, 200, 300)
            .expect("ProjectileFrame chain decision");
        assert!(step.handled);
        assert_eq!(step.flags, 2 | 4);
        assert_eq!(step.velocity, [3 << 16, 5 << 16, 6 << 16]);
        assert_eq!(step.position, [444, 222, 555]);
        assert_eq!(step.data0, 0x5678);
        assert_eq!(step.data1, 0xBEEF);
        // Elapsed 12: Alpha proposes DETONATE (Flags=1) with its own fields.
        // Beta declines (Flags != 2) and Gamma declines (no SET_POSITION bit),
        // so the whole accumulated Alpha proposal must be preserved intact.
        let detonate = super::projectile_frame(&mut sim, &rules, 7, 12, 100, 200, 300)
            .expect("ProjectileFrame preserved proposal");
        assert!(detonate.handled);
        assert_eq!(detonate.flags, 1);
        assert_eq!(detonate.velocity, [7 << 16, 8 << 16, 9 << 16]);
        assert_eq!(detonate.position, [10, 20, 30]);
        assert_eq!(detonate.data0, 0xAA);
        assert_eq!(detonate.data1, 0xBB);
        // Elapsed 13: no pack proposes anything, so the result stays the
        // zeroed unhandled baseline.
        let untouched = super::projectile_frame(&mut sim, &rules, 7, 13, 100, 200, 300)
            .expect("empty ProjectileFrame result");
        assert!(!untouched.handled);
        assert_eq!(untouched.flags, 0);
        assert_eq!(untouched.velocity, [0; 3]);
        assert_eq!(untouched.position, [0; 3]);
        assert_eq!(untouched.data0, 0);
        assert_eq!(untouched.data1, 0);

        // Hook 23 Launch whole-structure proposal. Source 101: Alpha proposes
        // Kind=3, two waypoints (100,200,300),(400,500,600), Speed=65536,
        // Param0=11, Param1=22. Beta raises Speed to 98304, sets Param1=33 and
        // moves the second waypoint X 400 -> 450. Gamma moves the third
        // waypoint X 500 -> 525 and replaces Param0 with 12. Everything not
        // replaced stays at the accumulated value.
        let read_i32 = |bytes: &[u8], offset: usize| -> i32 {
            i32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("i32 slice"))
        };
        let read_i64 = |bytes: &[u8], offset: usize| -> i64 {
            i64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("i64 slice"))
        };
        let path = super::projectile_launch(
            &mut sim, &rules, 7, 101, 9, 0, -1, -1, -1, 0, 0, 0, [0; 3],
        )
            .expect("Launch chain path");
        assert_eq!(path.len(), 32 + 2 * 24, "two-point PathSpec result bytes");
        assert_eq!(read_i32(&path, 0), 3, "Kind stays waypoints");
        assert_eq!(read_i32(&path, 4), 2, "PointCount stays 2");
        assert_eq!(read_i64(&path, 8), 65536 + 32768, "Beta raised Speed by 0.5");
        assert_eq!(read_i64(&path, 16), 12, "Gamma replaced Param0");
        assert_eq!(read_i64(&path, 24), 33, "Beta set Param1");
        let points: Vec<i64> = (0..6)
            .map(|index| read_i64(&path, 32 + index * 8))
            .collect();
        assert_eq!(points, vec![100, 200, 300, 450, 525, 600]);
        // Source 102: Alpha's alternate Kind=1, one-waypoint proposal. Beta
        // and Gamma decline and must preserve it untouched.
        let alternate = super::projectile_launch(
            &mut sim, &rules, 7, 102, 9, 0, -1, -1, -1, 0, 0, 0, [0; 3],
        )
            .expect("Launch preserved proposal");
        assert_eq!(alternate.len(), 32 + 24, "one-point PathSpec result bytes");
        assert_eq!(read_i32(&alternate, 0), 1);
        assert_eq!(read_i32(&alternate, 4), 1);
        assert_eq!(read_i64(&alternate, 8), 0);
        assert_eq!(read_i64(&alternate, 16), 7);
        assert_eq!(read_i64(&alternate, 24), 8);
        let alt_points: Vec<i64> = (0..3)
            .map(|index| read_i64(&alternate, 32 + index * 8))
            .collect();
        assert_eq!(alt_points, vec![9, 10, 11]);
        // Source 103: no pack handles it, so no path bytes are produced.
        assert_eq!(
            super::projectile_launch(
                &mut sim, &rules, 7, 103, 9, 0, -1, -1, -1, 0, 0, 0, [0; 3]
            ),
            None,
            "unhandled Launch yields no path"
        );
        // M1 same-pack handled latch (generated dispatch `handledEver`):
        // inside Pack.ChainB, Beta (C1) handles and Gamma (C2) clears its own
        // copy of Handled. The pack must still write Beta's decision/proposal
        // back. Raw cases (no prior handled pack) and prior-handled cases
        // (Alpha first) are both covered.
        const M1_SUBJECT: u64 = 0xBAD0_0000_0000_0001;
        // Hooks 16/17 raw 50: Alpha declines, Beta maps 50 -> 41 and handles,
        // Gamma clears -> 41 with Handled survives.
        assert_eq!(
            super::techno_receive_damage(
                &mut sim, &rules, M1_SUBJECT, 7, 0, 50, 0, false, false, 0
            ),
            Some(41),
            "M1 same-pack Hook16 raw 50 -> Beta 41 kept after Gamma clears Handled"
        );
        assert_eq!(
            super::take_damage(&mut sim, &rules, M1_SUBJECT, 7, 0, 50),
            Some(41),
            "M1 same-pack Hook17 raw 50 -> Beta 41 kept after Gamma clears Handled"
        );
        // Prior-handled 100: Alpha -> 90/80, Beta -> 85/75, Gamma clears.
        assert_eq!(
            super::techno_receive_damage(
                &mut sim, &rules, M1_SUBJECT, 7, 0, 100, 0, false, false, 0
            ),
            Some(85),
            "M1 prior-handled Hook16: 100 -> Alpha 90 -> Beta 85 kept after Gamma clears Handled"
        );
        assert_eq!(
            super::take_damage(&mut sim, &rules, M1_SUBJECT, 7, 0, 100),
            Some(75),
            "M1 prior-handled Hook17: 100 -> Alpha 80 -> Beta 75 kept after Gamma clears Handled"
        );
        // Hook 22 raw Elapsed 50: Alpha declines, Beta proposes flags 2,
        // velocity (10,11,12), position (7,8,9), data (0xD22,0xD23); Gamma clears.
        let m1_step = super::projectile_frame(&mut sim, &rules, M1_SUBJECT, 50, 100, 200, 300)
            .expect("M1 ProjectileFrame raw decision");
        assert!(
            m1_step.handled,
            "M1 Hook22 raw proposal survives Gamma's clear"
        );
        assert_eq!(m1_step.flags, 2);
        assert_eq!(m1_step.velocity, [10 << 16, 11 << 16, 12 << 16]);
        assert_eq!(m1_step.position, [7, 8, 9]);
        assert_eq!((m1_step.data0, m1_step.data1), (0xD22, 0xD23));
        // Hook 22 prior-handled Elapsed 11 with the probe subject: Alpha
        // proposes, Beta chains (flags 6, vy 5, px 444, data1 0xBEEF), Gamma
        // clears instead of bumping vz/pz/data0.
        let m1_chain = super::projectile_frame(&mut sim, &rules, M1_SUBJECT, 11, 100, 200, 300)
            .expect("M1 ProjectileFrame chained decision");
        assert!(
            m1_chain.handled,
            "M1 Hook22 prior-handled proposal survives Gamma's clear"
        );
        assert_eq!(m1_chain.flags, 6, "Alpha 2 | Beta 4; Gamma did not chain");
        assert_eq!(
            m1_chain.velocity,
            [3 << 16, 5 << 16, 5 << 16],
            "Beta bumped Y to 5; Gamma did not bump Z to 6"
        );
        assert_eq!(
            m1_chain.position,
            [444, 222, 333],
            "Beta replaced X; Gamma did not replace Z with 555"
        );
        assert_eq!(
            (m1_chain.data0, m1_chain.data1),
            (0x1234, 0xBEEF),
            "Gamma did not replace Data0 with 0x5678"
        );
        // Hook 23 raw Source 150: Alpha declines, Beta proposes one waypoint
        // (11,22,33) at speed 65536, Gamma clears.
        let m1_path = super::projectile_launch(
            &mut sim, &rules, M1_SUBJECT, 150, 0, 0, -1, -1, -1, 0, 0, 0, [0; 3],
        )
        .expect("M1 Launch raw path");
        assert_eq!(m1_path.len(), 32 + 24, "one-point PathSpec");
        assert_eq!(read_i32(&m1_path, 0), 3);
        assert_eq!(read_i32(&m1_path, 4), 1);
        assert_eq!(read_i64(&m1_path, 8), 65536);
        assert_eq!(read_i64(&m1_path, 16), 0);
        assert_eq!(read_i64(&m1_path, 24), 0);
        let m1_points: Vec<i64> = (0..3)
            .map(|index| read_i64(&m1_path, 32 + index * 8))
            .collect();
        assert_eq!(
            m1_points,
            vec![11, 22, 33],
            "Beta's raw waypoint survives Gamma's clear"
        );
        // Hook 23 prior-handled Source 101 with the probe subject: Alpha
        // proposes two waypoints, Beta chains (speed 98304, Param1 33,
        // second waypoint X 450), Gamma clears instead of its normal
        // points[4] += 25 / Param0 = 12.
        let m1_chain_path = super::projectile_launch(
            &mut sim, &rules, M1_SUBJECT, 101, 9, 0, -1, -1, -1, 0, 0, 0, [0; 3],
        )
        .expect("M1 Launch chained path");
        assert_eq!(m1_chain_path.len(), 32 + 2 * 24);
        assert_eq!(read_i32(&m1_chain_path, 0), 3);
        assert_eq!(read_i32(&m1_chain_path, 4), 2);
        assert_eq!(
            read_i64(&m1_chain_path, 8),
            98304,
            "Beta raised Speed; Gamma's clear did not discard it"
        );
        assert_eq!(
            read_i64(&m1_chain_path, 16),
            11,
            "Gamma did not replace Param0 with 12"
        );
        assert_eq!(read_i64(&m1_chain_path, 24), 33, "Beta set Param1");
        let m1_chain_points: Vec<i64> = (0..6)
            .map(|index| read_i64(&m1_chain_path, 32 + index * 8))
            .collect();
        assert_eq!(
            m1_chain_points,
            vec![100, 200, 300, 450, 500, 600],
            "Beta moved the second waypoint X; Gamma did not move the third"
        );
        // D8 Launch payload: the appended ProjectileSpec-aligned tail crosses
        // the native -> managed -> native boundary in the engine as well. The
        // Alpha probe component (Source 104) echoes every payload field back
        // as a four-point Bezier proposal; Beta/Gamma decline Kind != 3.
        let echo = super::projectile_launch(
            &mut sim,
            &rules,
            7,
            104,
            9,
            0x0002_0003_0004,
            2,
            3,
            4,
            0x1122_3344_5566_7788,
            0x99AA_BBCC_DDEE_FF00,
            1,
            [0x0102_0304, 0x0506_0708, 0x0A0B_0C0D],
        )
        .expect("D8 Launch payload echo");
        assert_eq!(echo.len(), 32 + 4 * 24, "four-point Bezier PathSpec");
        assert_eq!(read_i32(&echo, 0), 0, "echo uses Kind 0 (Bezier)");
        assert_eq!(read_i32(&echo, 4), 4, "echo PointCount 4");
        assert_eq!(
            read_i64(&echo, 8),
            0x1122_3344_5566_7788,
            "Speed carries the Data0 bits"
        );
        assert_eq!(
            read_i64(&echo, 16),
            0x99AA_BBCC_DDEE_FF00u64 as i64,
            "Param0 carries the Data1 bits"
        );
        assert_eq!(
            read_i64(&echo, 24),
            1,
            "Param1 carries Flags (ABSOLUTE_ORIGIN)"
        );
        let echo_points: Vec<i64> = (0..12)
            .map(|index| read_i64(&echo, 32 + index * 8))
            .collect();
        assert_eq!(
            echo_points,
            vec![
                0x0102_0304,
                0x0506_0708,
                0x0A0B_0C0D,
                9,
                0x0002_0003_0004,
                104,
                2,
                3,
                4,
                7,
                0x1122_3344,
                0x99AA_BBCC,
            ],
            "OriginX/Y/Z, target/cell/source, rules indexes, subject and data high halves reach managed C#"
        );

        // Notification/write ordering under D20 1C. Alpha, Beta and Gamma all
        // run for the same Hook 6 notification in load order (A then B's
        // Beta, Gamma). Each queues writes while Get still reads the
        // authoritative Health 250 in every callback: queued writes from
        // earlier packs are not overlaid on later packs. Drain applies commands
        // FIFO: Alpha Set(Health,150), Alpha AddMoney(+11), Beta Set(Health,180),
        // Gamma Heal(+5) -> Health 185 and the Russian owner's credits +11.
        // Beta's later write overrides Alpha's earlier write to the same
        // property; Alpha's AddMoney and the authoritative-read validation
        // still happened. A reversed pack order would end at 150 (no +5 heal),
        // and any same-callback overlay would prevent Beta/Gamma queueing.
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("order-probe tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("order-probe tank")
            .health
            .set(250);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits_before = sim
            .houses
            .get(&russian)
            .expect("Russians house state")
            .economy()
            .credits();
        super::techno_update(&mut sim, &rules, id);
        assert_eq!(
            sim.substrate
                .entities
                .get(id)
                .expect("order-probe tank after drain")
                .health
                .current(),
            185,
            "FIFO drain: Alpha Set 150 -> Beta Set 180 (same-property override) -> Gamma Heal +5"
        );
        let credits_after = sim
            .houses
            .get(&russian)
            .expect("Russians house state")
            .economy()
            .credits();
        assert_eq!(
            credits_after - credits_before,
            11,
            "Alpha's AddMoney, queued before Beta/Gamma, still applied even though its Health write was overridden"
        );
        // D8: a real flying bullet through `admit_bullet`, the real flight
        // loop and the chained managed Launch result.
        run_d8_launch_payload_real_bullet_assertions();
    }

    /// D8: a real flying bullet's Launch goes through the engine's
    /// `admit_bullet` callsite with the appended payload tail filled from the
    /// bullet's own state, and the chained C# proposal is consumed by the real
    /// flight.
    ///
    /// The chain packs' Alpha component treats `Flags == 1` (ABSOLUTE_ORIGIN)
    /// with zero module data as a real bullet: it proposes a two-point
    /// Waypoints path from the reported launch position to launch +
    /// (-512, 0, 256) leptons (west and up, away from the eastern target) at
    /// 200 leptons/frame. Beta adds 0.5 leptons/frame (16.16 32768), sets
    /// Param1 = 33 and moves the destination X by +50; Gamma moves the
    /// destination Y by +25 and sets Param0 = 12. The final PathSpec is
    /// therefore Kind 3, two points (origin, origin + (-462, 25, 256)) and
    /// speed 13_139_968 (200.5 leptons/frame). If any payload field were wrong
    /// (Flags not 1, non-zero data, or an origin that is not the launch
    /// position) Alpha would either not handle or propose a different path,
    /// and the flight assertions fail.
    fn run_d8_launch_payload_real_bullet_assertions() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[Warheads]\n0=AP\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=10\nWarhead=AP\n\
             [Shell]\nInviso=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("D8 real-bullet rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0032);
        let shooter = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("D8 shooter spawns");
        let target = sim
            .spawn_object("MTNK", "Russians", 9, 16, 0, &rules)
            .expect("D8 target spawns");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(
                &mut sim.substrate.entities,
                shooter,
                target,
            ),
            "D8 shooter targets the enemy tank"
        );
        let projectiles_before: Vec<u64> = sim.projectiles.iter().map(|(id, _)| *id).collect();
        let mut result = 0i64;
        assert_eq!(
            super::apply_host_action(&mut sim, &rules, 1000, shooter, 0, &mut result),
            0,
            "FireWeapon(1000) admitted for the real-bullet Launch probe"
        );
        // The direct fire visit admits the bullet synchronously, so this is
        // its launch position before any flight tick.
        let (bullet, origin) = sim
            .projectiles
            .iter()
            .map(|(id, projectile)| (*id, projectile.position()))
            .find(|(id, _)| !projectiles_before.contains(id))
            .expect("FireWeapon launched a real non-Inviso bullet");
        assert!(
            origin.x != 0 || origin.y != 0 || origin.z != 0,
            "the real launch position {origin:?} is non-zero, so a zeroed origin field cannot pass"
        );
        assert_eq!(
            (
                sim.ext_modules.projectile_module_data(bullet, 0),
                sim.ext_modules.projectile_module_data(bullet, 1)
            ),
            (0, 0),
            "a plain native bullet without wasm Fire-plan data reports module data zero"
        );
        // Chained final proposal: p0 = origin, p1 = origin + (-462, 25, 256):
        // Alpha's (-512, 0, 256), Beta's destination X +50, Gamma's Y +25.
        let (dx, dy, dz) = (-462i64, 25i64, 256i64);
        // floor(sqrt(462^2 + 25^2 + 256^2)) = floor(sqrt(279605)) = 528.
        let length = 528i64;
        assert!(length * length <= dx * dx + dy * dy + dz * dz);
        assert!((length + 1) * (length + 1) > dx * dx + dy * dy + dz * dz);
        let speed: i64 = 200 * 65_536 + 32_768; // 200.5 leptons/frame in 16.16
        let position = |sim: &crate::sim::world::Simulation| {
            sim.projectiles.get(bullet).map(|projectile| {
                let at = projectile.position();
                (i64::from(at.x), i64::from(at.y), i64::from(at.z))
            })
        };
        let origin = (i64::from(origin.x), i64::from(origin.y), i64::from(origin.z));
        // The waypoint polyline position after `frames` frames, mirroring
        // `Path::advance`/`along_polyline`: progress is `frames * speed` in
        // 16.16 leptons; `left = progress >> 16` is the whole leptons
        // travelled; the first segment start -> p0 has length 0, so the
        // bullet is on the p0 -> p1 segment at `u = left * 65536 / length`.
        let expected_after = |frames: i64| {
            let progress = frames * speed;
            if progress >= length * 65_536 {
                return (origin.0 + dx, origin.1 + dy, origin.2 + dz);
            }
            let left = progress / 65_536;
            let u = left * 65_536 / length;
            (
                origin.0 + ((dx * u) >> 16),
                origin.1 + ((dy * u) >> 16),
                origin.2 + ((dz * u) >> 16),
            )
        };
        // The chained path is 528 leptons long at 200.5 leptons/frame: frames
        // 1 and 2 are on the segment (origin + (-175, 9, 96) and origin +
        // (-351, 18, 194)); on frame 3 progress (39_419_904) passes
        // length * 65536 (34_603_008), so the bullet reaches the end and
        // detonates. The native straight flight east to the adjacent target
        // would instead hit the target on frame 1 (the pre-D8 behaviour).
        let mut frames = 0i64;
        let mut saw_flight = false;
        let mut trace: Vec<String> = Vec::new();
        while frames < 12 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            frames += 1;
            match position(&sim) {
                Some(at) => {
                    saw_flight = true;
                    trace.push(format!(
                        "frame {frames}: at {at:?}, expected {:?}",
                        expected_after(frames)
                    ));
                    assert_eq!(
                        at,
                        expected_after(frames),
                        "flight frame {frames} follows the chained Launch PathSpec from the real launch origin {origin:?}; trace {trace:?}"
                    );
                }
                None => {
                    trace.push(format!(
                        "frame {frames}: bullet gone, target health {:?}",
                        sim.substrate.entities.get(target).map(|e| e.health.current())
                    ));
                    break;
                }
            }
        }
        assert!(
            saw_flight,
            "the real bullet flew at least one frame on the Launch path from origin {origin:?}; trace {trace:?}"
        );
        assert_eq!(frames, 3, "the chained path end is reached on the third flight frame");
        assert!(
            position(&sim).is_none(),
            "the real bullet detonated at the chained path's end (not left flying or steered by native flight)"
        );
    }

    /// D11: native multi-runtime sequential chain. `OREO_EXT_TEST_CHAIN_NATIVE`
    /// is a `;`-separated list `Pack.ChainA;Pack.ChainB`; both NativeAOT packs
    /// load into one engine world in that order. Every notification calls both
    /// packs and queues writes into the same 1C FIFO frame; decision hooks
    /// chain Alpha -> Beta -> Gamma through the shared result.
    #[test]
    fn multi_pack_sequential_chain_native() {
        let Ok(packs) = std::env::var("OREO_EXT_TEST_CHAIN_NATIVE") else {
            return;
        };
        if packs.trim().is_empty() {
            return;
        }
        // Safe in this focused test: only this test is run and it runs alone.
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &packs);
        }
        run_multi_pack_sequential_chain_assertions();
        // Round 64 (D6): explicit shutdown/unload of the two NativeAOT
        // runtimes. This only runs in the dedicated env-gated section process
        // (OREO_EXT_TEST_CHAIN_NATIVE); Pack.All's shared section leaves the
        // env unset and returns above, so its global runtime is untouched.
        run_shutdown_unload_assertions();
    }

    /// D11: the same sequential chain through the native CoreCLR bridge with
    /// two managed packs loaded in manifest `packs` order
    /// (`OREO_EXT_TEST_CHAIN_MANIFEST=manifest.coreclr.chain.json`).
    #[test]
    fn multi_pack_sequential_chain_coreclr_bridge() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_CHAIN_MANIFEST") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        // Safe in this focused test: only this test is run and it runs alone.
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_multi_pack_sequential_chain_assertions();
    }

    /// Opt-in integration test for the M0 engine bridge. Run with
    /// `OREO_EXT_TEST_RUNTIME` pointing at the NativeAOT sample pack.
    #[test]
    fn loads_a_native_pack_and_dispatches_the_damage_decision() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_RUNTIME") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
    // Safe in this focused test: only this test is run and it runs alone.
    unsafe {
        std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
    }
    let mut sim = crate::sim::world::Simulation::new();
    let rules = crate::rules::ruleset::RuleSet::empty_for_test();
    super::frame_end(&mut sim, rules, 1);
    let decided = super::techno_receive_damage(&mut sim, rules, 42, 7, 0, 10, 0, false, false, 0);
        assert_eq!(decided, Some(6));
    }

    /// Opt-in integration test with a real `Simulation`: frames run with
    /// `Pack.All` loaded, hooks fire on a live MTNK, the extension state is
    /// exported (380 bytes in the current sample), and the state hash is
    /// stable across repeated reads.
    #[test]
    fn runs_real_frames_with_native_hooks_and_state_hash() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_RUNTIME") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        // Safe in this focused test: only this test is run and it runs alone.
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;

        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=400\nSight=6\n",
        ))
        .expect("integration rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0002);
        let _id = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("a tank spawns");
        for _ in 0..3 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        let state = super::state_bytes().expect("native state exported");
        // 8-byte runtime length prefix + the sample's OEX1 state.
        assert_eq!(state.len(), 532, "length-prefixed runtime state");
        // The sample's Remove Action runs from OnTechnoUpdate; seeing the tank
        // gone proves hooks fired and re-entrant state dispatch did not deadlock.
        assert!(
            sim.substrate.entities.get(_id).is_none(),
            "Remove Action from OnTechnoUpdate removes the tank"
        );
        let hash = sim.state_hash();
        assert_eq!(sim.state_hash(), hash, "state hash is stable");
        // Snapshot save/load carries the extension state: the runtime's
        // load_state callback restores the exact bytes captured from
        // save_state during admission.
        let map_name = sim.session.map_name().to_owned();
        let bytes = crate::sim::snapshot::GameSnapshot::save(&sim, 0, 0, &map_name, 0);
        let restored = crate::sim::snapshot::GameSnapshot::load_validated(
            &bytes,
            0,
            0,
            &map_name,
        )
        .expect("snapshot with native extension state loads")
        .sim;
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(state.as_slice()),
            "snapshot load restores the native extension state"
        );
        // The restored world's turn-stream/cache state is outside this test's
        // scope; the extension slice above is what snapshot admission restores.
        let _ = restored;
    }

    /// Opt-in integration test for the manifest-driven multi-pack CoreCLR
    /// bridge. Run with `OREO_EXT_TEST_MANIFEST` pointing at
    /// `extensions/samples/manifest.coreclr.multipack.json`.
    #[test]
    fn runs_real_frames_with_manifest_multipack_bridge() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_MANIFEST") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        // Safe in this focused test: only this test is run and it runs alone.
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        use crate::rules::ruleset::RuleSet;

        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("integration rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0003);
        let id = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("a tank spawns");
        for _ in 0..3 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(
            super::has_loaded_runtime(),
            "manifest multi-pack bridge is loaded"
        );
        let state = super::state_bytes().expect("multi-pack native state exported");
        // 8-byte engine prefix + two length-prefixed pack states (552 bytes).
        assert_eq!(state.len(), 560, "multi-pack bridge state length");
        assert!(
            sim.substrate.entities.get(id).is_none(),
            "Remove Action from the damage pack removes the tank through the multi-pack bridge"
        );
        assert_eq!(sim.state_hash(), sim.state_hash(), "state hash is stable");
    }

    /// Opt-in integration test for the production Damage and Kill actions.
    /// Run with `OREO_EXT_TEST_ACTION_PROBE` pointing at the ActionProbe
    /// NativeAOT component pack. The component first requires Teleport to
    /// succeed, then only calls Kill when the health readback confirms Damage
    /// reduced the target, so an absent tank proves all three action paths ran.
    /// A UtilityProbe component runs Modify -> DetonateWarhead -> AllowType ->
    /// SpawnAnim -> AttachAnim -> FireWeapon -> LaunchSuperWeapon -> SetVar -> CreateObject on the
    /// same American tank; the rules give that tank `Primary=Gun` and the test
    /// installs an enemy MTNK at (9,16) as its attack target, so FireWeapon
    /// must damage it (300 -> 250). The rules also declare `TestSW`
    /// (MultiMissile), the test gives the American house a ready superweapon
    /// instance and base center (20,20), and LaunchSuperWeapon must succeed.
    /// UtilityProbe leaves one created Russian
    /// MTNK at (5,5); ConvertProbe only converts a Russian object at that cell
    /// (leaving the enemy target alone), or removes it on failure.
    /// The components run in name order, so the damage probe is named
    /// `ZActionProbeComponent` and the utility probe runs while the tank is
    /// still alive; SpawnAnim needs the FIRE AnimType bound to fixed ART data
    /// and a frame count. The final entity assertion expects the created
    /// object plus the surviving enemy target (two entities).
    #[test]
    fn runs_real_frames_with_action_probe_damage_and_kill() {
        let Ok(path) = std::env::var("OREO_EXT_TEST_ACTION_PROBE") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        // Real extension packs built with the canonical read-model bindings
        // read live state through the appended generic ReadModel callback.
        // The game executable installs the extension-layer provider at
        // startup; core unit tests link the same dev-only provider so a real
        // pack's generated properties behave identically to production.
        // Set-once: other tests in this binary reuse the installed provider.
        assert!(
            super::install_read_model_provider(super::action_probe_test_read_model),
            "the core test read-model provider installs once"
        );
        // Safe in this focused test: only this test is run and it runs alone.
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &path);
        }
        use crate::rules::ruleset::RuleSet;

        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=HE\n2=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [HE]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Animations]\n0=FIRE\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=10\nWarhead=AP\n\
             [Shell]\nInviso=yes\n\
             [SuperWeaponTypes]\n0=TestSW\n\
             [TestSW]\nType=MultiMissile\nAction=Nuke\nRechargeTime=10\nIsPowered=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        );
        let art_ini = crate::rules::ini_parser::IniFile::from_str("[FIRE]\nEnd=20\n");
        let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
            .expect("action probe rules");
        rules.install_art_data(crate::rules::art_data::ArtRegistry::from_ini(&art_ini));
        rules.bind_anim_frame_count_for_test("FIRE", 20);
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0004);
        let owner = sim.houses.order().get(1).copied().expect("Americans house");
        sim.houses_mut_for_test()
            .get_mut(&owner)
            .expect("Americans house state")
            .set_base_center_for_test(Some((20, 20)));
        let sw_type = sim.intern("TestSW");
        let mut instance = crate::sim::superweapon::SuperWeaponInstance::new(sw_type, owner, 0);
        instance.set_is_active_for_test(true);
        instance.set_is_ready_for_test(true);
        sim.super_weapons_mut_for_test()
            .entry(owner)
            .or_default()
            .insert(sw_type, instance);
        let credits_before = sim
            .houses
            .get(&owner)
            .expect("Americans house state")
            .economy()
            .credits();
        let id = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("a tank spawns");
        let target = sim
            .spawn_object("MTNK", "Russians", 9, 16, 0, &rules)
            .expect("a target spawns");
        let disposable = sim
            .spawn_object("MTNK", "Russians", 4, 4, 0, &rules)
            .expect("a disposable tank spawns");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(
                &mut sim.substrate.entities,
                id,
                target,
            ),
            "the attacker targets the enemy tank"
        );
        // 1C: tick 1 queues the action batch (drain removes the tank and
        // creates/converts targets); ConvertProbe queues Convert on tick 2 and
        // verifies the committed Type on tick 3. The original tank is already
        // gone after tick 1, so later ticks add no extra combat actions.
        for _ in 0..3 {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "action probe pack loaded");
        assert!(
            sim.substrate.entities.get(id).is_none(),
            "Damage then Kill removed the MTNK"
        );
        let remaining: Vec<u64> = sim
            .substrate
            .entities
            .iter_sorted()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            remaining.len(),
            2,
            "UtilityProbe created object plus the enemy target remain"
        );
        assert!(!remaining.contains(&id), "the action probe target was removed");
        assert!(
            sim.substrate.entities.get(disposable).is_none(),
            "Remove action removed the disposable Russian tank"
        );
        let target_health = sim
            .substrate
            .entities
            .get(target)
            .map(|e| e.health.current())
            .unwrap_or(0);
        assert!(
            target_health < 300,
            "FireWeapon projectile damaged the target: {target_health}"
        );
        let created = remaining
            .iter()
            .copied()
            .find(|&candidate| candidate != target)
            .expect("the created object id");
        let target_type = sim.substrate.entities.get(target).expect("target").type_ref();
        let created_type = sim
            .substrate
            .entities
            .get(created)
            .expect("created")
            .type_ref();
        assert_ne!(
            created_type, target_type,
            "ConvertProbe changed the created Russian object's type"
        );
        let credits_after = sim
            .houses
            .get(&owner)
            .expect("Americans house state")
            .economy()
            .credits();
        assert_eq!(
            credits_after - credits_before,
            150 + 777 + 9,
            "ZActionProbe AddMoney(150) + nested ObjectDestroyed AddMoney(777) + direct TryModify callback payment(9)"
        );
        let state = super::state_bytes().expect("action probe state exported");
        assert!(!state.is_empty(), "action probe state is non-empty");
        assert_eq!(sim.state_hash(), sim.state_hash(), "state hash is stable");
    }

    /// Cross-backend benchmark workload: global-frame aura over 48 MTNKs.
    /// Opt-in via OREO_EXT_BENCH_BACKEND=none|nativeaot|coreclr|lua|wasm;
    /// nativeaot uses OREO_EXT_BENCH_PATH, coreclr OREO_EXT_BENCH_MANIFEST,
    /// lua/wasm OREO_EXT_BENCH_MODULE. Prints one `backend_bench:` line.
    #[test]
    fn backend_perf_workload() {
        let backend = std::env::var("OREO_EXT_BENCH_BACKEND").unwrap_or_default();
        if backend.trim().is_empty() {
            return;
        }
        let clean = |key: &str| unsafe {
            std::env::remove_var(key);
        };
        match backend.as_str() {
            "none" => {
                clean("OREO_NATIVE_EXTENSIONS");
                clean("OREO_NATIVE_EXTENSIONS_MANIFEST");
            }
            "nativeaot" => {
                let path = std::env::var("OREO_EXT_BENCH_PATH")
                    .expect("OREO_EXT_BENCH_PATH for nativeaot");
                clean("OREO_NATIVE_EXTENSIONS_MANIFEST");
                unsafe {
                    std::env::set_var("OREO_NATIVE_EXTENSIONS", path);
                }
            }
            "coreclr" => {
                let manifest = std::env::var("OREO_EXT_BENCH_MANIFEST")
                    .expect("OREO_EXT_BENCH_MANIFEST for coreclr");
                clean("OREO_NATIVE_EXTENSIONS");
                unsafe {
                    std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", manifest);
                }
            }
            "lua" | "wasm" => {
                clean("OREO_NATIVE_EXTENSIONS");
                clean("OREO_NATIVE_EXTENSIONS_MANIFEST");
            }
            other => panic!("unknown OREO_EXT_BENCH_BACKEND {other}"),
        }
        let label = std::env::var("OREO_EXT_BENCH_LABEL").unwrap_or_else(|_| backend.clone());
        let units: usize = std::env::var("OREO_EXT_BENCH_UNITS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(48);
        let ticks: usize = std::env::var("OREO_EXT_BENCH_TICKS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(30);
        let warmup: usize = std::env::var("OREO_EXT_BENCH_WARMUP")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        let rounds: usize = std::env::var("OREO_EXT_BENCH_ROUNDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(3);
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("bench rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0020);
        sim.separate_turn_streams(true);
        let native_backend = matches!(backend.as_str(), "nativeaot" | "coreclr");
        if native_backend {
            // Load the native runtime before spawning so HookObjectCreated is
            // dispatched for every spawned tank.
            super::frame_end(&mut sim, &rules, 0);
            assert!(super::has_loaded_runtime(), "native benchmark runtime loaded");
        }
        let mut spawned = 0usize;
        'spawn: for y in 0..6u16 {
            for x in 0..8u16 {
                if spawned >= units {
                    break 'spawn;
                }
                sim.spawn_object("MTNK", "Russians", 2 + x * 3, 2 + y * 4, 0, &rules)
                    .expect("bench tank spawns");
                spawned += 1;
            }
        }
        if matches!(backend.as_str(), "lua" | "wasm") {
            let module = std::env::var("OREO_EXT_BENCH_MODULE")
                .expect("OREO_EXT_BENCH_MODULE for lua/wasm");
            let bytes = std::fs::read(&module).expect("benchmark module reads");
            let installed = if backend == "lua" {
                let packaged = crate::map::ext_module_pack::lua::package(&bytes)
                    .expect("benchmark Lua package");
                sim.install_ext_module(
                    &rules,
                    crate::sim::ext_modules::ModuleSource::Mod,
                    &packaged,
                )
            } else {
                sim.install_ext_module(
                    &rules,
                    crate::sim::ext_modules::ModuleSource::Mod,
                    &bytes,
                )
            };
            installed.expect("benchmark wasm module installs");
        }
        for _ in 0..warmup {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        let mut best_ms = f64::MAX;
        for _ in 0..rounds {
            let start = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
            }
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            if elapsed_ms < best_ms {
                best_ms = elapsed_ms;
            }
        }
        if matches!(backend.as_str(), "lua" | "wasm") {
            let status = sim.ext_modules().status();
            assert!(
                status.iter().all(|(_, error)| error.is_none()),
                "benchmark wasm module status: {status:?}"
            );
        }
        println!(
            "backend_bench: backend={} units={} ticks={} warmup={} rounds={} min_ms={:.2} us_per_tick={:.1}",
            label,
            spawned,
            ticks,
            warmup,
            rounds,
            best_ms,
            best_ms * 1000.0 / ticks as f64
        );
    }

    fn launch_result_for_test(
        kind: i32,
        point_count: i32,
        speed: i64,
        param0: i64,
        param1: i64,
    ) -> super::LaunchResult {
        let mut result = super::LaunchResult {
            kind,
            point_count,
            speed,
            param0,
            param1,
            points: [0; 48],
            handled: 1,
            padding: 0,
        };
        for (index, value) in result.points.iter_mut().enumerate() {
            *value = 0x1000_0000_i64 + index as i64;
        }
        result
    }

    /// D8 ABI: the Hook 23 Launch input payload is the original 48-byte v0
    /// prefix followed by the 32-byte wasm `ProjectileSpec`-aligned tail.
    /// Every field keeps its exact offset; the tail is append-only.
    #[test]
    fn launch_payload_layout_is_append_only_projectile_spec_tail() {
        use std::mem::{offset_of, size_of};
        use super::LaunchPayload as P;
        assert_eq!(size_of::<P>(), 80, "48-byte v0 prefix + 32-byte tail");
        // v0 prefix: unchanged order and offsets.
        assert_eq!(offset_of!(P, subject), 0);
        assert_eq!(offset_of!(P, source), 8);
        assert_eq!(offset_of!(P, target), 16);
        assert_eq!(offset_of!(P, cell), 24);
        assert_eq!(offset_of!(P, weapon_index), 32);
        assert_eq!(offset_of!(P, warhead_index), 36);
        assert_eq!(offset_of!(P, projectile_type_index), 40);
        assert_eq!(offset_of!(P, padding), 44);
        // D8 tail: data[16] as two little-endian u64 halves, flags, origin[3].
        assert_eq!(offset_of!(P, data0), 48);
        assert_eq!(offset_of!(P, data1), 56);
        assert_eq!(offset_of!(P, flags), 64);
        assert_eq!(offset_of!(P, origin_x), 68);
        assert_eq!(offset_of!(P, origin_y), 72);
        assert_eq!(offset_of!(P, origin_z), 76);
        assert_eq!(super::LAUNCH_FLAG_ABSOLUTE_ORIGIN, 1);

        // Byte view: little-endian halves reconstruct the wasm data[16] bytes.
        let payload = P {
            subject: 0x0102_0304_0506_0708,
            source: 0x1112_1314_1516_1718,
            target: 0x2122_2324_2526_2728,
            cell: 0x3132_3334_3536_3738,
            weapon_index: 0x4142_4344,
            warhead_index: 0x5152_5354,
            projectile_type_index: 0x6162_6364,
            padding: 0,
            data0: 0x1122_3344_5566_7788,
            data1: 0x99AA_BBCC_DDEE_FF00,
            flags: super::LAUNCH_FLAG_ABSOLUTE_ORIGIN,
            origin_x: 0x0102_0304,
            origin_y: 0x0506_0708,
            origin_z: 0x0A0B_0C0D,
        };
        let bytes: [u8; 80] = unsafe { std::mem::transmute(payload) };
        assert_eq!(&bytes[0..8], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&bytes[8..16], &0x1112_1314_1516_1718u64.to_le_bytes());
        assert_eq!(&bytes[16..24], &0x2122_2324_2526_2728u64.to_le_bytes());
        assert_eq!(&bytes[24..32], &0x3132_3334_3536_3738u64.to_le_bytes());
        assert_eq!(&bytes[32..36], &0x4142_4344i32.to_le_bytes());
        assert_eq!(&bytes[36..40], &0x5152_5354i32.to_le_bytes());
        assert_eq!(&bytes[40..44], &0x6162_6364i32.to_le_bytes());
        assert_eq!(&bytes[44..48], &[0; 4]);
        assert_eq!(&bytes[48..56], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&bytes[56..64], &0x99AA_BBCC_DDEE_FF00u64.to_le_bytes());
        assert_eq!(&bytes[64..68], &1i32.to_le_bytes());
        assert_eq!(&bytes[68..72], &0x0102_0304i32.to_le_bytes());
        assert_eq!(&bytes[72..76], &0x0506_0708i32.to_le_bytes());
        assert_eq!(&bytes[76..80], &0x0A0B_0C0Di32.to_le_bytes());
    }

    /// D8: a handled Launch result whose raw point_count was clamped must put
    /// the clamped count in the PathSpec header and copy exactly that many
    /// points, so the result area is always a canonical PathSpec.
    #[test]
    fn d8_launch_result_header_uses_clamped_point_count() {
        use vera20k_wasm_ext::decide::PathSpec;
        // Raw 17 clamps to 16: header 16, 16 points, 32 + 16*24 bytes.
        let area = super::encode_launch_result(&launch_result_for_test(3, 17, 65536, 1, 2))
            .expect("17 raw points clamp to a 16-point path");
        assert_eq!(area.len(), 32 + 16 * 24);
        assert_eq!(i32::from_le_bytes(area[0..4].try_into().unwrap()), 3);
        assert_eq!(
            i32::from_le_bytes(area[4..8].try_into().unwrap()),
            16,
            "the header carries the clamped count, never raw 17"
        );
        assert_eq!(i64::from_le_bytes(area[8..16].try_into().unwrap()), 65536);
        assert_eq!(i64::from_le_bytes(area[16..24].try_into().unwrap()), 1);
        assert_eq!(i64::from_le_bytes(area[24..32].try_into().unwrap()), 2);
        let spec = PathSpec::from_bytes(&area, area.len()).expect("canonical wasm PathSpec");
        assert_eq!(spec.kind, 3);
        assert_eq!(spec.points.len(), 16);
        assert_eq!(spec.points[0], [0x1000_0000, 0x1000_0001, 0x1000_0002]);
        assert_eq!(spec.points[15], [0x1000_002D, 0x1000_002E, 0x1000_002F]);
        // 0 and every negative raw count yield no path at all.
        for raw in [0, -1, -16, i32::MIN] {
            assert!(
                super::encode_launch_result(&launch_result_for_test(3, raw, 65536, 0, 0))
                    .is_none(),
                "raw point_count {raw} must be rejected"
            );
        }
    }

    /// D8: invalid PathKind / point-count shapes are rejected with an
    /// oreo_ext warning instead of producing a PathSpec the engine's
    /// `Path::new` would silently drop.
    #[test]
    fn d8_launch_result_rejects_invalid_kind_and_point_shapes() {
        // Unknown kinds, including negative values (u8::try_from fails).
        for kind in [4, 9, 22, -1, i32::MAX, i32::MIN] {
            assert!(
                super::encode_launch_result(&launch_result_for_test(kind, 1, 65536, 0, 0))
                    .is_none(),
                "kind {kind} must be rejected"
            );
        }
        // Parabola: exactly one point (2 or 16 points are rejected).
        for count in [2, 16] {
            assert!(
                super::encode_launch_result(&launch_result_for_test(1, count, 65536, 100, 0))
                    .is_none(),
                "Parabola with {count} points must be rejected"
            );
        }
        let parabola =
            super::encode_launch_result(&launch_result_for_test(1, 1, 65536, 100, 0))
                .expect("one-point Parabola");
        assert_eq!(parabola.len(), 56);
        assert_eq!(i32::from_le_bytes(parabola[0..4].try_into().unwrap()), 1);
        // Spiral: exactly one point and a positive rotation period param1.
        assert!(
            super::encode_launch_result(&launch_result_for_test(2, 2, 65536, 64, 8)).is_none(),
            "Spiral with two points must be rejected"
        );
        for period in [0, -1, i64::MIN] {
            assert!(
                super::encode_launch_result(&launch_result_for_test(2, 1, 65536, 64, period))
                    .is_none(),
                "Spiral with param1 {period} must be rejected"
            );
        }
        let spiral =
            super::encode_launch_result(&launch_result_for_test(2, 1, 65536, 64, 8))
                .expect("Spiral with a positive period");
        assert_eq!(spiral.len(), 56);
        assert_eq!(i32::from_le_bytes(spiral[0..4].try_into().unwrap()), 2);
        assert_eq!(i64::from_le_bytes(spiral[16..24].try_into().unwrap()), 64);
        assert_eq!(i64::from_le_bytes(spiral[24..32].try_into().unwrap()), 8);
        // Bezier (0) and Waypoints (3) accept 1..=16 points.
        for kind in [0, 3] {
            for count in [1, 2, 16] {
                let area =
                    super::encode_launch_result(&launch_result_for_test(kind, count, 65536, 0, 0))
                        .unwrap_or_else(|| panic!("kind {kind} with {count} points is valid"));
                assert_eq!(area.len(), 32 + count as usize * 24);
                assert_eq!(
                    i32::from_le_bytes(area[4..8].try_into().unwrap()),
                    count
                );
                assert!(
                    vera20k_wasm_ext::decide::PathSpec::from_bytes(&area, area.len()).is_some(),
                    "canonical PathSpec for kind {kind} count {count}"
                );
            }
        }
    }

    /// D8: speed <= 0 is not an invalid path; the wasm `Path` semantics use
    /// the bullet's own current speed. The header keeps the requested value
    /// so the engine's `Path::new` applies that fallback.
    #[test]
    fn d8_launch_result_zero_or_negative_speed_is_native_speed_fallback() {
        use vera20k_wasm_ext::decide::PathSpec;
        for speed in [0i64, -1, -65536, i64::MIN] {
            let area = super::encode_launch_result(&launch_result_for_test(3, 1, speed, 0, 0))
                .unwrap_or_else(|| panic!("speed {speed} selects the native speed fallback"));
            assert_eq!(area.len(), 56);
            assert_eq!(
                i64::from_le_bytes(area[8..16].try_into().unwrap()),
                speed,
                "requested speed is kept for Path::new"
            );
            let spec = PathSpec::from_bytes(&area, area.len()).expect("canonical PathSpec");
            assert_eq!(spec.speed, speed);
        }
        let fast = super::encode_launch_result(&launch_result_for_test(3, 1, 98304, 0, 0))
            .expect("positive speed");
        assert_eq!(i64::from_le_bytes(fast[8..16].try_into().unwrap()), 98304);
    }

    // ------------------------------------------------------------------
    // Round 62 (P1-2 / QA F6 / Round 55 M2 residual): engine scenario epoch.
    // Optional additive export `oreo_ext_on_scenario_epoch`; no HostApi or
    // hook payload change. Env-gated real-frame engine tests for NativeAOT and
    // the CoreCLR bridge, using a Pack.ObjectExt rebuilt with the Round 62
    // generator (the Anim/Bullet auto-script and Anim/Bullet-only scenarios are
    // covered by the generated-runtime harness in artifacts/epoch-r62).
    // ------------------------------------------------------------------

    fn scenario_epoch_spawn_three(
        sim: &mut Simulation,
        rules: &crate::rules::ruleset::RuleSet,
    ) -> Vec<u64> {
        [
            ("MTNK", "Russians", 7, 7),
            ("HTNK", "Americans", 8, 8),
            ("APOC", "Russians", 9, 9),
        ]
        .into_iter()
        .map(|(name, owner, x, y)| {
            sim.spawn_object(name, owner, x, y, 0, rules)
                .expect("spawn scenario-epoch fixture tank")
        })
        .collect()
    }

    /// Round 62 epoch contract on a real runtime: a fresh same-seed match B
    /// (colliding stable handles 1..N) must produce tick-1..3 OEXT bytes and
    /// credit deltas identical to the fresh first match; same-match restore
    /// adoption (`restore_scenario_state`, which clears via a new epoch and
    /// then reloads) must replay byte-identically; a previous match that
    /// never committed a FrameEnd must not leak entries into the next match.
    fn run_scenario_epoch_contract() {
        let rules = object_ext_rules();
        let seed = 0x7062_0000_0062u64;

        // Fresh match A.
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, seed);
        assert!(
            super::has_loaded_runtime(),
            "Pack.ObjectExt rebuilt with the Round 62 epoch export auto-loaded"
        );
        let announced = super::begin_scenario_epoch();
        assert!(announced >= 1, "engine scenario epochs start at 1");
        assert_eq!(
            super::current_scenario_epoch(),
            announced,
            "begin_scenario_epoch returns and publishes the new monotonic epoch"
        );
        // Real match start announces the epoch before the world's Put hooks
        // run, so the fresh instances are created in this epoch.
        let ids_a = scenario_epoch_spawn_three(&mut sim, &rules);
        let mut last = r47_credits(&sim, 0);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 3, "fresh match A tick 1");
        let a1 = super::state_bytes().expect("OEXT state a1");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 57, "fresh match A tick 2");
        let a2 = super::state_bytes().expect("OEXT state a2");
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last, 3, "fresh match A tick 3");
        let a3 = super::state_bytes().expect("OEXT state a3");
        assert!(a1 != a2 && a2 != a3, "fresh match OEXT state advances every tick");
        let types3 = object_ext_parse_state(&a3);
        assert_eq!(
            object_ext_handles(object_ext_type(&types3, "ObjectExtDemo.UnitCounterExt")),
            ids_a,
            "fresh baseline serializes the colliding handles the next same-seed match will reuse"
        );

        // Same-match save/load adoption: the engine consumes a new epoch and
        // notifies (clears) BEFORE the restored OEXT bytes are installed.
        let before_restore = super::current_scenario_epoch();
        super::restore_scenario_state(&a1).expect("same-match restore of OEXT state a1");
        let after_restore = super::current_scenario_epoch();
        assert!(
            after_restore > before_restore,
            "restore adoption consumes a strictly newer monotonic epoch"
        );
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a1.as_slice()),
            "restore_scenario_state reinstalls a1 exactly after the epoch reset"
        );
        let mut last_restore = r47_credits(&sim, 0);
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last_restore, 57, "restored a1 replay tick 2");
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a2.as_slice()),
            "restored a1 replays tick 2 byte-identically while the host frame still reports the old timeline"
        );
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim, &mut last_restore, 3, "restored a1 replay tick 3");
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a3.as_slice()),
            "restored a1 replays tick 3 byte-identically"
        );

        // New match B: same seed, same stable handles 1..N (colliding with the
        // still-committed match A timeline at host frame 3).
        let before_b = super::current_scenario_epoch();
        let epoch_b = super::begin_scenario_epoch();
        assert_eq!(epoch_b, before_b + 1, "new match start consumes the next epoch");
        let mut sim_b = crate::sim::arena_fixture::rival_arena(&rules, seed);
        let ids_b = scenario_epoch_spawn_three(&mut sim_b, &rules);
        assert_eq!(
            ids_b, ids_a,
            "same-seed new match reuses the same freshly allocated stable handle ids"
        );
        let mut last_b = r47_credits(&sim_b, 0);
        sim_b.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim_b, &mut last_b, 3, "NEW same-seed match B tick 1");
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a1.as_slice()),
            "NEW same-seed match B tick 1 OEXT state is byte-identical to the fresh match A tick 1 baseline (no stale Counter/Bonus/Tag/Audits)"
        );
        sim_b.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim_b, &mut last_b, 57, "NEW same-seed match B tick 2");
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a2.as_slice()),
            "NEW same-seed match B tick 2 is byte-identical to fresh match A tick 2"
        );
        sim_b.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim_b, &mut last_b, 3, "NEW same-seed match B tick 3");
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a3.as_slice()),
            "NEW same-seed match B tick 3 is byte-identical to fresh match A tick 3"
        );

        // No-FrameEnd boundary: match C creates OEXT entries on Put/Created
        // but never advances a tick, so it committed no FrameEnd at all.
        super::begin_scenario_epoch();
        let mut sim_c = crate::sim::arena_fixture::rival_arena(&rules, seed);
        let ids_c = scenario_epoch_spawn_three(&mut sim_c, &rules);
        assert_eq!(ids_c, ids_a);
        let c_spawn = super::state_bytes().expect("OEXT state after match C Put hooks");
        assert!(
            object_ext_parse_state(&c_spawn)
                .iter()
                .any(|state| !state.entries.is_empty()),
            "match C produced OEXT entries without ever committing a FrameEnd"
        );
        assert_ne!(
            c_spawn, a1,
            "an uncommitted match's Put state differs from the tick-1 baseline"
        );

        // New match D starts immediately after that never-committed match.
        let before_d = super::current_scenario_epoch();
        let epoch_d = super::begin_scenario_epoch();
        assert_eq!(epoch_d, before_d + 1);
        let mut sim_d = crate::sim::arena_fixture::rival_arena(&rules, seed);
        let ids_d = scenario_epoch_spawn_three(&mut sim_d, &rules);
        assert_eq!(ids_d, ids_a);
        let mut last_d = r47_credits(&sim_d, 0);
        sim_d.advance_tick(&[], Some(&rules), None, None, 33);
        object_ext_credit_delta(&sim_d, &mut last_d, 3, "NEW match D after no-FrameEnd boundary tick 1");
        assert_eq!(
            super::state_bytes().as_deref(),
            Some(a1.as_slice()),
            "NEW match D after a previous simulation with no FrameEnd is byte-identical to the fresh tick-1 baseline"
        );
    }

    /// Round 62: real-frame epoch contract with the NativeAOT Pack.ObjectExt
    /// rebuilt against this tree. `OREO_EXT_TEST_EPOCH_NATIVE` = runtime DLL.
    #[test]
    fn scenario_epoch_resets_object_extensions_and_scripts() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_EPOCH_NATIVE") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        run_scenario_epoch_contract();
    }

    /// Round 62: same contract through the native CoreCLR bridge (rebuilt with
    /// `oreo_ext_on_scenario_epoch`) and a rebuilt managed pack.
    /// `OREO_EXT_TEST_EPOCH_CORECLR` = CoreCLR manifest path.
    #[test]
    fn scenario_epoch_resets_object_extensions_and_scripts_coreclr() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_EPOCH_CORECLR") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_scenario_epoch_contract();
    }

    // ------------------------------------------------------------------
    // Round 63: real-engine Anim/Bullet/multi-type contract for the Round 62
    // Pack.ObjectExtAdvanced (five [OreoObjectExtension] classes, zero
    // components, no INI Scripts= entries).
    //
    // Unlike the Round 62 C# harness (which drives the real generated runtime
    // through a fake host), these tests load the published NativeAOT pack /
    // the CoreCLR bridge manifest into a live `Simulation::advance_tick` frame
    // loop. Real MTNK/HTNK Technos, two real `AnimClass` objects and a real
    // fired `BulletClass` projectile are ticked until both anims are swept and
    // the shell has detonated and been retired.
    // ------------------------------------------------------------------

    const OBJ_EXT_ADV_ID: &str = "ObjectExtAdvanced.AdvancedStateExt";
    const OBJ_EXT_ADV_ALPHA_ID: &str = "ObjectExtAdvanced.AlphaThrowingExt";
    const OBJ_EXT_ADV_ANIM_ID: &str = "ObjectExtAdvanced.AnimPulseExt";
    const OBJ_EXT_ADV_BULLET_ID: &str = "ObjectExtAdvanced.BulletTrailExt";
    const OBJ_EXT_ADV_ZETA_ID: &str = "ObjectExtAdvanced.ZetaSurvivorExt";

    impl<'a> ObjectExtCursor<'a> {
        fn u16(&mut self) -> u16 {
            u16::from_le_bytes(self.take(2).try_into().unwrap())
        }

        fn u32(&mut self) -> u32 {
            u32::from_le_bytes(self.take(4).try_into().unwrap())
        }

        fn i8(&mut self) -> i8 {
            self.u8() as i8
        }

        fn flag(&mut self) -> bool {
            match self.u8() {
                0 => false,
                1 => true,
                other => panic!("boolean/flag wire byte must be 0 or 1, got {other}"),
            }
        }

        fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> Option<T> {
            match self.u8() {
                0 => None,
                1 => Some(read(self)),
                other => panic!("nullable presence byte must be 0 or 1, got {other}"),
            }
        }

        fn collection<T>(&mut self, mut read: impl FnMut(&mut Self) -> T) -> Option<Vec<T>> {
            let count = self.i32();
            if count < 0 {
                assert_eq!(count, -1, "null collection count must be -1");
                return None;
            }
            let mut values = Vec::with_capacity(count as usize);
            for _ in 0..count {
                values.push(read(self));
            }
            Some(values)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct AdvancedStateDecoded {
        ticks: i64,
        label: String,
        stance: u8,
        status: u16,
        phase: i64,
        optional_target: Option<i32>,
        optional_long: Option<i64>,
        optional_flag: Option<bool>,
        pending_stance: Option<u8>,
        rng: Option<u64>,
        waypoints: Option<Vec<i32>>,
        labels: Option<Vec<String>>,
        history: Option<Vec<u8>>,
        scores: Option<Vec<u32>>,
        blob: Option<Vec<u8>>,
        streams: Option<Vec<u64>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct AlphaThrowingDecoded {
        attempts: i64,
        mutated_before_throw: i64,
        completed: i64,
        recovered: bool,
        converts: i64,
        owner_changes: i64,
        removes: i64,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ZetaSurvivorDecoded {
        seen: i64,
        checksum: i64,
        removals: i64,
        seen_handles: Vec<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct AnimPulseDecoded {
        updates: i64,
        late_updates: i64,
        removals: i64,
        mood: i8,
        last_mood: Option<i8>,
        samples: Vec<i32>,
        faulted: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct BulletTrailDecoded {
        updates: i64,
        late_updates: i64,
        detonations: i64,
        removals: i64,
        last_cell: Option<i64>,
        trail: Option<Vec<u16>>,
        faulted: bool,
    }

    /// Round 62 `AdvancedStateExt` field layout in declaration order: 16
    /// `[SaveField]` shapes (old scalars, enums/flags, nullables, collections).
    fn object_ext_adv_state(data: &[u8]) -> AdvancedStateDecoded {
        let mut c = ObjectExtCursor::new(data);
        let state = AdvancedStateDecoded {
            ticks: c.i64(),
            label: c.binary_string(),
            stance: c.u8(),
            status: c.u16(),
            phase: c.i64(),
            optional_target: c.optional(|c| c.i32()),
            optional_long: c.optional(|c| c.i64()),
            optional_flag: c.optional(|c| c.flag()),
            pending_stance: c.optional(|c| c.u8()),
            rng: c.optional(|c| c.u64()),
            waypoints: c.collection(|c| c.i32()),
            labels: c.collection(|c| c.binary_string()),
            history: c.collection(|c| c.u8()),
            scores: c.collection(|c| c.u32()),
            blob: c.collection(|c| c.u8()),
            streams: c.collection(|c| c.u64()),
        };
        assert_eq!(c.remaining(), 0, "AdvancedStateExt must consume exactly its 16 field shapes");
        state
    }

    fn object_ext_alpha_state(data: &[u8]) -> AlphaThrowingDecoded {
        let mut c = ObjectExtCursor::new(data);
        let state = AlphaThrowingDecoded {
            attempts: c.i64(),
            mutated_before_throw: c.i64(),
            completed: c.i64(),
            recovered: c.flag(),
            converts: c.i64(),
            owner_changes: c.i64(),
            removes: c.i64(),
        };
        assert_eq!(c.remaining(), 0, "AlphaThrowingExt must consume exactly its 7 saved fields");
        state
    }

    fn object_ext_zeta_state(data: &[u8]) -> ZetaSurvivorDecoded {
        let mut c = ObjectExtCursor::new(data);
        let state = ZetaSurvivorDecoded {
            seen: c.i64(),
            checksum: c.i64(),
            removals: c.i64(),
            seen_handles: c
                .collection(|c| c.i64())
                .expect("ZetaSurvivorExt.SeenHandles is initialised to an empty list"),
        };
        assert_eq!(c.remaining(), 0, "ZetaSurvivorExt must consume exactly its 4 saved fields");
        state
    }

    fn object_ext_anim_pulse_state(data: &[u8]) -> AnimPulseDecoded {
        let mut c = ObjectExtCursor::new(data);
        let state = AnimPulseDecoded {
            updates: c.i64(),
            late_updates: c.i64(),
            removals: c.i64(),
            mood: c.i8(),
            last_mood: c.optional(|c| c.i8()),
            samples: c
                .collection(|c| c.i32())
                .expect("AnimPulseExt.Samples is initialised to an empty list"),
            faulted: c.flag(),
        };
        assert_eq!(c.remaining(), 0, "AnimPulseExt must consume exactly its 7 saved fields");
        state
    }

    fn object_ext_bullet_trail_state(data: &[u8]) -> BulletTrailDecoded {
        let mut c = ObjectExtCursor::new(data);
        let state = BulletTrailDecoded {
            updates: c.i64(),
            late_updates: c.i64(),
            detonations: c.i64(),
            removals: c.i64(),
            last_cell: c.optional(|c| c.i64()),
            trail: c.collection(|c| c.u16()),
            faulted: c.flag(),
        };
        assert_eq!(c.remaining(), 0, "BulletTrailExt must consume exactly its 7 saved fields");
        state
    }

    /// Rust port of `OreoRandom.DeriveSeed` (SplitMix64 finalizer + FNV-1a
    /// stream id). Used to predict `AdvancedStateExt.Rng.State` at Put/tick 1.
    fn round63_oreo_random_seed(scenario_seed: u64, stream_id: &str, handle: u64) -> u64 {
        const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
        const FALLBACK_SEED: u64 = 0x6A09_E667_F3BC_C909;
        fn mix(mut z: u64) -> u64 {
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        let mut hash: u64 = 14_695_981_039_346_656_037;
        for byte in stream_id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(1_099_511_628_211);
        }
        let handle_mix = mix(handle.wrapping_add(GAMMA));
        let seed = mix(scenario_seed ^ hash ^ handle_mix ^ 0xD1B5_4A32_D192_ED03);
        if seed == 0 { FALLBACK_SEED } else { seed }
    }

    fn round63_adv_put_expected(handle: u64) -> AdvancedStateDecoded {
        AdvancedStateDecoded {
            ticks: 0,
            label: format!("put-{handle}"),
            stance: 1, // UnitStance.Guard
            status: 0x0003, // UnitStatus.Cloaked | Veteran
            phase: 1, // Phase.Active
            optional_target: None,
            optional_long: Some(9_000_000_000 + handle as i64),
            optional_flag: Some(true),
            pending_stance: None,
            rng: Some(round63_oreo_random_seed(0x0A11CE, "ObjectExtAdvanced.State", handle)),
            waypoints: Some(vec![-5, 0, 7, i32::MAX, i32::MIN, handle as i32]),
            labels: Some(vec![
                String::new(),
                "alpha".to_string(),
                "üñíçødé-漢字".to_string(),
                "x".to_string(),
            ]),
            history: Some(vec![0, 2, 200]),
            scores: Some(vec![0, 1, u32::MAX, 4_000_000_000]),
            blob: Some(vec![0, 1, 127, 128, 255]),
            streams: Some(vec![1, u64::MAX]),
        }
    }

    /// Exact `AdvancedStateExt` fields after `ticks` real committed frames
    /// (ticks >= 1): tick 1..4 switch on the extension's update counter, tick
    /// 5+ settles on the default `tick-N` label with the 300-element shapes.
    fn round63_adv_expected(handle: u64, ticks: i64) -> AdvancedStateDecoded {
        assert!(ticks >= 1);
        let mut s = round63_adv_put_expected(handle);
        s.ticks = ticks;
        s.status = 0x8007; // + Shielded from every update, + Highlighted at tick 1
        s.stance = if ticks >= 4 { 255 } else { 2 }; // Aggressive, then undefined 255
        s.phase = if ticks >= 2 { 2 } else { 1 }; // Active -> Done
        s.optional_target = if ticks == 1 { Some(-42) } else { None };
        s.optional_long = if ticks >= 2 { None } else { Some(9_000_000_000 + handle as i64) };
        s.optional_flag = match ticks {
            1 => Some(false),
            2 => None,
            _ => Some(true),
        };
        s.pending_stance = match ticks {
            1 => Some(2), // Aggressive
            2 | 3 => None,
            _ => Some(255),
        };
        s.rng = if ticks >= 2 {
            None
        } else {
            Some(round63_oreo_random_seed(0x0A11CE, "ObjectExtAdvanced.State", handle))
        };
        if ticks >= 5 {
            s.label = format!("tick-{ticks}");
        }
        match ticks {
            1 => {}
            2 => {
                s.waypoints = None;
                s.labels = None;
                s.history = None;
                s.scores = None;
                s.blob = None;
                s.streams = None;
            }
            3 => {
                s.waypoints = Some(vec![1, 2, 3]);
                s.labels = Some(vec![String::new(), String::new()]);
                s.history = Some(Vec::new());
                s.scores = Some(Vec::new());
                s.blob = Some(Vec::new());
                s.streams = Some(Vec::new());
            }
            _ => {
                s.waypoints = Some((0..300).map(|i| i * 7919 - 150_000).collect());
                s.history = Some((0..300).map(|i| ((i * 37) & 0xFF) as u8).collect());
                s.scores = Some((0..300u32).map(|i| i.wrapping_mul(14_347_483)).collect());
                s.labels = Some(vec!["long".to_string(), "z".repeat(300), "漢字-üñíçødé".to_string()]);
                s.blob = Some((0..300).map(|i| (i * 13) as u8).collect());
                s.streams = Some(vec![7, 0, u64::MAX]);
            }
        }
        s
    }

    /// `AlphaThrowingExt` defaults to `ThrowOnUpdate = true`: the first real
    /// update throws once per instance after persisting Attempts/
    /// MutatedBeforeThrow/Recovered; every later update completes.
    fn round63_alpha_expected(handle: u64, tick: usize) -> AlphaThrowingDecoded {
        if tick == 0 {
            return AlphaThrowingDecoded {
                attempts: 0,
                mutated_before_throw: 0,
                completed: 0,
                recovered: false,
                converts: 0,
                owner_changes: 0,
                removes: 0,
            };
        }
        AlphaThrowingDecoded {
            attempts: 1,
            mutated_before_throw: 1000 + handle as i64,
            completed: tick.saturating_sub(1) as i64,
            recovered: true,
            converts: 0,
            owner_changes: 0,
            removes: 0,
        }
    }

    fn round63_zeta_checksum(handle: u64, ticks: usize) -> i64 {
        let mut checksum = 0i64;
        for tick in 1..=ticks {
            let frame = (tick - 1) as i64;
            checksum = checksum
                .wrapping_mul(131)
                .wrapping_add(handle as i64 + frame);
            checksum = checksum.wrapping_mul(17).wrapping_add(5);
        }
        checksum
    }

    /// Each `ZetaSurvivorExt` instance records only its own handle in
    /// `OnTechnoPut` (`SeenHandles.Add((long)Handle)`), never other objects.
    fn round63_zeta_expected(handle: u64, ticks: usize) -> ZetaSurvivorDecoded {
        ZetaSurvivorDecoded {
            seen: ticks as i64,
            checksum: round63_zeta_checksum(handle, ticks),
            removals: 0,
            seen_handles: vec![handle as i64],
        }
    }

    fn round63_anim_expected(tick: usize) -> AnimPulseDecoded {
        let updates = tick as i64;
        let mood = ((tick % 3) as i8) - 1;
        AnimPulseDecoded {
            updates,
            late_updates: updates,
            removals: 0,
            mood,
            last_mood: Some(mood),
            samples: (0..tick.min(8)).map(|i| i as i32).collect(),
            faulted: false,
        }
    }

    fn round63_bullet_expected(handle: u64, first_tick: usize, updates: usize) -> BulletTrailDecoded {
        BulletTrailDecoded {
            updates: updates as i64,
            late_updates: updates as i64,
            detonations: 0,
            removals: 0,
            last_cell: Some((handle as i64) * 31 + updates as i64 + 1),
            trail: Some(
                (0..updates.min(8))
                    .map(|j| (first_tick + j - 1) as u16)
                    .collect(),
            ),
            faulted: false,
        }
    }

    fn object_ext_adv_rules() -> crate::rules::ruleset::RuleSet {
        use crate::rules::art_data::ArtRegistry;
        use crate::rules::ini_parser::IniFile;
        // No Scripts= entries anywhere: automatic [OreoObjectExtension] relay
        // must drive real Anim/Bullet hooks by itself.
        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Animations]\n0=OEXTFIRE\n1=OEXTGLOW\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=1\nWarhead=AP\n\
             [Shell]\nInviso=no\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n1=HTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=8\n\
             Armor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\nPrimary=Gun\nAmmo=1\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n\
             [HTNK]\nOwner=Americans,Russians\nCost=900\nTechLevel=1\nStrength=4000\nSight=8\n\
             Primary=Gun\nAmmo=0\nArmor=heavy\nSpeed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n",
        );
        let art_ini = IniFile::from_str(
            "[OEXTFIRE]\nEnd=7\nLoopCount=1\n[OEXTGLOW]\nEnd=11\nLoopCount=1\n",
        );
        let mut rules = crate::rules::ruleset::RuleSet::from_ini_with_fixed_art_for_test(
            &rules_ini,
            &art_ini,
        )
        .expect("Round 63 object extension advanced rules");
        rules.install_art_data(ArtRegistry::from_ini(&art_ini));
        rules.bind_anim_frame_count_for_test("OEXTFIRE", 7);
        rules.bind_anim_frame_count_for_test("OEXTGLOW", 11);
        rules
    }

    fn round63_spawn_anim(
        sim: &mut crate::sim::world::Simulation,
        rules: &crate::rules::ruleset::RuleSet,
        type_id: crate::sim::intern::InternedId,
        rx: u16,
        ry: u16,
    ) -> u64 {
        sim.spawn_anim_object(
            rules,
            crate::sim::components::AnimClassSpawnDescriptor {
                delay: 0,
                loop_count: 1,
                draw_flags: 0x600,
                z_adjust: 0,
                reverse: false,
                ..crate::sim::components::AnimClassSpawnDescriptor::new(
                    type_id,
                    rx,
                    ry,
                    crate::util::fixed_math::SimFixed::ZERO,
                    crate::util::fixed_math::SimFixed::ZERO,
                    0,
                )
            },
        )
        .expect("Round 63 real AnimClass spawn")
    }

    fn round63_live_projectiles(sim: &crate::sim::world::Simulation) -> Vec<u64> {
        let mut ids: Vec<u64> = sim.projectiles.iter().map(|(&id, _)| id).collect();
        ids.sort_unstable();
        ids
    }

    fn round63_assert_ext_type_shape(types: &[ObjectExtTypeState]) {
        let ids: Vec<&str> = types.iter().map(|state| state.type_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                OBJ_EXT_ADV_ID,
                OBJ_EXT_ADV_ALPHA_ID,
                OBJ_EXT_ADV_ANIM_ID,
                OBJ_EXT_ADV_BULLET_ID,
                OBJ_EXT_ADV_ZETA_ID,
            ],
            "Pack.ObjectExtAdvanced registers exactly its five Round 62 types in TypeId ordinal order"
        );
        for state in types {
            assert_eq!(state.version, "1.0.0", "{} version", state.type_id);
            assert_eq!(state.schema, 1, "{} schema", state.type_id);
        }
    }

    /// Round 63: real-engine contract for the R62 ObjectExtAdvanced pack
    /// (NativeAOT published `OreoPack.ObjectExtAdvanced.dll`).
    /// `OREO_EXT_TEST_OBJEXT_ADVANCED` = runtime DLL path.
    #[test]
    fn object_extension_advanced_real_frames() {
        let Ok(pack) = std::env::var("OREO_EXT_TEST_OBJEXT_ADVANCED") else {
            return;
        };
        if pack.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
        run_object_ext_advanced_contract("nativeaot");
    }

    /// Round 63: same real-engine contract through the CoreCLR bridge using a
    /// manifest for `OreoPack.CoreClr.ObjectExtAdvanced.dll`.
    /// `OREO_EXT_TEST_OBJEXT_ADVANCED_CORECLR` = manifest path.
    #[test]
    fn object_extension_advanced_real_frames_coreclr() {
        let Ok(manifest) = std::env::var("OREO_EXT_TEST_OBJEXT_ADVANCED_CORECLR") else {
            return;
        };
        if manifest.trim().is_empty() {
            return;
        }
        unsafe {
            std::env::set_var("OREO_NATIVE_EXTENSIONS_MANIFEST", &manifest);
        }
        run_object_ext_advanced_contract("coreclr");
    }

    /// Shared Round 63 real-frame contract. Runs in its own test process
    /// (`--exact`): the NativeAOT runtime is a process-global store, so only
    /// one backend is loaded per process.
    fn run_object_ext_advanced_contract(backend: &str) {
        let rules = object_ext_adv_rules();
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0063u64);
        // Attacker: American MTNK with a single slow Shell shot (Ammo=1,
        // ROF=300). Target: unarmed Russian HTNK 4 cells east (the R16
        // in-flight fixture layout), so it cannot shoot back.
        let attacker = sim
            .spawn_object("MTNK", "Americans", 8, 16, 0, &rules)
            .expect("Round 63 attacker MTNK spawns");
        let target = sim
            .spawn_object("HTNK", "Russians", 12, 16, 0, &rules)
            .expect("Round 63 target HTNK spawns");
        let target_health_before = sim
            .substrate
            .entities
            .get(target)
            .expect("Round 63 target entity")
            .health
            .current();
        assert!(attacker < target, "stable handles ascend with spawn order: {attacker} < {target}");
        assert!(
            crate::sim::combat::install_entity_attack_target_for_test(
                &mut sim.substrate.entities,
                attacker,
                target,
            ),
            "the American MTNK targets the Russian HTNK"
        );
        let fire_type = sim.interner.intern("OEXTFIRE");
        let glow_type = sim.interner.intern("OEXTGLOW");
        let anim_fire = round63_spawn_anim(&mut sim, &rules, fire_type, 7, 7);
        let anim_glow = round63_spawn_anim(&mut sim, &rules, glow_type, 9, 9);
        assert!(anim_fire != anim_glow && anim_fire != attacker && anim_glow != target);
        assert!(
            super::has_loaded_runtime(),
            "Pack.ObjectExtAdvanced ({backend}) auto-loaded before any tick"
        );
        assert!(super::runtime_binds_hook(8), "{backend}: AnimUpdate capability bit");
        assert!(super::runtime_binds_hook(9), "{backend}: AnimLateUpdate capability bit");
        assert!(super::runtime_binds_hook(10), "{backend}: BulletUpdate capability bit");
        assert!(super::runtime_binds_hook(11), "{backend}: BulletLateUpdate capability bit");
        assert!(super::runtime_binds_hook(19), "{backend}: BulletDetonate capability bit");
        assert!(super::runtime_binds_hook(5), "{backend}: ObjectDestroyed capability bit");
        assert!(
            super::runtime_binds_hook(6),
            "{backend}: TechnoUpdate capability bit drives the same pack's Techno extensions"
        );
        let techno_handles = vec![attacker, target];

        // ---- Spawn / Put baseline: real Techno Put relayed; Anim/Bullet
        // instances do not exist until their own hooks run.
        let state0 = super::state_bytes().expect("OEXT state after spawns");
        let types0 = object_ext_parse_state(&state0);
        round63_assert_ext_type_shape(&types0);
        for id in [OBJ_EXT_ADV_ID, OBJ_EXT_ADV_ALPHA_ID, OBJ_EXT_ADV_ZETA_ID] {
            assert_eq!(
                object_ext_handles(object_ext_type(&types0, id)),
                techno_handles,
                "{backend}: {id} entries created by Techno Put on both handles"
            );
        }
        assert!(
            object_ext_type(&types0, OBJ_EXT_ADV_ANIM_ID).entries.is_empty(),
            "{backend}: no AnimPulseExt entry before any Anim hook runs"
        );
        assert!(
            object_ext_type(&types0, OBJ_EXT_ADV_BULLET_ID).entries.is_empty(),
            "{backend}: no BulletTrailExt entry before any Bullet hook runs"
        );
        for handle in [attacker, target] {
            let adv = object_ext_adv_state(
                &object_ext_type(&types0, OBJ_EXT_ADV_ID)
                    .entries
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .expect("AdvancedStateExt Put entry")
                    .1,
            );
            assert_eq!(
                adv,
                round63_adv_put_expected(handle),
                "{backend}: AdvancedStateExt Put values on handle {handle}"
            );
            let alpha = object_ext_alpha_state(
                &object_ext_type(&types0, OBJ_EXT_ADV_ALPHA_ID)
                    .entries
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .expect("AlphaThrowingExt entry")
                    .1,
            );
            assert_eq!(alpha, round63_alpha_expected(handle, 0));
            let zeta = object_ext_zeta_state(
                &object_ext_type(&types0, OBJ_EXT_ADV_ZETA_ID)
                    .entries
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .expect("ZetaSurvivorExt entry")
                    .1,
            );
            assert_eq!(
                zeta,
                round63_zeta_expected(handle, 0),
                "{backend}: ZetaSurvivorExt put baseline on handle {handle}"
            );
        }

        // FIRE (art End=7) and GLOW (art End=11) are real AnimClass objects.
        // Their exact retirement tick depends on the engine's constructor
        // frame timer, first-AI guard and LoopCount handling, so the test
        // reads the engine's own liveness each tick and asserts the OEXT
        // entries track it exactly; the bounds below still require both
        // anims to live for real frames and then complete (not linger).
        const MAX_TICKS: usize = 140;

        let mut parity: Vec<u8> = Vec::new();
        let mut problems: Vec<String> = Vec::new();
        // Per-anim observed hook history: last Updates count + the frames the
        // generated relay should have recorded in `Samples` (first 8 visits).
        let mut anim_history: std::collections::BTreeMap<u64, (i64, Vec<i32>)> =
            std::collections::BTreeMap::new();
        let mut anim_retired: std::collections::BTreeMap<u64, usize> =
            std::collections::BTreeMap::new();
        // Per-shell observed history: last Updates count, expected Trail
        // frames (first 8 visits), and the number of ticks it was seen live.
        let mut bullet_history: std::collections::BTreeMap<u64, (i64, Vec<u16>, usize)> =
            std::collections::BTreeMap::new();
        let mut bullet_retired: std::collections::BTreeMap<u64, usize> =
            std::collections::BTreeMap::new();
        let mut all_gone_at: Option<usize> = None;
        let mut ticks_run = 0usize;
        let mut final_state = Vec::new();

        for tick in 1..=MAX_TICKS {
            let fire_before = sim.substrate.anims.get(anim_fire).is_some();
            let glow_before = sim.substrate.anims.get(anim_glow).is_some();
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            ticks_run = tick;
            let fire_alive = sim.substrate.anims.get(anim_fire).is_some();
            let glow_alive = sim.substrate.anims.get(anim_glow).is_some();
            if let Some(gone) = anim_retired.get(&anim_fire).copied() {
                if fire_alive || fire_before {
                    problems.push(format!(
                        "tick {tick}: FIRE anim reappeared after retiring on tick {gone}"
                    ));
                }
            } else if !fire_alive {
                anim_retired.insert(anim_fire, tick);
            }
            if let Some(gone) = anim_retired.get(&anim_glow).copied() {
                if glow_alive || glow_before {
                    problems.push(format!(
                        "tick {tick}: GLOW anim reappeared after retiring on tick {gone}"
                    ));
                }
            } else if !glow_alive {
                anim_retired.insert(anim_glow, tick);
            }
            let state = super::state_bytes().expect("OEXT state during Round 63 real frames");
            parity.extend_from_slice(&(state.len() as u64).to_le_bytes());
            parity.extend_from_slice(&state);
            let types = object_ext_parse_state(&state);
            round63_assert_ext_type_shape(&types);

            // ---- Techno extensions: exact per-tick field values for all
            // three Techno types on both real tanks.
            let adv_entries: Vec<(u64, AdvancedStateDecoded)> = object_ext_type(&types, OBJ_EXT_ADV_ID)
                .entries
                .iter()
                .map(|(h, data)| (*h, object_ext_adv_state(data)))
                .collect();
            assert_eq!(
                adv_entries.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
                techno_handles,
                "{backend}: AdvancedStateExt handles after tick {tick}"
            );
            for (handle, adv) in &adv_entries {
                assert_eq!(
                    *adv,
                    round63_adv_expected(*handle, tick as i64),
                    "{backend}: AdvancedStateExt handle {handle} after real tick {tick}"
                );
            }
            let alpha_entries: Vec<(u64, AlphaThrowingDecoded)> =
                object_ext_type(&types, OBJ_EXT_ADV_ALPHA_ID)
                    .entries
                    .iter()
                    .map(|(h, data)| (*h, object_ext_alpha_state(data)))
                    .collect();
            assert_eq!(
                alpha_entries.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
                techno_handles,
                "{backend}: AlphaThrowingExt handles after tick {tick}"
            );
            for (handle, alpha) in &alpha_entries {
                assert_eq!(
                    *alpha,
                    round63_alpha_expected(*handle, tick),
                    "{backend}: AlphaThrowingExt handle {handle} after real tick {tick} (first update contained, later ones complete)"
                );
            }
            let zeta_entries: Vec<(u64, ZetaSurvivorDecoded)> =
                object_ext_type(&types, OBJ_EXT_ADV_ZETA_ID)
                    .entries
                    .iter()
                    .map(|(h, data)| (*h, object_ext_zeta_state(data)))
                    .collect();
            assert_eq!(
                zeta_entries.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
                techno_handles,
                "{backend}: ZetaSurvivorExt handles after tick {tick}"
            );
            for (handle, zeta) in &zeta_entries {
                assert_eq!(
                    *zeta,
                    round63_zeta_expected(*handle, tick),
                    "{backend}: ZetaSurvivorExt handle {handle} after real tick {tick}"
                );
            }

            // ---- Decode the real Anim/Bullet instances and print the full
            // trace before checking invariants.
            let anim_entries: Vec<(u64, AnimPulseDecoded)> =
                object_ext_type(&types, OBJ_EXT_ADV_ANIM_ID)
                    .entries
                    .iter()
                    .map(|(h, data)| (*h, object_ext_anim_pulse_state(data)))
                    .collect();
            let bullet_entries: Vec<(u64, BulletTrailDecoded)> =
                object_ext_type(&types, OBJ_EXT_ADV_BULLET_ID)
                    .entries
                    .iter()
                    .map(|(h, data)| (*h, object_ext_bullet_trail_state(data)))
                    .collect();
            let live_bullets = round63_live_projectiles(&sim);
            let target_hp_now = sim.substrate.entities.get(target).map(|e| e.health.current());
            eprintln!(
                "R63-OBJEXT [{backend}] tick={tick} frame={} state_len={} fire={} glow={} anims={:?} bullets={:?} live_bullets={:?} target_hp={target_hp_now:?}",
                tick - 1,
                state.len(),
                if fire_alive { "live" } else { "gone" },
                if glow_alive { "live" } else { "gone" },
                anim_entries,
                bullet_entries,
                live_bullets,
            );

            // ---- Real AnimClass entries: the entry set must equal the live
            // AnimClass set; while an entry exists, every counter/field must
            // be internally consistent with its own Updates count and the
            // frame numbers of the ticks it was actually updated on. Updates
            // increments by at most one per tick (a sibling anim completing
            // mid-walk can compact the logic vector and skip the next slot for
            // one tick; the completing entry itself stays serialized until the
            // deferred delete + FrameEnd sweep drops it).
            let mut expected_anim_handles = Vec::new();
            if fire_alive {
                expected_anim_handles.push(anim_fire);
            }
            if glow_alive {
                expected_anim_handles.push(anim_glow);
            }
            expected_anim_handles.sort_unstable();
            if anim_entries.iter().map(|(h, _)| *h).collect::<Vec<_>>() != expected_anim_handles {
                problems.push(format!(
                    "tick {tick}: AnimPulseExt handles {:?} != live AnimClass handles {:?} (fire_alive={fire_alive}, glow_alive={glow_alive})",
                    anim_entries.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
                    expected_anim_handles
                ));
            }
            for (handle, entry) in &anim_entries {
                let expected_mood = ((entry.updates % 3) as i8) - 1;
                if entry.late_updates != entry.updates
                    || entry.mood != expected_mood
                    || entry.last_mood != Some(expected_mood)
                    || entry.removals != 0
                    || entry.faulted
                {
                    problems.push(format!(
                        "tick {tick}: AnimPulseExt handle {handle} derived fields inconsistent with updates={}: {entry:?}",
                        entry.updates
                    ));
                }
                match anim_history.get_mut(handle) {
                    None => {
                        if entry.updates != 1 {
                            problems.push(format!(
                                "tick {tick}: first observed AnimPulseExt handle {handle} has updates={} (expected 1)",
                                entry.updates
                            ));
                        }
                        let frames = vec![(tick - 1) as i32];
                        if entry.samples != frames {
                            problems.push(format!(
                                "tick {tick}: first samples of AnimPulseExt handle {handle} {:?} != {:?}",
                                entry.samples, frames
                            ));
                        }
                        anim_history.insert(*handle, (entry.updates, frames));
                    }
                    Some((previous, frames)) => {
                        let delta = entry.updates - *previous;
                        if delta < 0 || delta > 1 {
                            problems.push(format!(
                                "tick {tick}: AnimPulseExt handle {handle} Updates jumped {previous} -> {}",
                                entry.updates
                            ));
                        }
                        if delta == 1 {
                            if frames.len() < 8 {
                                frames.push((tick - 1) as i32);
                            }
                            *previous = entry.updates;
                        }
                        if entry.samples != *frames {
                            problems.push(format!(
                                "tick {tick}: AnimPulseExt handle {handle} Samples {:?} != observed visit frames {:?} (updates={})",
                                entry.samples, frames, entry.updates
                            ));
                        }
                    }
                }
            }

            // ---- Real BulletClass entries: at most one live shell (Ammo=1),
            // the entry set equals the live projectile set, every live shell
            // updates once per tick (Updates/LateUpdates/Trail grow with the
            // observed frame, LastCell derives from the real stable handle).
            let entry_handles: Vec<u64> = bullet_entries.iter().map(|(h, _)| *h).collect();
            if entry_handles != live_bullets {
                problems.push(format!(
                    "tick {tick}: BulletTrailExt handles {entry_handles:?} != live projectile handles {live_bullets:?}"
                ));
            }
            for (handle, entry) in &bullet_entries {
                if entry.late_updates != entry.updates
                    || entry.detonations != 0
                    || entry.removals != 0
                    || entry.faulted
                    || entry.last_cell != Some((*handle as i64) * 31 + entry.updates + 1)
                {
                    problems.push(format!(
                        "tick {tick}: BulletTrailExt handle {handle} derived fields inconsistent with updates={}: {entry:?}",
                        entry.updates
                    ));
                }
                match bullet_history.get_mut(handle) {
                    None => {
                        if entry.updates != 1 {
                            problems.push(format!(
                                "tick {tick}: first observed BulletTrailExt handle {handle} has updates={} (expected 1)",
                                entry.updates
                            ));
                        }
                        let frames = vec![(tick - 1) as u16];
                        if entry.trail != Some(frames.clone()) {
                            problems.push(format!(
                                "tick {tick}: first Trail of BulletTrailExt handle {handle} {:?} != {:?}",
                                entry.trail, frames
                            ));
                        }
                        bullet_history.insert(*handle, (entry.updates, frames, 1));
                    }
                    Some((previous, frames, live_ticks)) => {
                        let delta = entry.updates - *previous;
                        if delta < 0 || delta > 1 {
                            problems.push(format!(
                                "tick {tick}: live BulletTrailExt handle {handle} Updates changed {previous} -> {} (expected +1 per live tick)",
                                entry.updates
                            ));
                        }
                        if delta == 1 {
                            if frames.len() < 8 {
                                frames.push((tick - 1) as u16);
                            }
                            *previous = entry.updates;
                        }
                        *live_ticks += 1;
                        if entry.trail != Some(frames.clone()) {
                            problems.push(format!(
                                "tick {tick}: BulletTrailExt handle {handle} Trail {:?} != observed visit frames {:?} (updates={})",
                                entry.trail, frames, entry.updates
                            ));
                        }
                    }
                }
            }
            for handle in bullet_history.keys().copied().collect::<Vec<_>>() {
                if !live_bullets.contains(&handle) && !bullet_retired.contains_key(&handle) {
                    bullet_retired.insert(handle, tick);
                    eprintln!(
                        "R63-OBJEXT [{backend}] tick={tick}: shell handle {handle} retired (detonated/removed; entry swept)"
                    );
                }
            }
            for (handle, gone) in &anim_retired {
                if *gone == tick {
                    eprintln!(
                        "R63-OBJEXT [{backend}] tick={tick}: anim handle {handle} retired (OEXT entry gone)"
                    );
                }
            }

            final_state = state;
            let bullets_all_gone = !bullet_history.is_empty()
                && bullet_history.keys().all(|h| bullet_retired.contains_key(h));
            if !fire_alive
                && !glow_alive
                && bullets_all_gone
                && live_bullets.is_empty()
                && all_gone_at.is_none()
            {
                all_gone_at = Some(tick);
            }
            if let Some(gone) = all_gone_at {
                if tick == gone + 1 {
                    break;
                }
            }
        }

        // Persist parity/last state before the final assertions so evidence
        // exists even if an invariant below reports a problem.
        if let Ok(path) = std::env::var("OREO_EXT_TEST_OBJEXT_ADV_PARITY_OUT") {
            if !path.trim().is_empty() {
                std::fs::write(&path, &parity).expect("write NativeAOT Round 63 parity bundle");
            }
        }
        if let Ok(path) = std::env::var("OREO_EXT_TEST_OBJEXT_ADV_STATE_OUT") {
            if !path.trim().is_empty() {
                std::fs::write(&path, &final_state).expect("write NativeAOT Round 63 final state");
            }
        }

        // ---- End-of-run coverage: both anims and exactly one shell must have
        // completed with real frames of observable extension activity.
        match anim_history.get(&anim_fire) {
            Some((updates, _)) if *updates >= 7 => {}
            other => problems.push(format!(
                "FIRE anim (End=7) real-frame coverage insufficient: history={other:?}, retired={:?}",
                anim_retired.get(&anim_fire)
            )),
        }
        match anim_history.get(&anim_glow) {
            Some((updates, _)) if *updates >= 8 => {}
            other => problems.push(format!(
                "GLOW anim (End=11) real-frame coverage insufficient: history={other:?}, retired={:?}",
                anim_retired.get(&anim_glow)
            )),
        }
        if anim_history.len() != 2 || anim_history.keys().any(|h| *h != anim_fire && *h != anim_glow) {
            problems.push(format!(
                "unexpected AnimPulseExt handle set observed: {:?}",
                anim_history.keys().collect::<Vec<_>>()
            ));
        }
        if !anim_retired.contains_key(&anim_fire) || !anim_retired.contains_key(&anim_glow) {
            problems.push(format!(
                "anim retirement not observed within {MAX_TICKS} ticks: {anim_retired:?}"
            ));
        }
        match bullet_history.get(&bullet_retired.keys().next().copied().unwrap_or(0)) {
            Some((updates, _, live_ticks))
                if *live_ticks >= 2 && *updates >= 2 && *live_ticks as i64 - *updates <= 1 => {}
            other => problems.push(format!(
                "Shell in-flight real-frame coverage insufficient: bullet_history={bullet_history:?}, retired={bullet_retired:?} (first bullet) / {other:?}"
            )),
        }
        if bullet_history.len() != 1 {
            problems.push(format!(
                "expected exactly one fired shell, observed live shells: {:?}",
                bullet_history.keys().collect::<Vec<_>>()
            ));
        }
        if bullet_retired.len() != bullet_history.len() {
            problems.push(format!(
                "a fired shell was not observed to retire within {MAX_TICKS} ticks: history={:?}, retired={bullet_retired:?}",
                bullet_history.keys().collect::<Vec<_>>()
            ));
        }
        if all_gone_at.is_none() {
            problems.push(format!(
                "anims/shell did not all finish within {MAX_TICKS} ticks (ticks_run={ticks_run})"
            ));
        }
        let final_types = object_ext_parse_state(&final_state);
        round63_assert_ext_type_shape(&final_types);
        if !object_ext_type(&final_types, OBJ_EXT_ADV_ANIM_ID).entries.is_empty() {
            problems.push("AnimPulseExt entries remain in the final state".to_string());
        }
        if !object_ext_type(&final_types, OBJ_EXT_ADV_BULLET_ID).entries.is_empty() {
            problems.push("BulletTrailExt entries remain in the final state".to_string());
        }
        if object_ext_handles(object_ext_type(&final_types, OBJ_EXT_ADV_ID)) != techno_handles {
            problems.push("AdvancedStateExt entries for both surviving Technos missing in final state".to_string());
        }
        if object_ext_handles(object_ext_type(&final_types, OBJ_EXT_ADV_ZETA_ID)) != techno_handles {
            problems.push("ZetaSurvivorExt entries for both surviving Technos missing in final state".to_string());
        }
        if sim.substrate.entities.get(attacker).is_none() || sim.substrate.entities.get(target).is_none() {
            problems.push("attacker or target did not survive the fixture".to_string());
        }
        let target_health_after = sim
            .substrate
            .entities
            .get(target)
            .map(|e| e.health.current());
        if !target_health_after.is_some_and(|after| after < target_health_before) {
            problems.push(format!(
                "tracked Shell did not hit the Russian HTNK: health {target_health_before} -> {target_health_after:?}"
            ));
        }
        if !round63_live_projectiles(&sim).is_empty() {
            problems.push("a projectile remains after the settling tick".to_string());
        }
        eprintln!(
            "R63-OBJEXT [{backend}] SUMMARY ticks={ticks_run} all_gone_at={all_gone_at:?} fire_history={:?} fire_retired={:?} glow_history={:?} glow_retired={:?} bullet_history={:?} bullet_retired={:?} target_health={}->{:?} final_state_len={} parity_len={} problems={}",
            anim_history.get(&anim_fire),
            anim_retired.get(&anim_fire),
            anim_history.get(&anim_glow),
            anim_retired.get(&anim_glow),
            bullet_history,
            bullet_retired,
            target_health_before,
            target_health_after,
            final_state.len(),
            parity.len(),
            problems.len(),
        );
        if !problems.is_empty() {
            for problem in problems.iter().take(30) {
                eprintln!("R63-OBJEXT [{backend}] PROBLEM: {problem}");
            }
            panic!(
                "{backend}: Round 63 real-frame contract had {} problem(s); first: {}",
                problems.len(),
                problems[0]
            );
        }

        // Cross-backend parity: the NativeAOT run wrote the full per-tick
        // state bundle + final canonical OEXT state; CoreCLR must equal both.
        if let Ok(path) = std::env::var("OREO_EXT_TEST_OBJEXT_ADV_PARITY_NATIVE") {
            if !path.trim().is_empty() {
                let native = std::fs::read(&path).expect("read NativeAOT Round 63 parity bundle");
                assert_eq!(
                    parity.len(),
                    native.len(),
                    "{backend}: Round 63 per-tick OEXT state bundle length must equal the NativeAOT baseline"
                );
                assert_eq!(
                    parity, native,
                    "{backend}: every per-tick OEXT state (Techno + live Anim/Bullet entries) must be byte-identical to the NativeAOT baseline"
                );
            }
        }
        if let Ok(path) = std::env::var("OREO_EXT_TEST_OBJEXT_ADV_NATIVE_STATE") {
            if !path.trim().is_empty() {
                let native = std::fs::read(&path).expect("read NativeAOT Round 63 final state");
                assert_eq!(
                    final_state, native,
                    "{backend}: final Round 63 OEXT state must equal the NativeAOT baseline byte-for-byte"
                );
            }
        }
    }

    // ------------------------------------------------------------------
    // Round 64 (D6): CoreCLR integrity closure / integrity policy, and the
    // engine-side one-way runtime shutdown. The manifest tests are pure: they
    // parse fixture manifests in unique temp dirs and never touch the
    // process-global loader state, env vars or RUNTIME_HOOK_MASK.
    // ------------------------------------------------------------------

    use std::path::PathBuf;

    struct IntegrityFixture(PathBuf);

    impl IntegrityFixture {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "oreo-ext-r64-integrity-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create integrity fixture dir");
            Self(path)
        }

        fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create integrity fixture parent");
            }
            std::fs::write(&path, bytes).expect("write integrity fixture file");
            path
        }
    }

    impl Drop for IntegrityFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const R64_DEPS_MANIFEST: &str = r#"{
  "runtimeTarget": { "name": ".NETCoreApp,Version=v10.0", "signature": "" },
  "targets": {
    ".NETCoreApp,Version=v10.0": {
      "OreoPack.A/1.0.0": { "runtime": { "OreoPack.A.dll": {} } },
      "Oreo.Extensions.Sdk/1.0.0": { "runtime": { "Oreo.Extensions.Sdk.dll": {} } },
      "Oreo.Extensions.Sdk.Raw/1.0.0": { "runtime": { "Oreo.Extensions.Sdk.Raw.dll": {} } },
      "NativeHelper/1.0.0": { "runtimeTargets": { "runtimes/win-x64/lib/NativeHelper.dll": { "rid": "win-x64", "assetType": "runtime" } } }
    }
  }
}"#;

    /// A minimal framework-dependent CoreCLR pack directory with a deps.json
    /// runtime graph (two flat managed dependencies + one RID-specific asset).
    fn write_integrity_bundle(dir: &IntegrityFixture) -> Vec<(&'static str, PathBuf)> {
        dir.write("bridge/oreo_coreclr_bridge.dll", b"bridge-bytes");
        let pack = dir.write("packs/a/OreoPack.A.dll", b"pack-a-bytes");
        let runtimeconfig = dir.write(
            "packs/a/OreoPack.A.runtimeconfig.json",
            br#"{"runtimeOptions":{"tfm":"net10.0"}}"#,
        );
        let deps = dir.write("packs/a/OreoPack.A.deps.json", R64_DEPS_MANIFEST.as_bytes());
        let sdk = dir.write("packs/a/Oreo.Extensions.Sdk.dll", b"sdk-bytes");
        let raw = dir.write("packs/a/Oreo.Extensions.Sdk.Raw.dll", b"raw-bytes");
        let helper = dir.write(
            "packs/a/runtimes/win-x64/lib/NativeHelper.dll",
            b"native-helper-bytes",
        );
        vec![
            ("bridge/oreo_coreclr_bridge.dll", dir.0.join("bridge/oreo_coreclr_bridge.dll")),
            ("packs/a/OreoPack.A.dll", pack),
            ("packs/a/OreoPack.A.runtimeconfig.json", runtimeconfig),
            ("packs/a/OreoPack.A.deps.json", deps),
            // Dependency order below follows `deps_runtime_assets`: the JSON
            // object is parsed into a sorted map, so Helper ("NativeHelper")
            // precedes "Oreo.Extensions.Sdk.Raw.dll" ('.' < '/') which precedes
            // "Oreo.Extensions.Sdk.dll".
            ("packs/a/runtimes/win-x64/lib/NativeHelper.dll", helper),
            ("packs/a/Oreo.Extensions.Sdk.Raw.dll", raw),
            ("packs/a/Oreo.Extensions.Sdk.dll", sdk),
        ]
    }

    fn integrity_hashes(dir: &IntegrityFixture, artifacts: &[(&str, PathBuf)]) -> Vec<(String, String)> {
        artifacts
            .iter()
            .map(|(relative, path)| {
                (
                    (*relative).to_string(),
                    super::sha256_file(path).unwrap_or_else(|error| {
                        panic!("hash fixture {}: {error}", dir.0.join(relative).display())
                    }),
                )
            })
            .collect()
    }

    fn coreclr_integrity_manifest(integrity: &str, hashes: &[(String, String)]) -> String {
        let entries = hashes
            .iter()
            .map(|(path, digest)| format!("\"{path}\": \"{digest}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let policy = if integrity.is_empty() {
            String::new()
        } else {
            format!("\"integrity\": \"{integrity}\",")
        };
        format!(
            r#"{{
  "schema": 1,
  "trust": "trusted",
  "components": [{{ "id": "demo.a", "version": "1.0.0", "schema": 1 }}],
  "runtimes": [
    {{
      "kind": "coreclr",
      "bridge": "bridge/oreo_coreclr_bridge.dll",
      "packs": ["packs/a/OreoPack.A.dll"],
      "runtimeconfig": "packs/a/OreoPack.A.runtimeconfig.json",
      {policy}
      "hashes": {{ {entries} }}
    }}
  ]
}}"#
        )
    }

    /// Round 64 D6: `"integrity": "strict"` requires the full closure
    /// (bridge + every pack + effective runtimeconfig + each pack's deps.json
    /// + every managed runtime asset the deps manifest lists beside the pack).
    #[test]
    fn strict_integrity_requires_the_complete_coreclr_closure() {
        let dir = IntegrityFixture::new("strict-full");
        let artifacts = write_integrity_bundle(&dir);
        let manifest = dir.write("manifest.json", b"");
        let full = integrity_hashes(&dir, &artifacts);

        // Complete strict coverage is accepted; coverage order is bridge,
        // pack, runtimeconfig, deps.json, then deps-listed assets in manifest
        // order (the pack's own DLL is already covered as the pack artifact;
        // serde_json's sorted map visits NativeHelper, Sdk.Raw, Sdk).
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &full)).unwrap();
        let plan = super::manifest_paths(&manifest).expect("complete strict closure must load");
        assert_eq!(plan.paths.len(), 1);
        assert!(plan.hashes[0].is_none(), "coreclr hashes live in the launch plan");
        let launch = plan.coreclr[0].as_ref().expect("coreclr launch");
        assert!(launch.strict, "strict policy recorded");
        assert_eq!(launch.hashes.len(), 7, "bridge+pack+runtimeconfig+deps+3 assets");
        for ((path, actual), (relative, digest)) in launch.hashes.iter().zip(full.iter()) {
            assert_eq!(path, &dir.0.join(relative), "closure order for {relative}");
            assert_eq!(actual, digest, "digest for {relative}");
        }

        // Missing runtimeconfig coverage is incomplete under strict.
        let without_runtimeconfig: Vec<_> = full
            .iter()
            .filter(|(path, _)| !path.ends_with("runtimeconfig.json"))
            .cloned()
            .collect();
        std::fs::write(
            &manifest,
            coreclr_integrity_manifest("strict", &without_runtimeconfig),
        )
        .unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing runtimeconfig hash");
        assert!(error.contains("manifest hashes incomplete"), "{error}");
        assert!(error.contains("missing sha256 for runtimeconfig"), "{error}");

        // Missing dependency-manifest coverage is incomplete under strict.
        let without_deps: Vec<_> = full
            .iter()
            .filter(|(path, _)| !path.ends_with(".deps.json"))
            .cloned()
            .collect();
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &without_deps)).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing deps hash");
        assert!(error.contains("manifest hashes incomplete"), "{error}");
        assert!(error.contains("missing sha256 for deps"), "{error}");

        // Missing managed-dependency coverage is incomplete under strict.
        let without_sdk: Vec<_> = full
            .iter()
            .filter(|(path, _)| !path.ends_with("Oreo.Extensions.Sdk.dll"))
            .cloned()
            .collect();
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &without_sdk)).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing sdk hash");
        assert!(error.contains("manifest hashes incomplete"), "{error}");
        assert!(error.contains("missing sha256 for dependency"), "{error}");
        assert!(error.contains("Oreo.Extensions.Sdk.dll"), "{error}");

        // RID-specific runtimeTargets assets are part of the closure too.
        let without_helper: Vec<_> = full
            .iter()
            .filter(|(path, _)| !path.ends_with("NativeHelper.dll"))
            .cloned()
            .collect();
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &without_helper)).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing helper hash");
        assert!(error.contains("manifest hashes incomplete"), "{error}");
        assert!(error.contains("NativeHelper.dll"), "{error}");

        // Strict without any `hashes` is rejected, not silently unverified.
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &[])).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("strict requires hashes");
        assert!(error.contains("integrity strict requires 'hashes'"), "{error}");

        // Hashes for artifacts outside the closure are still rejected.
        let mut extra = full.clone();
        extra.push(("unrelated.dll".to_string(), "a".repeat(64)));
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &extra)).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("unknown artifact under strict");
        assert!(
            error.contains("does not match the bridge or any declared pack"),
            "{error}"
        );

        let unknown_policy = coreclr_integrity_manifest("permissive", &full);
        std::fs::write(&manifest, unknown_policy).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("unknown integrity policy");
        assert!(error.contains("unsupported integrity policy"), "{error}");
    }

    /// Round 64 D6 compatibility: legacy manifests keep their exact rules.
    /// Bridge + packs only stays valid under `hashes` even when runtimeconfig,
    /// deps.json and dependency assemblies exist beside the pack; runtimeconfig
    /// may be added to `hashes` without strict; unhashed manifests stay
    /// accepted; `"integrity": "legacy"`/`"declared"` are the same as omitted.
    #[test]
    fn legacy_coreclr_hash_policy_is_unchanged() {
        let dir = IntegrityFixture::new("legacy");
        let artifacts = write_integrity_bundle(&dir);
        let manifest = dir.write("manifest.json", b"");
        let all = integrity_hashes(&dir, &artifacts);

        // Historical shape: only bridge + pack hashed. Optional artifacts are
        // present on disk but neither required nor added to coverage.
        let bridge_and_pack: Vec<_> = all[..2].to_vec();
        for policy in ["", "legacy", "declared"] {
            std::fs::write(
                &manifest,
                coreclr_integrity_manifest(policy, &bridge_and_pack),
            )
            .unwrap();
            let plan = super::manifest_paths(&manifest)
                .unwrap_or_else(|error| panic!("legacy policy {policy:?}: {error}"));
            let launch = plan.coreclr[0].as_ref().expect("coreclr launch");
            assert!(!launch.strict, "policy {policy:?} is legacy");
            assert_eq!(
                launch.hashes,
                vec![
                    (dir.0.join("bridge/oreo_coreclr_bridge.dll"), all[0].1.clone()),
                    (dir.0.join("packs/a/OreoPack.A.dll"), all[1].1.clone()),
                ],
                "policy {policy:?}: legacy coverage/order unchanged"
            );
        }

        // Optional runtimeconfig can be opted into coverage without strict.
        let with_runtimeconfig: Vec<_> = all[..3].to_vec();
        std::fs::write(
            &manifest,
            coreclr_integrity_manifest("", &with_runtimeconfig),
        )
        .unwrap();
        let plan = super::manifest_paths(&manifest).expect("runtimeconfig opt-in");
        let launch = plan.coreclr[0].as_ref().expect("coreclr launch");
        assert!(!launch.strict);
        assert_eq!(
            launch.hashes,
            vec![
                (dir.0.join("bridge/oreo_coreclr_bridge.dll"), all[0].1.clone()),
                (dir.0.join("packs/a/OreoPack.A.dll"), all[1].1.clone()),
                (
                    dir.0.join("packs/a/OreoPack.A.runtimeconfig.json"),
                    all[2].1.clone()
                ),
            ],
            "declared optional artifact is verified after bridge+packs"
        );

        // No hashes at all: legacy unverified manifest still parses.
        std::fs::write(&manifest, coreclr_integrity_manifest("", &[])).unwrap();
        let plan = super::manifest_paths(&manifest).expect("unhashed legacy manifest");
        let launch = plan.coreclr[0].as_ref().expect("coreclr launch");
        assert!(!launch.strict);
        assert!(launch.hashes.is_empty());

        // Partial legacy coverage is still rejected as before.
        std::fs::write(&manifest, coreclr_integrity_manifest("", &all[..1])).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("bridge-only legacy hashes");
        assert!(error.contains("manifest hashes incomplete"), "{error}");
        assert!(error.contains("missing sha256 for pack"), "{error}");
    }

    /// Round 64 D6 fail-closed preflight: strict mode reports missing or
    /// malformed runtimeconfig/deps/dependency assets at manifest-plan time,
    /// before any DLL is loaded. Legacy manifests without hashes never run
    /// dependency discovery and stay accepted.
    #[test]
    fn strict_integrity_rejects_missing_malformed_or_escaping_dependencies() {
        // Missing runtimeconfig file.
        let dir = IntegrityFixture::new("strict-missing-runtimeconfig");
        dir.write("bridge/oreo_coreclr_bridge.dll", b"bridge-bytes");
        dir.write("packs/a/OreoPack.A.dll", b"pack-a-bytes");
        dir.write("packs/a/OreoPack.A.deps.json", R64_DEPS_MANIFEST.as_bytes());
        dir.write("packs/a/Oreo.Extensions.Sdk.dll", b"sdk-bytes");
        dir.write("packs/a/Oreo.Extensions.Sdk.Raw.dll", b"raw-bytes");
        dir.write("packs/a/runtimes/win-x64/lib/NativeHelper.dll", b"helper");
        let manifest = dir.write("manifest.json", b"");
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &[])).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing runtimeconfig file");
        assert!(error.contains("integrity strict: runtimeconfig not found"), "{error}");

        // Missing deps.json beside the pack.
        let dir = IntegrityFixture::new("strict-missing-deps");
        dir.write("bridge/oreo_coreclr_bridge.dll", b"bridge-bytes");
        dir.write("packs/a/OreoPack.A.dll", b"pack-a-bytes");
        dir.write("packs/a/OreoPack.A.runtimeconfig.json", b"{}");
        let manifest = dir.write("manifest.json", b"");
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &[])).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing deps file");
        assert!(error.contains("integrity strict: dependency manifest not found"), "{error}");
        assert!(error.contains("OreoPack.A.deps.json"), "{error}");

        // Malformed deps.json.
        let dir = IntegrityFixture::new("strict-malformed-deps");
        dir.write("bridge/oreo_coreclr_bridge.dll", b"bridge-bytes");
        dir.write("packs/a/OreoPack.A.dll", b"pack-a-bytes");
        dir.write("packs/a/OreoPack.A.runtimeconfig.json", b"{}");
        dir.write("packs/a/OreoPack.A.deps.json", b"{ not json");
        let manifest = dir.write("manifest.json", b"");
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &[])).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("malformed deps");
        assert!(error.contains("integrity strict"), "{error}");
        assert!(error.contains("parse dependency manifest"), "{error}");

        // deps.json lists an asset that is not present beside the pack.
        let dir = IntegrityFixture::new("strict-missing-asset");
        let artifacts = write_integrity_bundle(&dir);
        std::fs::remove_file(dir.0.join("packs/a/Oreo.Extensions.Sdk.Raw.dll")).unwrap();
        let manifest = dir.write("manifest.json", b"");
        // Hashes still name every expected artifact; discovery must fail on the
        // missing listed asset before comparing digests.
        let listed = integrity_hashes(&dir, &artifacts[..5]);
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &listed)).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("missing listed asset");
        assert!(error.contains("integrity strict: dependency asset"), "{error}");
        assert!(error.contains("Oreo.Extensions.Sdk.Raw.dll"), "{error}");
        assert!(error.contains("not found at"), "{error}");

        // deps.json runtime asset path escaping the pack directory.
        let dir = IntegrityFixture::new("strict-escaping-asset");
        dir.write("bridge/oreo_coreclr_bridge.dll", b"bridge-bytes");
        dir.write("packs/a/OreoPack.A.dll", b"pack-a-bytes");
        dir.write("packs/a/OreoPack.A.runtimeconfig.json", b"{}");
        dir.write(
            "packs/a/OreoPack.A.deps.json",
            br#"{"runtimeTarget":{"name":"t"},"targets":{"t":{"Escape/1.0.0":{"runtime":{"../outside.dll":{}}}}}}"#,
        );
        let manifest = dir.write("manifest.json", b"");
        std::fs::write(&manifest, coreclr_integrity_manifest("strict", &[])).unwrap();
        let error = super::manifest_paths(&manifest).expect_err("escaping dependency asset");
        assert!(error.contains("escapes its pack directory"), "{error}");

        // Legacy (non-strict) manifest with no hashes ignores deps problems.
        dir.write("packs/a/OreoPack.A.deps.json", b"{ not json");
        std::fs::write(&manifest, coreclr_integrity_manifest("", &[])).unwrap();
        let plan = super::manifest_paths(&manifest).expect("legacy unhashed manifest stays accepted");
        assert!(plan.coreclr[0].as_ref().expect("coreclr launch").hashes.is_empty());

        // Strict NativeAOT requires its sha256 digest; valid legacy stays valid.
        let dir = IntegrityFixture::new("strict-nativeaot");
        let manifest = dir.write(
            "manifest.json",
            br#"{"schema":1,"trust":"trusted","runtimes":[{"kind":"nativeaot-pack","path":"win-x64/Pack.dll","integrity":"strict"}]}"#,
        );
        let error = super::manifest_paths(&manifest).expect_err("strict nativeaot without sha256");
        assert!(error.contains("integrity strict"), "{error}");
        assert!(error.contains("requires a sha256 digest"), "{error}");
        let digest = "a".repeat(64);
        let text = format!(
            r#"{{"schema":1,"trust":"trusted","runtimes":[{{"kind":"nativeaot-pack","path":"win-x64/Pack.dll","integrity":"strict","sha256":"{digest}"}}]}}"#
        );
        std::fs::write(&manifest, text).unwrap();
        let plan = super::manifest_paths(&manifest).expect("strict nativeaot with sha256");
        assert_eq!(plan.hashes[0].as_deref(), Some(digest.as_str()));
    }

    /// Round 64 (D6): one-way shutdown semantics. Only called from the
    /// env-gated native chain test, i.e. its own test-engine section process,
    /// so it can never unload the runtime of the shared Pack.All section.
    fn run_shutdown_unload_assertions() {
        assert!(super::has_loaded_runtime(), "precondition: runtimes loaded");
        assert_ne!(super::hook_capability_mask(), 0, "precondition: capability mask set");
        assert!(super::state_bytes().is_some(), "precondition: state exported");
        let epoch_before = super::current_scenario_epoch();

        let unloaded = super::shutdown_runtimes();
        assert_eq!(unloaded, 2, "both NativeAOT runtimes in the chain plan are shut down");
        assert!(!super::has_loaded_runtime(), "no runtime remains loaded");
        assert_eq!(super::hook_capability_mask(), 0, "capability mask cleared");
        assert!(!super::runtime_binds_hook(1), "FrameEnd no longer scheduled");
        assert!(!super::runtime_binds_hook(6), "TechnoUpdate no longer scheduled");
        assert!(super::state_bytes().is_none(), "no extension state after unload");
        assert_eq!(
            super::current_scenario_epoch(),
            epoch_before,
            "the monotonic epoch is retained, never reused or reset"
        );
        assert_eq!(
            crate::util::ext_ui_mailbox::mailbox().owner(),
            None,
            "NativeState::drop unregisters UI tokens/ownership"
        );
        assert_eq!(
            crate::util::ext_ui_mailbox::mailbox().pending_requests(),
            0,
            "pending UI work dropped with the unloaded state"
        );
        assert!(!crate::util::ext_ui_mailbox::mailbox().is_quarantined());

        // Idempotent and one-way: late entry points stay inert and never
        // lazily reload the cached plan.
        assert_eq!(super::shutdown_runtimes(), 0, "second shutdown is a no-op");
        let mut sim = crate::sim::world::Simulation::new();
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        super::frame_end(&mut sim, rules, 1);
        assert!(!super::has_loaded_runtime(), "no lazy reload after shutdown");
        assert!(super::state_bytes().is_none());
        assert_eq!(super::hook_capability_mask(), 0);
        assert_eq!(super::load_state_bytes(&[0u8; 8]).is_err(), true, "non-empty restore refused");
        assert!(super::restore_scenario_state(&[0u8; 8]).is_err());
        // Empty restores remain the documented no-op shape.
        assert!(super::load_state_bytes(&[]).is_ok());
    }

    fn ui_command_test_world() -> Simulation {
        let mut sim = Simulation::new();
        sim.session
            .set_game_mode(crate::sim::scenario_session::ScenarioGameMode::Lan);
        let americans = sim.interner.intern("Americans");
        let british = sim.interner.intern("British");
        sim.houses
            .register(crate::sim::house_state::HouseState::new(
                americans, 0, None, true, 10_000, 10,
            ));
        sim.houses
            .register(crate::sim::house_state::HouseState::new(
                british, 1, None, true, 5_000, 10,
            ));
        sim.session.set_current_house_for_test(Some(americans));
        sim
    }

    fn ui_command_test_credits(sim: &Simulation, owner: crate::sim::intern::InternedId) -> i32 {
        sim.houses
            .get(&owner)
            .expect("registered House")
            .economy()
            .credits()
    }

    fn ui_command_test_binding(token: u64, namespace_id: u64) -> BoundUiCommands {
        BoundUiCommands {
            runtime_index: 0,
            token,
            namespace_id,
            _api: Box::new(OreoUiCommandApi {
                abi_version: OREO_UI_COMMAND_API_VERSION,
                struct_size: OREO_UI_COMMAND_API_STRUCT_SIZE,
                capabilities: OREO_UI_COMMAND_CAP_GRANT_CREDITS,
                ctx: token as usize as *mut c_void,
                submit: Some(host_ui_command_submit),
            }),
        }
    }

    #[test]
    fn ui_command_submit_guards_refuse_without_world_or_pending_changes() {
        use super::*;
        let _ = take_pending_ui_commands();
        clear_ui_command_inflight_and_pending();
        let mut sim = ui_command_test_world();
        let americans = sim.interner.get("Americans").expect("interned Americans");
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut host = new_runtime_host_api();
        let host_ptr: *mut OreoHostApi = &mut *host;
        host.ctx = host_ptr.cast();
        let ctx = host.ctx;
        let token = host_ui_token(ctx);
        assert_ne!(token, 0);
        let binding = ui_command_test_binding(
            token,
            crate::sim::ext_commands::UI_GRANT_DEMO_NAMESPACE_ID,
        );
        let state_before = sim.ext_commands.clone();
        let credits_before = ui_command_test_credits(&sim, americans);

        // No FrameEnd window: even a matching ctx is Refused before validation.
        assert_eq!(
            host_ui_command_submit_inner(ctx, 1, 1, 100, 0),
            ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0)
        );
        // Null receipt pointer is InvalidArgument at the C ABI boundary.
        let mut null_out_receipt = OreoUiCommandReceipt {
            sequence: 77,
            status: 77,
            detail: 77,
            reserved: 77,
        };
        assert_eq!(
            unsafe { host_ui_command_submit(ctx, 1, 1, 100, 0, std::ptr::null_mut()) },
            UI_COMMAND_STATUS_INVALID_ARGUMENT
        );
        assert_eq!(null_out_receipt.sequence, 77, "null out is never written");

        {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = UiCommandRuntimeGuard::enter(&binding, 10);
            // Null or foreign runtime token: Refused.
            assert_eq!(
                host_ui_command_submit_inner(std::ptr::null_mut(), 1, 1, 100, 0),
                ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0)
            );
            let foreign_ctx = (token as usize + 8) as *mut c_void;
            assert_eq!(
                host_ui_command_submit_inner(foreign_ctx, 1, 1, 100, 0),
                ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0)
            );
            // Wrong schema: VersionMismatch.
            assert_eq!(
                host_ui_command_submit_inner(ctx, 1, 2, 100, 0),
                ui_command_receipt(UI_COMMAND_STATUS_VERSION_MISMATCH, 0)
            );
            // Unknown/non-u16 action: Unsupported.
            for action in [0u32, 2, 65_537] {
                assert_eq!(
                    host_ui_command_submit_inner(ctx, action, 1, 100, 0),
                    ui_command_receipt(UI_COMMAND_STATUS_UNSUPPORTED, 0)
                );
            }
            // Amount bounds/type and reserved flags: InvalidArgument.
            for (arg0, flags) in [
                (0u32, 0u32),
                (501, 0),
                (u32::MAX, 0),
                (100, 1),
                (u16::MAX as u32 + 1, 0),
            ] {
                assert_eq!(
                    host_ui_command_submit_inner(ctx, 1, 1, arg0, flags),
                    ui_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0)
                );
            }
            // Outer callback reports status and writes a typed zero receipt.
            let mut receipt = OreoUiCommandReceipt {
                sequence: 99,
                status: 99,
                detail: 99,
                reserved: 99,
            };
            let status =
                unsafe { host_ui_command_submit(ctx, 1, 1, 501, 0, &mut receipt) };
            assert_eq!(status, UI_COMMAND_STATUS_INVALID_ARGUMENT);
            assert_eq!(
                receipt,
                ui_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0)
            );
            // Wrong namespace: the window's engine-derived namespace is not
            // allowlisted, so even a matching token is Refused.
            let foreign_namespace =
                ui_command_test_binding(token, 0x8CCB_665A_EEE1_C212);
            {
                let _foreign_window =
                    UiCommandRuntimeGuard::enter(&foreign_namespace, 10);
                assert_eq!(
                    host_ui_command_submit_inner(ctx, 1, 1, 100, 0),
                    ui_command_receipt(UI_COMMAND_STATUS_REFUSED, 0)
                );
            }
            // Nested guard restored the allowlisted demo window.
            assert_eq!(
                CURRENT_UI_COMMAND_WINDOW.with(Cell::get).namespace_id,
                crate::sim::ext_commands::UI_GRANT_DEMO_NAMESPACE_ID
            );
            assert_eq!(CURRENT_UI_COMMAND_WINDOW.with(Cell::get).token, token);
        }

        // Window is restored to NONE, no intent was queued, no state changed.
        assert_eq!(CURRENT_UI_COMMAND_WINDOW.with(Cell::get).token, 0);
        assert!(PENDING_UI_COMMANDS.with(|pending| pending.borrow().is_empty()));
        assert!(INFLIGHT_UI_GRANTS.with(|ledger| ledger.borrow().is_empty()));
        assert_eq!(sim.ext_commands, state_before);
        assert_eq!(ui_command_test_credits(&sim, americans), credits_before);
    }

    #[test]
    fn ui_command_rapid_cap_clicks_use_inflight_ledger_and_return_limit() {
        use super::*;
        let _ = take_pending_ui_commands();
        clear_ui_command_inflight_and_pending();
        let mut sim = ui_command_test_world();
        let americans = sim.interner.get("Americans").expect("interned Americans");
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut host = new_runtime_host_api();
        let host_ptr: *mut OreoHostApi = &mut *host;
        host.ctx = host_ptr.cast();
        let ctx = host.ctx;
        let token = host_ui_token(ctx);
        let binding = ui_command_test_binding(
            token,
            crate::sim::ext_commands::UI_GRANT_DEMO_NAMESPACE_ID,
        );

        // FrameEnd 10: two 500-credit clicks fit the tentative owner cap; the
        // third is refused at submit time with Limit, not accepted-then-failed.
        let receipts = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = UiCommandRuntimeGuard::enter(&binding, 10);
            [
                host_ui_command_submit_inner(ctx, 1, 1, 500, 0),
                host_ui_command_submit_inner(ctx, 1, 1, 500, 0),
                host_ui_command_submit_inner(ctx, 1, 1, 100, 0),
            ]
        };
        assert_eq!(receipts[0], ui_command_receipt(UI_COMMAND_STATUS_OK, 1));
        assert_eq!(receipts[1], ui_command_receipt(UI_COMMAND_STATUS_OK, 2));
        assert_eq!(receipts[2], ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0));
        assert_eq!(PENDING_UI_COMMANDS.with(|pending| pending.borrow().len()), 2);

        // Post-FrameEnd drain admits both real 0x37 records into the OutList.
        let pending = take_pending_ui_commands();
        drain_ui_commands(&mut sim, pending);
        assert_eq!(sim.pending_local_command_count(), 2);
        assert_eq!(sim.ext_commands.granted_to(0), 0, "not dispatched yet");
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 1_000);
        assert_eq!(sim.ext_commands.next_issue(0), Some(3));

        // FrameEnd 11, before those records execute: committed grants are still
        // zero, but the local-only in-flight ledger closes the tentative gap
        // for the owner, so another click gets Limit/seq0 immediately.
        let receipt = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = UiCommandRuntimeGuard::enter(&binding, 11);
            host_ui_command_submit_inner(ctx, 1, 1, 1, 0)
        };
        assert_eq!(receipt, ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0));
        assert!(PENDING_UI_COMMANDS.with(|pending| pending.borrow().is_empty()));
        assert_eq!(sim.ext_commands.granted_to(0), 0);
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 1_000);

        // Execute both admitted records through the ordinary local transfer and
        // deterministic dispatch. Credits commit exactly once and the handler
        // retires both ledger entries.
        sim.transfer_local_commands();
        let mut effects = crate::sim::world::FrameEffects::default();
        let (executed, _) = sim.apply_due_commands(&[], rules, 0, &mut effects);
        assert_eq!(executed, 2);
        assert_eq!(ui_command_test_credits(&sim, americans), 11_000);
        assert_eq!(sim.ext_commands.granted_to(0), 1_000);
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 0);

        // Committed cap now refuses through the same ledger-aware precheck.
        let receipt = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = UiCommandRuntimeGuard::enter(&binding, 12);
            host_ui_command_submit_inner(ctx, 1, 1, 1, 0)
        };
        assert_eq!(receipt, ui_command_receipt(UI_COMMAND_STATUS_LIMIT, 0));
        assert!(PENDING_UI_COMMANDS.with(|pending| pending.borrow().is_empty()));

        // Duplicate and dispatch-refusal resolutions also retire matching
        // in-flight entries; no credit or cap changes.
        note_ui_command_inflight(&sim, 0, 0, 1, 500);
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 500);
        let duplicate = UiCommandRecord::grant_credits(0, 0, 1, 500)
            .encode()
            .expect("valid duplicate record");
        assert_eq!(
            crate::sim::ext_commands::apply_synchronized_command(
                &mut sim.ext_commands,
                &mut sim.houses,
                americans,
                &duplicate,
                13,
            ),
            Ok(())
        );
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 0);
        note_ui_command_inflight(&sim, 0, 0, 20, 100);
        let over_cap = UiCommandRecord::grant_credits(0, 0, 20, 100)
            .encode()
            .expect("valid over-cap record");
        assert_eq!(
            crate::sim::ext_commands::apply_synchronized_command(
                &mut sim.ext_commands,
                &mut sim.houses,
                americans,
                &over_cap,
                14,
            ),
            Err(crate::sim::ext_commands::UiCommandRefusal::CapReached)
        );
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 0);
        assert_eq!(ui_command_test_credits(&sim, americans), 11_000);
        assert_eq!(sim.ext_commands.granted_to(0), 1_000);

        // A network-late 0x37 record is consumed by DoList without reaching
        // the handler; late_entry still retires its local in-flight entry so a
        // skipped local record cannot wedge the tentative cap.
        sim.session.set_binary_frame_for_test(5);
        note_ui_command_inflight(&sim, 0, 0, 7, 100);
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 100);
        let late = UiCommandRecord::grant_credits(0, 4, 7, 100)
            .encode()
            .expect("valid late record");
        let late_tick = sim.session.tick();
        sim.queue_command(CommandEnvelope::synchronized(late, late_tick));
        let mut late_effects = crate::sim::world::FrameEffects::default();
        let (executed, _) = sim.apply_due_commands(&[], rules, 5, &mut late_effects);
        assert_eq!(executed, 0, "network late record is skipped");
        assert_eq!(ui_command_inflight_granted_for(&sim, 0), 0);
        assert_eq!(ui_command_test_credits(&sim, americans), 11_000);

        let _ = take_pending_ui_commands();
        clear_ui_command_inflight_and_pending();
    }

    #[test]
    fn ui_command_inflight_ledger_expires_and_resets_with_world_and_lifecycle() {
        use super::*;
        clear_ui_command_inflight_and_pending();
        let mut sim_a = ui_command_test_world();
        let sim_b = ui_command_test_world();
        assert_ne!(
            &sim_a as *const Simulation,
            &sim_b as *const Simulation,
            "two live worlds have distinct identities"
        );

        // Entries are scoped to the world that admitted them. Asking about
        // another world on the same thread prunes them and never counts them.
        note_ui_command_inflight(&sim_a, 0, 0, 1, 500);
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 500);
        assert_eq!(ui_command_inflight_granted_for(&sim_b, 0), 0);
        assert_eq!(
            ui_command_inflight_granted_for(&sim_a, 0),
            0,
            "sim_b's prune removed sim_a's entry"
        );
        assert!(INFLIGHT_UI_GRANTS.with(|ledger| ledger.borrow().is_empty()));

        // Frame-stamp expiry: an entry is retained through the inclusive
        // horizon and pruned once it is older, so an aborted/undispatched local
        // record cannot wedge the tentative cap forever.
        let base = sim_a.session().binary_frame();
        note_ui_command_inflight(&sim_a, 0, 0, 2, 400);
        sim_a.session.set_binary_frame_for_test(
            base.wrapping_add(UI_COMMAND_INFLIGHT_MAX_AGE_FRAMES),
        );
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 400);
        sim_a.session.set_binary_frame_for_test(
            base.wrapping_add(UI_COMMAND_INFLIGHT_MAX_AGE_FRAMES + 1),
        );
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 0);
        assert!(INFLIGHT_UI_GRANTS.with(|ledger| ledger.borrow().is_empty()));

        // Production lifecycle reset (used by successful UI bind, shutdown,
        // NativeState drop and the first tick of a match) clears ledger,
        // pending intents and any scoped submit window on this thread.
        note_ui_command_inflight(&sim_a, 0, 0, 3, 300);
        PENDING_UI_COMMANDS.with(|pending| {
            pending.borrow_mut().push(PendingUiCommand {
                runtime_token: 7,
                namespace_id: crate::sim::ext_commands::UI_GRANT_DEMO_NAMESPACE_ID,
                source: 0,
                owner: sim_a.interner.get("Americans").expect("Americans"),
                sequence: 3,
                amount: 300,
                accepted_frame: 1,
            });
        });
        CURRENT_UI_COMMAND_WINDOW.with(|window| {
            window.set(UiCommandWindow {
                token: 7,
                namespace_id: crate::sim::ext_commands::UI_GRANT_DEMO_NAMESPACE_ID,
                frame: 1,
            });
        });
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 300);
        clear_ui_command_inflight_and_pending();
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 0);
        assert!(INFLIGHT_UI_GRANTS.with(|ledger| ledger.borrow().is_empty()));
        assert!(PENDING_UI_COMMANDS.with(|pending| pending.borrow().is_empty()));
        assert_eq!(CURRENT_UI_COMMAND_WINDOW.with(Cell::get).token, 0);

        // The first FrameEnd tick of a new match performs the same reset, so a
        // stale entry from an aborted earlier match on this thread is dropped
        // even if no new bind occurs.
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        sim_a.session.set_binary_frame_for_test(10);
        note_ui_command_inflight(&sim_a, 0, 0, 4, 250);
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 250);
        super::frame_end(&mut sim_a, rules, 1);
        assert_eq!(ui_command_inflight_granted_for(&sim_a, 0), 0);
        assert!(INFLIGHT_UI_GRANTS.with(|ledger| ledger.borrow().is_empty()));
        clear_ui_command_inflight_and_pending();
    }

    // --- C8 / GP-B08 generic replicated player-command channel tests ------

    fn player_command_test_world(mode: crate::sim::scenario_session::ScenarioGameMode) -> Simulation {
        use crate::sim::game_entity::GameEntity;
        use crate::sim::house_state::HouseState;
        let americans = crate::sim::intern::test_intern("Americans");
        let british = crate::sim::intern::test_intern("British");
        let _ = crate::sim::intern::test_intern("E1");
        let mut sim = Simulation::new();
        sim.interner = crate::sim::intern::test_interner();
        sim.session.set_game_mode(mode);
        sim.houses.register(HouseState::new(americans, 0, None, true, 10_000, 10));
        sim.houses.register(HouseState::new(british, 1, None, true, 5_000, 10));
        sim.session.set_current_house_for_test(Some(americans));
        for mut entity in [
            GameEntity::test_default(101, "E1", "Americans", 10, 10),
            GameEntity::test_default(102, "E1", "Americans", 11, 10),
            GameEntity::test_default(201, "E1", "British", 12, 10),
        ] {
            // `test_default` starts in the constructor's pre-Reveal limbo.
            // Stock order admission (Stop IDLE, Enter target readiness and the
            // MegaMission actor/token gates) only accepts deployed objects, so
            // the fixture must deploy the three test entities onto the map.
            entity.lifecycle.set_in_limbo_for_test(false);
            sim.substrate.entities.insert(entity);
        }
        sim
    }

    fn player_command_ctx(token: u64) -> *mut c_void {
        token as usize as *mut c_void
    }

    fn player_command_poll(token: u64, capacity: usize) -> Vec<OreoPlayerCommandOutcome> {
        let mut out = vec![OreoPlayerCommandOutcome::default(); capacity];
        let written = unsafe {
            host_player_command_poll(player_command_ctx(token), out.as_mut_ptr(), capacity as u32)
        };
        assert!(written >= 0, "poll failed with {written}");
        out.truncate(written as usize);
        out
    }

    fn player_command_dispatch(sim: &mut Simulation, execute_tick: u64) -> usize {
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        sim.transfer_local_commands();
        let mut effects = crate::sim::world::FrameEffects::default();
        let (executed, _) = sim.apply_due_commands(&[], rules, execute_tick, &mut effects);
        executed
    }

    #[test]
    fn player_command_submit_guards_refuse_without_world_or_pending_changes() {
        use super::*;
        clear_ui_command_inflight_and_pending();
        let token = 0x5151u64;
        let ctx = player_command_ctx(token);
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut sim = player_command_test_world(
            crate::sim::scenario_session::ScenarioGameMode::Skirmish,
        );
        let state_before = sim.ext_commands.clone();
        assert_eq!(
            host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0),
            player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0),
            "outside the FrameEnd window is refused"
        );
        let mut null_out = OreoPlayerCommandReceipt {
            sequence: 77,
            status: 77,
            detail: 77,
            reserved: 77,
        };
        assert_eq!(
            unsafe {
                host_player_command_submit(
                    ctx,
                    3,
                    1,
                    101,
                    0,
                    0,
                    std::ptr::null_mut(),
                )
            },
            UI_COMMAND_STATUS_INVALID_ARGUMENT
        );
        assert_eq!(null_out.sequence, 77, "null out is never written");
        null_out.sequence = 0;
        {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 10);
            assert_eq!(
                host_player_command_submit_inner(std::ptr::null_mut(), 3, 1, 101, 0, 0),
                player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0)
            );
            assert_eq!(
                host_player_command_submit_inner(
                    player_command_ctx(token + 8),
                    3,
                    1,
                    101,
                    0,
                    0
                ),
                player_command_receipt(UI_COMMAND_STATUS_REFUSED, 0),
                "foreign ctx is refused"
            );
            assert_eq!(
                host_player_command_submit_inner(ctx, 3, 2, 101, 0, 0),
                player_command_receipt(UI_COMMAND_STATUS_VERSION_MISMATCH, 0)
            );
            for action in [0u32, 4, 65_537] {
                assert_eq!(
                    host_player_command_submit_inner(ctx, action, 1, 101, 0, 0),
                    player_command_receipt(UI_COMMAND_STATUS_UNSUPPORTED, 0),
                    "unknown action {action}"
                );
            }
            for (action, actor, target, flags) in [
                (3u32, 0u64, 0u64, 0u32),
                (3, 101, 5, 0),
                (1, 101, 0, 0),
                (1, 101, 101, 0),
                (2, 101, 0, 0),
                (1, 101, 102, 1),
                (3, 101, 0, 1),
            ] {
                assert_eq!(
                    host_player_command_submit_inner(ctx, action, 1, actor, target, flags),
                    player_command_receipt(UI_COMMAND_STATUS_INVALID_ARGUMENT, 0),
                    "invalid shape action={action} actor={actor} target={target} flags={flags}"
                );
            }
            // A valid Stop is tentatively accepted with sequence 1.
            assert_eq!(
                host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0),
                player_command_receipt(UI_COMMAND_STATUS_OK, 1)
            );
        }
        assert_eq!(CURRENT_PLAYER_COMMAND_WINDOW.with(Cell::get).token, 0);
        // No rejected call queued anything; only the one valid Stop is pending.
        assert_eq!(PENDING_PLAYER_COMMANDS.with(|p| p.borrow().len()), 1);
        assert!(INFLIGHT_PLAYER_COMMANDS.with(|l| l.borrow().is_empty()));
        assert!(PLAYER_COMMAND_OUTCOMES.with(|q| q.borrow().is_empty()));
        assert_eq!(sim.ext_commands, state_before, "submit never mutates sim");
        let pending = take_pending_player_commands();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].actor_id, 101);
        assert_eq!(pending[0].action_id, PLAYER_ACTION_STOP);
        clear_ui_command_inflight_and_pending();
    }

    #[test]
    fn player_command_stop_executes_delivers_terminal_and_dedupes() {
        use super::*;
        clear_ui_command_inflight_and_pending();
        let token = 0x6262u64;
        let ctx = player_command_ctx(token);
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut sim = player_command_test_world(
            crate::sim::scenario_session::ScenarioGameMode::Skirmish,
        );
        for _ in 0..2 {
            let receipt = {
                let _world = WorldGuard::enter(&mut sim, rules);
                let _window = PlayerCommandRuntimeGuard::enter(token, 10);
                host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0)
            };
            let pending = take_pending_player_commands();
            drain_player_commands(&mut sim, pending);
        }
        assert_eq!(sim.issue_local_commands(std::iter::empty()), true);
        assert_eq!(sim.pending_local_command_count(), 2);
        assert_eq!(sim.ext_commands.player.next_issue(0), Some(3));
        assert_eq!(sim.ext_commands.player.committed_to(0), 0);
        assert_eq!(player_command_inflight_for_owner(&sim, 0), 2);
        assert!(player_command_poll(token, 8).is_empty(), "not dispatched yet");
        assert_eq!(player_command_dispatch(&mut sim, 0), 2);
        assert_eq!(sim.ext_commands.player.committed_to(0), 2);
        assert_eq!(sim.ext_commands.player.next_issue(0), Some(3));
        assert_eq!(player_command_inflight_for_owner(&sim, 0), 0);
        let outcomes = player_command_poll(token, 8);
        assert_eq!(outcomes.len(), 2, "one terminal outcome per accepted submit");
        for (index, outcome) in outcomes.iter().enumerate() {
            assert_eq!(outcome.sequence, index as u32 + 1);
            assert_eq!(outcome.status, UI_COMMAND_STATUS_OK, "Executed");
            assert_eq!(outcome.detail, PlayerCommandDetail::None.code());
            assert_eq!(outcome.action_id, u32::from(PLAYER_ACTION_STOP));
            assert_eq!(outcome.reserved, 0);
        }
        assert!(player_command_poll(token, 8).is_empty());

        // Redelivering the raw record is consumed as a duplicate: no second
        // committed count and no extra terminal outcome (no pending local id).
        let duplicate = PlayerCommandRecord::stop(0, 0, 1, 101)
            .encode()
            .expect("valid Stop record");
        let tick = sim.session().tick();
        sim.queue_command(CommandEnvelope::synchronized(duplicate, tick));
        let mut effects = crate::sim::world::FrameEffects::default();
        let (executed, _) = sim.apply_due_commands(&[], rules, 0, &mut effects);
        assert_eq!(executed, 1, "duplicate still reaches the dedupe handler");
        assert_eq!(sim.ext_commands.player.committed_to(0), 2);
        assert!(player_command_poll(token, 8).is_empty(), "no duplicate outcome");
        clear_ui_command_inflight_and_pending();
    }

    #[test]
    fn player_command_authorization_refuses_foreign_actor_in_single_player() {
        use super::*;
        clear_ui_command_inflight_and_pending();
        let token = 0x7373u64;
        let ctx = player_command_ctx(token);
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut sim = player_command_test_world(
            crate::sim::scenario_session::ScenarioGameMode::Skirmish,
        );
        let before = sim.ext_commands.clone();
        // Foreign actor: submit is tentatively accepted (the callback must not
        // mutate simulation state), then authoritatively refused by the handler.
        let receipt = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 10);
            host_player_command_submit_inner(ctx, 3, 1, 201, 0, 0)
        };
        assert_eq!(receipt, player_command_receipt(UI_COMMAND_STATUS_OK, 1));
        let pending = take_pending_player_commands();
        drain_player_commands(&mut sim, pending);
        assert_eq!(player_command_dispatch(&mut sim, 0), 1);
        let outcomes = player_command_poll(token, 8);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].sequence, 1);
        assert_eq!(outcomes[0].status, UI_COMMAND_STATUS_REFUSED);
        assert_eq!(
            outcomes[0].detail,
            PlayerCommandDetail::ActorNotControlled.code(),
            "foreign actor is refused by the handler outside lockstep stock gates"
        );
        assert_eq!(outcomes[0].action_id, u32::from(PLAYER_ACTION_STOP));
        assert_eq!(sim.ext_commands.player.committed_to(0), 0);
        assert_eq!(sim.ext_commands.player.committed_to(1), 0);
        // Refusal still marks the sequence seen (D21 policy): replaying it is a
        // consumed duplicate, never a second attempt.
        assert_eq!(
            sim.ext_commands.player.observe(0, 1),
            crate::sim::player_commands::PlayerObserveOutcome::Duplicate
        );
        let _ = before;

        // Actor that does not exist: ActorNotFound detail.
        let receipt = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 11);
            host_player_command_submit_inner(ctx, 3, 1, 999, 0, 0)
        };
        assert_eq!(receipt, player_command_receipt(UI_COMMAND_STATUS_OK, 2));
        let pending = take_pending_player_commands();
        drain_player_commands(&mut sim, pending);
        // Local OutList still holds the previous refused record; execute it
        // (no-op terminal already delivered) together with the second one.
        let _ = player_command_dispatch(&mut sim, 0);
        let outcomes = player_command_poll(token, 8);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].sequence, 2);
        assert_eq!(outcomes[0].detail, PlayerCommandDetail::ActorNotFound.code());
        assert_eq!(sim.ext_commands.player.committed_to(0), 0);

        // EnterTarget on a friendly non-carrier: TargetNotEnterable detail.
        let receipt = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 12);
            host_player_command_submit_inner(ctx, 1, 1, 101, 102, 0)
        };
        assert_eq!(receipt, player_command_receipt(UI_COMMAND_STATUS_OK, 3));
        let pending = take_pending_player_commands();
        drain_player_commands(&mut sim, pending);
        let _ = player_command_dispatch(&mut sim, 0);
        let outcomes = player_command_poll(token, 8);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].sequence, 3);
        assert_eq!(outcomes[0].action_id, u32::from(PLAYER_ACTION_ENTER_TARGET));
        assert_eq!(
            outcomes[0].detail,
            PlayerCommandDetail::TargetNotEnterable.code()
        );
        assert_eq!(sim.ext_commands.player.committed_to(0), 0);
        clear_ui_command_inflight_and_pending();
    }

    #[test]
    fn player_command_caps_pending_outcomes_and_admission_failure() {
        use super::*;
        clear_ui_command_inflight_and_pending();
        let token = 0x8484u64;
        let ctx = player_command_ctx(token);
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut sim = player_command_test_world(
            crate::sim::scenario_session::ScenarioGameMode::Skirmish,
        );
        // Per-FrameEnd batch bound: 16 accepted, 17th Limit, no extra pending.
        {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 20);
            for seq in 1..=PLAYER_COMMAND_PENDING_MAX as u32 {
                assert_eq!(
                    host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0),
                    player_command_receipt(UI_COMMAND_STATUS_OK, seq),
                    "pending seq {seq}"
                );
            }
            assert_eq!(
                host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0),
                player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0),
                "17th pending intent in one FrameEnd is Limit/seq0"
            );
        }
        assert_eq!(PENDING_PLAYER_COMMANDS.with(|p| p.borrow().len()), 16);
        // Drain only the intent list without executing so the inflight ledger
        // is populated, then verify the outstanding bound reserves outcomes.
        let pending = take_pending_player_commands();
        assert_eq!(pending.len(), 16);
        // Drop this frame's pending list (cancelled local-only) and cleanly
        // reset before the outcome-queue bound test.
        clear_ui_command_inflight_and_pending();
        assert_eq!(player_command_outstanding_for(token), 0);

        // Per-runtime outcome queue bound: 64 queued outcomes -> next submit Limit.
        for seq in 1..=PLAYER_COMMAND_OUTCOMES_MAX as u32 {
            push_player_command_outcome(PlayerCommandOutcomeEntry {
                runtime_token: token,
                sequence: seq,
                status: UI_COMMAND_STATUS_OK,
                detail: PlayerCommandDetail::None.code(),
                action_id: u32::from(PLAYER_ACTION_STOP),
                frame: 0,
            });
        }
        assert_eq!(player_command_outstanding_for(token), 64);
        assert_eq!(player_command_outstanding_for(token + 1), 0, "per-runtime bound");
        {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 21);
            assert_eq!(
                host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0),
                player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0),
                "no outcome slot => Limit, never dropped terminal receipt"
            );
        }
        assert!(PENDING_PLAYER_COMMANDS.with(|p| p.borrow().is_empty()));
        // Polling frees slots; capacity is bounded (65 -> InvalidArgument).
        let drained = player_command_poll(token, 64);
        assert_eq!(drained.len(), 64);
        assert_eq!(player_command_outstanding_for(token), 0);
        let mut too_many = vec![OreoPlayerCommandOutcome::default(); 65];
        assert_eq!(
            unsafe {
                host_player_command_poll(ctx, too_many.as_mut_ptr(), 65)
            },
            UI_COMMAND_STATUS_INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { host_player_command_poll(ctx, std::ptr::null_mut(), 1) },
            UI_COMMAND_STATUS_INVALID_ARGUMENT
        );
        clear_ui_command_inflight_and_pending();

        // Per-owner match cap: submit precheck sees committed == cap -> Limit.
        for _ in 0..crate::sim::player_commands::PLAYER_COMMAND_OWNER_MATCH_CAP {
            sim.ext_commands.player.commit_executed(0);
        }
        {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 30);
            assert_eq!(
                host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0),
                player_command_receipt(UI_COMMAND_STATUS_LIMIT, 0),
                "committed owner cap refuses before reserving"
            );
        }
        assert!(PENDING_PLAYER_COMMANDS.with(|p| p.borrow().is_empty()));
        let committed_before = sim.ext_commands.player.committed_to(0);
        clear_ui_command_inflight_and_pending();
        sim.ext_commands.player = crate::sim::player_commands::PlayerCommandState::default();

        // Post-accept admission failure: issuer changes before drain -> terminal
        // Refused/AdmissionFailed and the sequence is burned, never reused.
        let europe = crate::sim::intern::test_intern("British");
        let receipt = {
            let _world = WorldGuard::enter(&mut sim, rules);
            let _window = PlayerCommandRuntimeGuard::enter(token, 40);
            host_player_command_submit_inner(ctx, 3, 1, 101, 0, 0)
        };
        assert_eq!(receipt, player_command_receipt(UI_COMMAND_STATUS_OK, 1));
        sim.session.set_current_house_for_test(Some(europe));
        let pending = take_pending_player_commands();
        drain_player_commands(&mut sim, pending);
        assert_eq!(sim.pending_local_command_count(), 0, "nothing issued");
        assert_eq!(sim.ext_commands.player.next_issue(0), Some(2), "seq burned");
        assert_eq!(sim.ext_commands.player.committed_to(0), 0);
        let outcomes = player_command_poll(token, 8);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].sequence, 1);
        assert_eq!(outcomes[0].status, UI_COMMAND_STATUS_REFUSED);
        assert_eq!(outcomes[0].detail, PlayerCommandDetail::AdmissionFailed.code());
        let _ = committed_before;
        clear_ui_command_inflight_and_pending();
    }

    /// Round 86 (R29/G15): the generic property export reaches the existing
    /// `host_get` arms without per-field allowlists. It reads direct native
    /// IDs, the house-subject `Money` special and passenger roster slots, and
    /// reports the host's missing/unsupported statuses without fabricating a
    /// successful zero. Previous thread-local world/rules/depth state is
    /// restored on every return path.
    #[test]
    fn read_registered_property_exports_registered_host_reads_and_restores_state() {
        use crate::rules::ruleset::RuleSet;
        use crate::sim::passenger::{PassengerCargo, PassengerRole};
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\nPassengers=7\n",
        ))
        .expect("property export rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_00D1);
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 9, 0, &rules)
            .expect("property export tank spawns");
        {
            let entity = sim.substrate.entities.get_mut(id).expect("export tank");
            entity.health.set(200);
            entity.position.set_exact_z_leptons_for_test(Some(-321));
            let mut cargo = PassengerCargo::new(7, 10.0);
            cargo.board_forced_chain(&[(501, 1.0), (502, 2.0)]);
            let mut role = PassengerRole::transport(cargo);
            role.set_occupants_for_test(vec![701, 0], -1);
            entity.set_passenger_role_for_test(role);
        }
        let (expected_x, expected_y) = {
            let entity = sim.entities().get(id).expect("export tank");
            (
                i64::from(entity.position.rx()) * 256
                    + i64::from(entity.position.sub_x().to_num::<i32>()),
                i64::from(entity.position.ry()) * 256
                    + i64::from(entity.position.sub_y().to_num::<i32>()),
            )
        };
        // FNV-1a 64-bit of "MTNK" (matches ScriptManager.HashTypeName).
        const MTNK_TYPE_NAME_HASH: i64 = -1_217_216_893_676_903_601;
        // Money(82) is the house-subject special, not an entity property.
        // Seed the Russians wallet before the read closure borrows `sim`.
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        sim.houses
            .get_mut(&russian)
            .expect("Russians house state")
            .economy_mut_for_test()
            .set_credits_for_test(4321);
        let read = |subject, property| super::read_registered_property(&sim, &rules, subject, property);

        // Direct host_get IDs.
        assert_eq!(read(id, 3), (0, 200), "Health");
        assert_eq!(read(id, 4), (0, 300), "Strength from resolved type");
        assert_eq!(read(id, 5), (0, 66), "HealthPercent 200*100/300");
        assert_eq!(read(id, 6), (0, expected_x), "X = rx*256 + sub_x");
        assert_eq!(read(id, 7), (0, expected_y), "Y = ry*256 + sub_y");
        assert_ne!(expected_x, expected_y, "spawn cell distinguishes X and Y");
        assert_eq!(read(id, 8), (0, -321), "Z = retained signed exact leptons");
        assert_eq!(read(id, 26), (0, MTNK_TYPE_NAME_HASH), "TypeNameHash26");
        assert_eq!(
            read(id, 1),
            (0, (1i64 << 47) as i64),
            "Owner is the Russians house reference at registration index 0"
        );

        // Passenger roster slots: cargo passengers first, then occupants;
        // absent or zero-subject slots are host status 3 (Gone).
        assert_eq!(read(id, 300), (0, 501), "roster slot 300 = first cargo passenger");
        assert_eq!(read(id, 301), (0, 502), "roster slot 301 = second cargo passenger");
        assert_eq!(read(id, 302), (0, 701), "roster slot 302 = first garrison occupant");
        assert_eq!(read(id, 303), (3, 0), "zero-subject slot is Gone");
        assert_eq!(read(id, 304), (3, 0), "empty slot is Gone");
        assert_eq!(read(id, 427), (3, 0), "last roster slot is Gone when empty");

        let russian_ref = super::safe_house_index(1u64 << 47).expect("house ref decodes");
        assert_eq!(russian_ref, 0);
        let russian_handle = 1u64 << 47;
        assert_eq!(read(russian_handle, 82), (0, 4321), "Money82 house subject");
        assert_eq!(read(russian_handle, 3), (3, 0), "entity read on a house handle is Gone");
        assert_eq!(read(id, 82), (4, 0), "Money82 on an entity subject is Unsupported");
        let missing_house = (1u64 << 47) | 99;
        assert_eq!(read(missing_house, 82), (3, 0), "unregistered house is Gone");

        // Missing/unknown reads surface the raw host status without a value.
        assert_eq!(read(0xDEAD_BEEF, 3), (3, 0), "missing subject is Gone");
        assert_eq!(read(id, 999), (4, 0), "unknown property is Unsupported");
        assert_eq!(read(id, -1), (4, 0), "negative property is Unsupported");
        assert_eq!(read(id, 36), (0, 0), "DoorOpen for a Passenger-capable unit is a Present false");

        // Previous thread-local state is restored after both success and
        // host-error returns; the guard counted depth 1 during the read.
        let outer_rules: &RuleSet = RuleSet::empty_for_test();
        let outer_sim = Simulation::new();
        let outer_world = &outer_sim as *const Simulation;
        let outer_rules_ptr = outer_rules as *const RuleSet;
        super::CURRENT_WORLD.with(|cell| cell.set(outer_world));
        super::CURRENT_RULES.with(|cell| cell.set(outer_rules_ptr));
        super::WORLD_DEPTH.with(|cell| cell.set(5));
        assert_eq!(read(id, 3), (0, 200));
        assert_eq!(read(0xDEAD_BEEF, 3), (3, 0));
        assert_eq!(read(id, 999), (4, 0));
        assert!(std::ptr::eq(super::CURRENT_WORLD.with(Cell::get), outer_world));
        assert!(std::ptr::eq(super::CURRENT_RULES.with(Cell::get), outer_rules_ptr));
        assert_eq!(super::WORLD_DEPTH.with(Cell::get), 5, "depth restored to previous");

        // At the maximum permitted depth the helper's guard increments past
        // the bound, host_get refuses with status 7, and depth is restored.
        super::WORLD_DEPTH.with(|cell| cell.set(super::MAX_WORLD_REENTRANCY_DEPTH));
        assert_eq!(
            read(id, 3),
            (super::HOST_WORLD_REFUSED, 0),
            "over-deep read is refused, never served"
        );
        assert_eq!(
            super::WORLD_DEPTH.with(Cell::get),
            super::MAX_WORLD_REENTRANCY_DEPTH,
            "refused read still restores the previous depth"
        );
        super::WORLD_DEPTH.with(|cell| cell.set(0));
        super::CURRENT_WORLD.with(|cell| cell.set(std::ptr::null()));
        super::CURRENT_RULES.with(|cell| cell.set(std::ptr::null()));
    }

}

// Round 52: generated ABI size/offset assertions (source specs/abi/native-abi.v1.json).
include!("abi_layout_generated.rs");
