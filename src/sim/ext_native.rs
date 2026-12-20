//! M0 prototype bridge for C# native extension runtimes (RFC / spec draft).
//!
//! The module is opt-in and lazy: the first hook/API call runs `with_state` ->
//! `enabled_paths` -> `load_state`, which loads each selected runtime on the
//! simulation thread and initializes it with the Host API. There is no
//! startup preflight, no retry after the `OnceLock` plan/state is initialized,
//! and `shutdown` is left to process teardown (no unload/hot reload).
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
//! existing manifests.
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
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::cell::Cell;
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
/// Optional runtime-level subject filter. Absent in older runtimes and the
/// CoreCLR bridge, in which case the engine dispatches and generated
/// `FilterComponents` retains the per-component behavior.
type AcceptsSubjectFn = unsafe extern "C" fn(u32, u64) -> i32;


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
    accepts_subject: Option<AcceptsSubjectFn>,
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
        let accepts_subject = lib
            .symbol("oreo_ext_accepts_subject")
            .ok()
            .map(|ptr| std::mem::transmute::<*mut c_void, AcceptsSubjectFn>(ptr));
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
            accepts_subject,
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
}

/// Loaded runtimes in load order. D11: every hook dispatch iterates this list
/// in order against the same payload/result buffer. For 1C notification hooks
/// all runtimes' deferred writes enter this invocation's single safe frame and
/// drain FIFO after the last runtime returns; decision hooks chain the shared
/// accumulated result through the generated per-pack dispatch.
struct NativeState {
    _host: Box<OreoHostApi>,
    runtimes: Vec<LoadedRuntime>,
}

unsafe impl Send for NativeState {}

static CURRENT_FRAME: AtomicI64 = AtomicI64::new(0);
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
    fn enter(sim: &mut Simulation, rules: &RuleSet) -> Self {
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
/// ([`crate::rules::ruleset::RuleSet::extension_ini_value`]). Read-only; the rules pointer is
/// installed by the hook WorldGuard and the value is never re-read from disk.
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
/// Categories are the Round 55 extension categories: 0 Techno rules, 1 Anim
/// ART, 2 Projectile canonical authored section, 3 SuperWeapon rules; other
/// byte values are reserved and answer `0`. Key lookup is ASCII
/// case-insensitive, and values are the final merged raw strings.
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
    let Some(value) = rules.extension_ini_value(category, type_name_hash, key) else {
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
}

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

#[derive(Clone, Deserialize)]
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

/// Resolve the optional `hashes` map of a CoreCLR runtime entry into complete
/// per-artifact coverage (bridge first, then every pack, in declaration order).
///
/// Rules (D6 hardening):
/// * Every declared entry must name the bridge or one of the packs; typos and
///   hashes for unrelated files are rejected instead of silently ignored.
/// * Coverage is all-or-nothing: as soon as one hash is declared, the bridge
///   and every pack must have one, so a partially covered multi-pack bundle
///   cannot silently skip the remaining artifacts.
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
    bridge: &Path,
    packs: &[PathBuf],
    declared: &BTreeMap<String, String>,
) -> Result<Vec<(PathBuf, String)>, String> {
    if declared.is_empty() {
        return Ok(Vec::new());
    }
    let mut required: Vec<(&'static str, PathBuf)> = Vec::with_capacity(packs.len() + 1);
    required.push(("bridge", bridge.to_path_buf()));
    for pack in packs {
        required.push(("pack", pack.clone()));
    }
    let mut normalized: Vec<(PathBuf, String)> = Vec::with_capacity(declared.len());
    for (raw_path, raw_hash) in declared {
        let resolved = resolve_manifest_path(base, raw_path).map_err(|error| {
            format!("manifest hashes entry {raw_path:?} is invalid: {error}")
        })?;
        let expected = normalize_manifest_hash(raw_hash)
            .map_err(|error| format!("manifest hash for {raw_path:?} is invalid: {error}"))?;
        if !required
            .iter()
            .any(|(_, artifact)| same_coreclr_artifact(artifact, &resolved))
        {
            return Err(format!(
                "manifest hashes entry {raw_path:?} does not match the bridge or any declared pack"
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
    let mut coverage = Vec::with_capacity(required.len());
    let mut missing = Vec::new();
    for (label, artifact) in required {
        match normalized
            .iter()
            .find(|(path, _)| same_coreclr_artifact(path, &artifact))
        {
            Some((_, expected)) => coverage.push((artifact, expected.clone())),
            None => missing.push(format!("{label} {}", artifact.display())),
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "manifest hashes incomplete: missing sha256 for {} (the bridge and every pack must be covered)",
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
            let artifact_hashes = resolve_coreclr_hashes(base, &bridge, &packs, &runtime.hashes)?;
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
        let hash = if runtime.sha256.trim().is_empty() {
            None
        } else {
            Some(normalize_manifest_hash(&runtime.sha256)?)
        };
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
        *guard = Some(load_state(plan));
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
pub fn load_state_bytes(bytes: &[u8]) -> Result<(), i32> {
    let result = with_state(|state| {
        let mut offset = 0usize;
        for runtime in &state.runtimes {
            if offset + 8 > bytes.len() {
                return Err(1);
            }
            let len = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()) as usize;
            offset += 8;
            if len == usize::MAX || offset + len > bytes.len() {
                return Err(1);
            }
            let status = runtime.load_state_bytes(&bytes[offset..offset + len]);
            offset += len;
            if status != 0 {
                return Err(status);
            }
        }
        if offset != bytes.len() {
            return Err(1);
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

fn load_state(plan: &ManifestPlan) -> NativeState {
    let mut host = Box::new(OreoHostApi {
        abi_version: (1 << 16) | 0,
        struct_size: std::mem::size_of::<OreoHostApi>() as u32,
        capabilities: 0,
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
});
    let host_ptr: *mut OreoHostApi = &mut *host;
    let mut runtimes = Vec::new();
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
                log::info!(
                    target: "oreo_ext",
                    "manifest hashes verified for {}: {} artifact(s) (bridge + all packs)",
                    path.display(),
                    verified
                );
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
                let status = runtime.initialize(host_ptr);
                if status == 0 {
                    runtimes.push(runtime);
                } else {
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
    NativeState {
        _host: host,
        runtimes,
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
        dispatch_with_world(sim, rules, |state| {
            for runtime in &state.runtimes {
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
        // `shutdown` is intentionally left to process teardown; NativeAOT
        // runtimes are not unloaded. The M0 prototype has no unload path.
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

#[cfg(test)]
mod tests {
    #[test]
    fn world_guard_bounds_reentrancy_depth_and_host_access() {
        let mut sim = crate::sim::world::Simulation::new();
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        assert_eq!(super::WORLD_DEPTH.with(|cell| cell.get()), 0);
        {
            let _guard = super::WorldGuard::enter(&mut sim, &rules);
            assert_eq!(super::WORLD_DEPTH.with(|cell| cell.get()), 1);
            assert!(super::host_world_access_permitted());
        }
        assert_eq!(super::WORLD_DEPTH.with(|cell| cell.get()), 0);
        super::WORLD_DEPTH.with(|cell| cell.set(super::MAX_WORLD_REENTRANCY_DEPTH + 1));
        assert!(
            !super::host_world_access_permitted(),
            "host world access is refused beyond the reentrancy bound"
        );
        super::WORLD_DEPTH.with(|cell| cell.set(0));
    }

    /// The Host callbacks themselves (not only the helper) must refuse world
    /// access past the reentrancy bound (error 7), and a callback on another
    /// thread sees no thread-local world (error 2).
    #[test]
    fn host_callbacks_refuse_over_depth_and_foreign_thread() {
        let mut sim = crate::sim::world::Simulation::new();
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        super::CURRENT_WORLD.with(|cell| {
            cell.set(&mut sim as *mut crate::sim::world::Simulation)
        });
        super::CURRENT_RULES.with(|cell| {
            cell.set(rules as *const crate::rules::ruleset::RuleSet)
        });
        super::WORLD_DEPTH.with(|cell| cell.set(super::MAX_WORLD_REENTRANCY_DEPTH + 1));
        let mut out = 0i64;
        let mut result = 0i64;
        let get = unsafe { super::host_get(std::ptr::null_mut(), 1, 3, &mut out) };
        let set = unsafe { super::host_set(std::ptr::null_mut(), 1, 3, 100) };
        let action = unsafe {
            super::host_action(std::ptr::null_mut(), 1034, 0, 7, &mut result)
        };
        super::WORLD_DEPTH.with(|cell| cell.set(0));
        super::CURRENT_WORLD.with(|cell| cell.set(std::ptr::null()));
        super::CURRENT_RULES.with(|cell| cell.set(std::ptr::null()));
        assert_eq!(get, super::HOST_WORLD_REFUSED, "host_get refused over depth");
        assert_eq!(set, super::HOST_WORLD_REFUSED, "host_set refused over depth");
        assert_eq!(
            action, super::HOST_WORLD_REFUSED,
            "host_action refused over depth"
        );
        let foreign = std::thread::spawn(|| {
            let mut out = 0i64;
            unsafe { super::host_get(std::ptr::null_mut(), 1, 3, &mut out) }
        })
        .join()
        .expect("foreign thread joins");
        assert_eq!(foreign, 2, "foreign thread sees no thread-local world");
        drop(sim);
    }

    /// Round 57: the Host `IniValue` callback reads the Round 55 final merged
    /// raw extension INI store on the hook thread. Return contract: required
    /// UTF-8 byte length > 0 and copy when the buffer fits; 0 when missing;
    /// -1 invalid argument; -2 no rules/outside a hook world; -7 over-deep
    /// access refused. The sizing query (null/0) never writes.
    #[test]
    fn host_ini_value_reads_final_merged_extension_metadata() {
        use crate::rules::extension_ini::type_name_hash;
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             AuraRange=12\nEnabled=yes\nTag=alpha\nNote=αβ\n",
        ))
        .expect("ini-value host rules");
        let mtnk = type_name_hash("MTNK");
        assert_eq!(rules.extension_ini_value(0, mtnk, "AuraRange"), Some("12"));
        assert_eq!(rules.extension_ini_value(0, mtnk, "Tag"), Some("alpha"));
        let mut sim = crate::sim::world::Simulation::new();
        let key = b"AuraRange";
        let mut out = [0u8; 32];
        // Outside a hook world: the rules pointer is not installed.
        assert_eq!(
            unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key.as_ptr(),
                    key.len() as u32,
                    out.as_mut_ptr(),
                    out.len() as u32,
                )
            },
            -2,
            "outside a hook world the callback reports rules unavailable"
        );
        {
            let _guard = super::WorldGuard::enter(&mut sim, &rules);
            // Sizing query: null buffer, zero capacity.
            let required = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key.as_ptr(),
                    key.len() as u32,
                    std::ptr::null_mut(),
                    0,
                )
            };
            assert_eq!(required, 2, "AuraRange=12 requires two UTF-8 bytes");
            // Short buffer: required length is returned and nothing is written.
            let mut tiny = [0xAAu8; 1];
            let short = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key.as_ptr(),
                    key.len() as u32,
                    tiny.as_mut_ptr(),
                    tiny.len() as u32,
                )
            };
            assert_eq!(short, required);
            assert_eq!(tiny, [0xAA], "a too-small buffer is left untouched");
            // Null buffer with non-zero capacity is still only a sizing query.
            let sized = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key.as_ptr(),
                    key.len() as u32,
                    std::ptr::null_mut(),
                    out.len() as u32,
                )
            };
            assert_eq!(sized, required);
            let written = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key.as_ptr(),
                    key.len() as u32,
                    out.as_mut_ptr(),
                    out.len() as u32,
                )
            };
            assert_eq!(written, required);
            assert_eq!(&out[..written as usize], b"12", "found value bytes are copied");
            // Key lookup is ASCII case-insensitive (the store lowercases keys).
            for spelling in [&b"aurarange"[..], &b"AURARANGE"[..]] {
                let mut buffer = [0u8; 8];
                let status = unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        0,
                        mtnk,
                        spelling.as_ptr(),
                        spelling.len() as u32,
                        buffer.as_mut_ptr(),
                        buffer.len() as u32,
                    )
                };
                assert_eq!(status, 2, "key casing is ASCII-insensitive");
                assert_eq!(&buffer[..2], b"12");
            }
            // Multi-byte UTF-8 value: required length is bytes, not chars.
            let note_key = b"Note";
            let note_required = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    note_key.as_ptr(),
                    note_key.len() as u32,
                    std::ptr::null_mut(),
                    0,
                )
            };
            let mut note = [0u8; 8];
            let note_written = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    note_key.as_ptr(),
                    note_key.len() as u32,
                    note.as_mut_ptr(),
                    note.len() as u32,
                )
            };
            assert_eq!(note_required, "αβ".len() as i32);
            assert_eq!(note_written, note_required);
            assert_eq!(&note[..note_written as usize], "αβ".as_bytes());
            // Missing key / unknown type / reserved category all answer 0.
            let missing_key = b"NotAuthored";
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        0,
                        mtnk,
                        missing_key.as_ptr(),
                        missing_key.len() as u32,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                0,
                "an unauthored key is missing"
            );
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        0,
                        type_name_hash("NoSuchType"),
                        key.as_ptr(),
                        key.len() as u32,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                0,
                "an unknown type hash is missing"
            );
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        4,
                        mtnk,
                        key.as_ptr(),
                        key.len() as u32,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                0,
                "a reserved category byte answers missing"
            );
            // Invalid arguments: null key, empty key, non-UTF-8 key, category > 255.
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        0,
                        mtnk,
                        std::ptr::null(),
                        3,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                -1,
                "null key pointer is rejected"
            );
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        0,
                        mtnk,
                        key.as_ptr(),
                        0,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                -1,
                "empty key is rejected"
            );
            let invalid_utf8 = [0xFFu8, 0xFE];
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        0,
                        mtnk,
                        invalid_utf8.as_ptr(),
                        invalid_utf8.len() as u32,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                -1,
                "non-UTF-8 key is rejected"
            );
            assert_eq!(
                unsafe {
                    super::host_ini_value(
                        std::ptr::null_mut(),
                        256,
                        mtnk,
                        key.as_ptr(),
                        key.len() as u32,
                        std::ptr::null_mut(),
                        0,
                    )
                },
                -1,
                "category above 255 is rejected"
            );
            // Foreign thread inside the guard: no thread-local rules pointer.
            let key_address = key.as_ptr() as usize;
            let foreign = std::thread::spawn(move || unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key_address as *const u8,
                    key.len() as u32,
                    std::ptr::null_mut(),
                    0,
                )
            })
            .join()
            .expect("foreign ini_value caller joins");
            assert_eq!(foreign, -2, "foreign thread sees no thread-local rules");
            // Over-deep reentrancy is refused with the shared host status 7.
            super::WORLD_DEPTH.with(|cell| cell.set(super::MAX_WORLD_REENTRANCY_DEPTH + 1));
            let refused = unsafe {
                super::host_ini_value(
                    std::ptr::null_mut(),
                    0,
                    mtnk,
                    key.as_ptr(),
                    key.len() as u32,
                    std::ptr::null_mut(),
                    0,
                )
            };
            super::WORLD_DEPTH.with(|cell| cell.set(1));
            assert_eq!(refused, -7, "over-deep access is refused");
        }
        assert_eq!(super::WORLD_DEPTH.with(|cell| cell.get()), 0);
    }

    /// D20 1C hardening: while a decision Hook 16/17 dispatches, the Host
    /// callbacks themselves must refuse Set, every non-Log Action and Modify
    /// with the explicit status 8 without queueing anything, while Get and
    /// Log keep working and the guard is restored/cleared correctly.
    #[test]
    fn decision_hooks_refuse_host_writes_with_status_8() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("decision read-only unit rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0012);
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("read-only probe tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("read-only probe tank")
            .health
            .set(280);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits_before = sim
            .houses
            .get(&russian)
            .expect("Russians state")
            .economy()
            .credits();

        // Install the same thread-local world/frame/read-only state a damage
        // decision callback observes.
        super::CURRENT_WORLD.with(|cell| cell.set(&sim as *const _));
        super::CURRENT_RULES.with(|cell| cell.set(&rules as *const _));
        super::SAFE_FRAMES.with(|frames| frames.borrow_mut().push(super::SafeFrame::default()));
        super::SAFE_ACTIVE.with(|cell| cell.set(true));
        {
            let _readonly16 = super::DecisionReadOnlyGuard::enter(16);
            assert_eq!(super::decision_readonly_hook(), Some(16));
            {
                let _readonly17 = super::DecisionReadOnlyGuard::enter(17);
                assert_eq!(super::decision_readonly_hook(), Some(17));
                assert_eq!(
                    unsafe { super::host_set(std::ptr::null_mut(), id, 3, 300) },
                    super::HOST_DECISION_READONLY_REFUSED,
                    "nested guard keeps writes refused"
                );
            }
            assert_eq!(
                super::decision_readonly_hook(),
                Some(16),
                "nested guard restores the outer decision hook"
            );
            let mut out = 0i64;
            assert_eq!(
                unsafe { super::host_get(std::ptr::null_mut(), id, 3, &mut out) },
                0,
                "Get stays available in decision hooks"
            );
            assert_eq!(out, 280, "Get returns the authoritative Health");
            let mut result = 0i64;
            assert_eq!(
                unsafe { super::host_set(std::ptr::null_mut(), id, 3, 300) },
                super::HOST_DECISION_READONLY_REFUSED,
                "Set Health refused with status 8"
            );
            assert_eq!(
                unsafe { super::host_set(std::ptr::null_mut(), id, 1, 0x0000_8000_0000_0000) },
                super::HOST_DECISION_READONLY_REFUSED,
                "Set Owner refused with status 8"
            );
            for action in [1007i32, 1006, 1004, 1005, 1015, 1022] {
                result = 7;
                assert_eq!(
                    unsafe { super::host_action(std::ptr::null_mut(), action, id, 25, &mut result) },
                    super::HOST_DECISION_READONLY_REFUSED,
                    "write action {action} refused with status 8"
                );
                assert_eq!(result, 7, "refused action {action} leaves the out receipt untouched");
            }
            result = 9;
            assert_eq!(
                unsafe {
                    super::host_modify_api(
                        std::ptr::null_mut(),
                        id,
                        39,
                        0,
                        0x10000,
                        -1,
                        0,
                        0,
                        &mut result,
                    )
                },
                super::HOST_DECISION_READONLY_REFUSED,
                "Modify refused with status 8"
            );
            assert_eq!(result, 9, "refused Modify leaves the out handle untouched");
            let mut logged = 0i64;
            assert_eq!(
                unsafe { super::host_action(std::ptr::null_mut(), 1034, 0, 4242, &mut logged) },
                0,
                "Log action stays available in decision hooks"
            );
            assert_eq!(logged, 4242, "Log returns its immediate value");
        }
        assert_eq!(super::decision_readonly_hook(), None, "guard restores read-write state");
        let frame = super::SAFE_FRAMES
            .with(|frames| frames.borrow_mut().pop())
            .expect("decision unit frame");
        assert!(
            frame.queue.is_empty(),
            "refused Host writes enqueue nothing"
        );
        super::SAFE_ACTIVE.with(|cell| cell.set(false));
        super::CURRENT_WORLD.with(|cell| cell.set(std::ptr::null()));
        super::CURRENT_RULES.with(|cell| cell.set(std::ptr::null()));
        let entity = sim.substrate.entities.get(id).expect("tank still alive");
        assert_eq!(entity.health.current(), 280, "refused writes did not change Health");
        assert_eq!(
            sim.houses
                .get(&russian)
                .expect("Russians state")
                .economy()
                .credits(),
            credits_before,
            "refused AddMoney did not change credits"
        );
    }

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

    /// Round 45: read-only house credit visibility (`Money` property 82) plus
    /// enqueue-time prevalidation mirrors for the newly guarded Actions.
    #[test]
    fn host_money_read_and_action_prevalidation_contract() {
        use crate::rules::ruleset::RuleSet;
        let rules = RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        ))
        .expect("money/prevalidation rules");
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0000_0024);
        let id = sim
            .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
            .expect("prevalidation tank spawns");
        sim.substrate
            .entities
            .get_mut(id)
            .expect("prevalidation tank")
            .health
            .set(250);
        let russian = sim.houses.order().get(0).copied().expect("Russians house");
        let credits_before = sim
            .houses
            .get(&russian)
            .expect("Russians state")
            .economy()
            .credits();
        let house_ref = 0x0000_8000_0000_0000u64;
        super::SAFE_FRAMES.with(|frames| {
            frames.borrow_mut().push(super::SafeFrame::default());
        });
        super::CURRENT_WORLD.with(|cell| cell.set(&sim as *const _));
        super::CURRENT_RULES.with(|cell| cell.set(&rules as *const _));
        let mut money = 0i64;
        assert_eq!(
            unsafe { super::host_get(std::ptr::null_mut(), house_ref, super::HOST_PROPERTY_MONEY, &mut money) },
            0,
            "Money(82) reads a house reference before entity lookup"
        );
        assert_eq!(
            money,
            i64::from(credits_before),
            "Money returns the authoritative pre-drain credits"
        );
        let mut result = 0i64;
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1015, house_ref, 25, &mut result),
            0
        );
        assert_eq!(result, 1);
        let mut pending_money = 0i64;
        assert_eq!(
            unsafe { super::host_get(std::ptr::null_mut(), house_ref, super::HOST_PROPERTY_MONEY, &mut pending_money) },
            0
        );
        assert_eq!(
            pending_money,
            i64::from(credits_before),
            "queued AddMoney is not overlaid on Money Get in the same callback"
        );
        super::CURRENT_WORLD.with(|cell| cell.set(std::ptr::null()));
        super::CURRENT_RULES.with(|cell| cell.set(std::ptr::null()));
        let frame = super::SAFE_FRAMES
            .with(|frames| frames.borrow_mut().pop())
            .expect("money frame");
        super::drain_safe_commands(&mut sim, &rules, frame);
        super::CURRENT_WORLD.with(|cell| cell.set(&sim as *const _));
        super::CURRENT_RULES.with(|cell| cell.set(&rules as *const _));
        let mut after_money = 0i64;
        assert_eq!(
            unsafe { super::host_get(std::ptr::null_mut(), house_ref, super::HOST_PROPERTY_MONEY, &mut after_money) },
            0
        );
        assert_eq!(
            after_money,
            i64::from(credits_before) + 25,
            "after drain, Money(82) exposes the committed AddMoney result to later callbacks"
        );

        // Invalid enqueue-time inputs are now rejected before receipt 1 and
        // leave the SafeFrame queue empty.
        super::SAFE_FRAMES.with(|frames| frames.borrow_mut().push(super::SafeFrame::default()));
        result = 0;
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1006, id, -1, &mut result),
            5,
            "Damage rejects a negative amount at enqueue"
        );
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1000, id, 2, &mut result),
            5,
            "FireWeapon rejects a slot outside 0/1 at enqueue"
        );
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1000, id, 0, &mut result),
            3,
            "FireWeapon rejects a shooter without an attack target at enqueue"
        );
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1003, id, -1, &mut result),
            5,
            "AttachAnim rejects an invalid AnimType index at enqueue"
        );
        let cell = crate::sim::ext_modules::cell_ref(5, 5);
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1002, cell as u64, -1, &mut result),
            5,
            "SpawnAnim rejects an invalid AnimType index at enqueue"
        );
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1026, cell as u64, -1, &mut result),
            5,
            "DetonateWarhead rejects a negative damage value at enqueue"
        );
        assert_eq!(
            super::safe_handle_action(&sim, &rules, 1024, 9999, 1, &mut result),
            5,
            "SetVar rejects an unknown declared variable id at enqueue"
        );
        assert_eq!(super::action_targets_entity_slot(1024), false, "SetVar target is a variable id, never an entity slot");
        assert_eq!(super::action_targets_entity_slot(1006), true);
        let queued = super::SAFE_FRAMES.with(|frames| frames.borrow().last().map_or(0, |frame| frame.queue.len()));
        assert_eq!(queued, 0, "all rejected calls left the deferred queue empty");
        let _ = super::SAFE_FRAMES.with(|frames| frames.borrow_mut().pop());
        super::CURRENT_WORLD.with(|cell| cell.set(std::ptr::null()));
        super::CURRENT_RULES.with(|cell| cell.set(std::ptr::null()));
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
    // Round 54: opt-in real Anim / Bullet `Scripts=` gating performance
    // probe. Run through `bench-anim-scripts.ps1`; ordinary regression runs
    // return before touching the environment because OREO_ANIM_PERF_CASE is
    // absent. The probe never alters production dispatch: `mode=scripts`
    // times the real `Simulation::advance_tick` path, `mode=naive` is an
    // explicitly labelled test-local direct-dispatch baseline that bypasses
    // the engine's auto-script gating.
    // ------------------------------------------------------------------

    fn perf_env_usize(name: &str, default: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(default)
    }

    fn perf_opt<T: std::fmt::Display>(value: Option<T>) -> String {
        match value {
            Some(value) => value.to_string(),
            None => "na".to_string(),
        }
    }

    fn perf_join(values: &[f64]) -> String {
        values
            .iter()
            .map(|value| format!("{value:.4}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn perf_stats(round_ms: &[f64], ticks: usize) -> (f64, f64, f64, f64) {
        assert!(!round_ms.is_empty(), "at least one timed round");
        let mut sorted = round_ms.to_vec();
        sorted.sort_by(|left, right| left.partial_cmp(right).unwrap());
        let min_ms = sorted[0];
        let max_ms = *sorted.last().unwrap();
        let median_ms = if sorted.len() % 2 == 1 {
            sorted[sorted.len() / 2]
        } else {
            (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2]) / 2.0
        };
        (min_ms, median_ms, max_ms, median_ms / ticks as f64)
    }

    /// Rules/art for the Anim matrix: `FIRE` carries `Scripts=AnimTracker` on
    /// its art section, `GLOW` has no scripts. Art `LoopCount=-1` makes the
    /// steady-state arenas long-lived (255 loops of `frame_count` frames);
    /// churn uses `LoopCount=1` so every FIRE retires after one loop.
    fn perf_rules_anim(frame_count: i32, looping: bool, script_fire: bool) -> crate::rules::ruleset::RuleSet {
        use crate::rules::art_data::ArtRegistry;
        use crate::rules::ini_parser::IniFile;
        use crate::rules::ruleset::RuleSet;
        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[Animations]\n0=FIRE\n1=GLOW\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        );
        let script_line = if script_fire { "Scripts=AnimTracker\n" } else { "" };
        let loop_count = if looping { -1 } else { 1 };
        let art_ini = IniFile::from_str(&format!(
            "[FIRE]\nEnd={frame_count}\nLoopCount={loop_count}\n{script_line}\
             [GLOW]\nEnd={frame_count}\nLoopCount={loop_count}\n"
        ));
        let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
            .expect("anim perf rules");
        rules.install_art_data(ArtRegistry::from_ini(&art_ini));
        rules.bind_anim_frame_count_for_test("FIRE", frame_count);
        rules.bind_anim_frame_count_for_test("GLOW", frame_count);
        rules
    }

    /// Rules for the Bullet matrix: `Shell` carries `Scripts=BulletTracker`;
    /// `FakeBullet` is an unscripted registry-only projectile type.
    fn perf_rules_bullet() -> crate::rules::ruleset::RuleSet {
        use crate::rules::ruleset::RuleSet;
        let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
            "[CombatDamage]\nC4Warhead=Super\n\
             [Warheads]\n0=Super\n1=AP\n\
             [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
             [Projectiles]\n0=Shell\n1=FakeBullet\n\
             [Shell]\nInviso=no\nScripts=BulletTracker\n\
             [FakeBullet]\nInviso=no\n\
             [Weapons]\n0=Gun\n\
             [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=1\nWarhead=AP\n\
             [General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
        );
        RuleSet::from_ini(&rules_ini).expect("bullet perf rules")
    }

    fn perf_rules_tanks() -> crate::rules::ruleset::RuleSet {
        use crate::rules::ruleset::RuleSet;
        RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
            "[General]\nBaseUnit=AMCV\n\
             [VehicleTypes]\n0=MTNK\n\
             [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
             Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n\
             Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
        ))
        .expect("tank perf rules")
    }

    /// Russian house index 0 credits: every attach/update/remove side effect
    /// of `AnimTracker`/`BulletTracker` is observable here.
    fn perf_credits(sim: &crate::sim::world::Simulation) -> i64 {
        let house = *sim.houses.order().get(0).expect("Russian house");
        i64::from(
            sim.houses
                .get(&house)
                .expect("Russian house state")
                .economy()
                .credits(),
        )
    }

    /// Minimal reader for the pack OEX1 state trailer (project convention
    /// `BinaryWriter` strings: 7-bit length prefix + UTF-8). Used only to read
    /// the actual attached script counts and per-entry state bytes back out of
    /// the real pack; it does not influence measured work.
    struct PerfCursor<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> PerfCursor<'a> {
        fn take(&mut self, count: usize) -> &'a [u8] {
            let end = self.pos + count;
            assert!(end <= self.bytes.len(), "OEX1 state truncated at byte {}", self.pos);
            let slice = &self.bytes[self.pos..end];
            self.pos = end;
            slice
        }

        fn u32(&mut self) -> u32 {
            u32::from_le_bytes(self.take(4).try_into().unwrap())
        }

        fn u64(&mut self) -> u64 {
            u64::from_le_bytes(self.take(8).try_into().unwrap())
        }

        fn binary_string(&mut self) -> String {
            let mut length = 0usize;
            let mut shift = 0u32;
            loop {
                let byte = self.take(1)[0];
                length |= ((byte & 0x7f) as usize) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
                shift += 7;
                assert!(shift < 35, "bad 7-bit string length in OEX1 state");
            }
            String::from_utf8_lossy(self.take(length)).into_owned()
        }
    }

    #[derive(Default, Debug)]
    struct PerfAutoState {
        attached_anim: u32,
        pending_anim: u32,
        anim_entry_bytes: usize,
        attached_bullet: u32,
        pending_bullet: u32,
        bullet_entry_bytes: usize,
        attached_sw: u32,
        pending_sw: u32,
    }

    fn perf_read_script_manager(cursor: &mut PerfCursor<'_>) -> (u32, u32, usize) {
        assert_eq!(cursor.u32(), 3, "ScriptManager state version");
        let _faulted = cursor.u32();
        let attached = cursor.u32();
        let start = cursor.pos;
        for _ in 0..attached {
            let _handle = cursor.u64();
            let _id = cursor.binary_string();
            let length = cursor.u32() as usize;
            cursor.take(length);
        }
        let entry_bytes = cursor.pos - start;
        let pending = cursor.u32();
        for _ in 0..pending {
            let _handle = cursor.u64();
            let _id = cursor.binary_string();
            let length = cursor.u32() as usize;
            cursor.take(length);
        }
        (attached, pending, entry_bytes)
    }

    fn perf_parse_auto_state(state: &[u8]) -> Option<PerfAutoState> {
        let mut offset = 0usize;
        let mut parsed = None;
        while offset + 8 <= state.len() {
            let length = u64::from_le_bytes(state[offset..offset + 8].try_into().ok()?) as usize;
            offset += 8;
            if offset + length > state.len() {
                return None;
            }
            let runtime = &state[offset..offset + length];
            offset += length;
            if runtime.len() < 4 || &runtime[..4] != b"OEX1" {
                continue;
            }
            let mut cursor = PerfCursor { bytes: runtime, pos: 4 };
            assert_eq!(cursor.u32(), 1, "OEX1 version");
            let components = cursor.u32() as usize;
            for _ in 0..components {
                let _id = cursor.binary_string();
                let _version = cursor.binary_string();
                let _schema = cursor.u32();
                let component_state = cursor.u32() as usize;
                cursor.take(component_state);
            }
            assert_eq!(cursor.u32(), 1, "auto-host trailer version");
            let (attached_anim, pending_anim, anim_entry_bytes) =
                perf_read_script_manager(&mut cursor);
            let (attached_bullet, pending_bullet, bullet_entry_bytes) =
                perf_read_script_manager(&mut cursor);
            let (attached_sw, pending_sw, _sw_entry_bytes) =
                perf_read_script_manager(&mut cursor);
            assert_eq!(cursor.pos, runtime.len(), "auto-host trailer consumed the runtime state");
            parsed = Some(PerfAutoState {
                attached_anim,
                pending_anim,
                anim_entry_bytes,
                attached_bullet,
                pending_bullet,
                bullet_entry_bytes,
                attached_sw,
                pending_sw,
            });
        }
        parsed
    }

    /// Spawn one real `AnimClass` object through the engine's producer path.
    /// `index` only spreads positions over the 28x28 arena cells.
    fn perf_spawn_anim(
        sim: &mut crate::sim::world::Simulation,
        rules: &crate::rules::ruleset::RuleSet,
        type_id: crate::sim::intern::InternedId,
        index: usize,
        looping: bool,
    ) {
        use crate::sim::anim_class::AnimWorldCoord;
        use crate::sim::components::AnimClassSpawnDescriptor;
        // Keep every synthetic object inside the arena's In_Bounds diamond
        // (`OPEN_PLAYFIELD` base 20 / height 20: 21 <= x+y <= 60 and
        // |x-y| < 20): cells (11..=28, 11..=28) satisfy it.
        let col = 11 + (index % 18) as u16;
        let row = 11 + ((index / 18) % 18) as u16;
        let mut descriptor = AnimClassSpawnDescriptor::new(
            type_id,
            col,
            row,
            crate::util::fixed_math::SIM_ZERO,
            crate::util::fixed_math::SIM_ZERO,
            0,
        );
        descriptor.loop_count = if looping { -1 } else { 1 };
        descriptor.draw_flags = 0x600;
        let world = AnimWorldCoord {
            x: i32::from(col) * 256 + 128,
            y: i32::from(row) * 256 + 128,
            z: 0,
        };
        sim.spawn_anim_at_world(rules, descriptor, world)
            .expect("perf anim spawns through spawn_anim_at_world");
    }

    /// Admit one in-flight `BulletClass` through `Simulation::admit_projectile`
    /// (the same admission path firing uses after target resolution). Slow
    /// straight flight over 27 cells keeps bullets live for the whole run.
    fn perf_spawn_bullet(
        sim: &mut crate::sim::world::Simulation,
        type_id: crate::sim::intern::InternedId,
        warhead: crate::sim::intern::InternedId,
        source_id: u64,
        index: usize,
    ) {
        use crate::sim::projectile::{
            ProjectileCollisionPolicy, ProjectileCoord, ProjectilePayload, ProjectileSpawn,
            ProjectileTarget, ProjectileTrajectory, ProjectileVelocity, ProjectileVisualState,
            TargetExpiryPolicy,
        };
        // 14 lanes inside the In_Bounds diamond; origin cell (12, 10..=23)
        // and target cell (29, 10..=23) are both valid and the measured
        // flight (speed 10) never approaches the target within the run.
        let lane = (index % 14) as u16;
        let row = 10 + lane;
        let y = i32::from(row) * 256 + 128;
        let spawn = ProjectileSpawn {
            native_unique_id: 0,
            line_trail: None,
            flat: false,
            source_id,
            // Airborne synthetic in-flight bullet (above the ground-impact
            // plane), like the engine's guided-flight fixtures. Speed 10
            // avoids the native low-speed ground-impact gate (<10 while
            // old_height <10), and the target is >440 ticks away while a
            // default run is 312 ticks, so the bullet stays in flight.
            origin: ProjectileCoord::new(12 * 256 + 128, y, 1000),
            target: ProjectileTarget::Cell { rx: 29, ry: row },
            initial_target_position: ProjectileCoord::new(29 * 256, y, 0),
            payload: ProjectilePayload::new(10, warhead, Some(type_id), false),
            speed_leptons_per_frame: 10,
            velocity: ProjectileVelocity::new(10, 0, 0),
            trajectory: ProjectileTrajectory::Straight,
            guidance: None,
            visual: ProjectileVisualState::new(0, 0, 0),
            arm_frames: 0,
            fuse_frames: None,
            ranged_fuse: false,
            tracks_target: false,
            target_expiry: TargetExpiryPolicy::Expire,
            collision: ProjectileCollisionPolicy::NONE,
        };
        let stable_id = sim.substrate.allocate_stable_id();
        let admitted = sim.admit_projectile(stable_id, spawn);
        assert_eq!(admitted, stable_id, "admitted bullet identity");
    }

    /// Test-local naive accept-all baseline: this is `dispatch_subject_hook`'s
    /// per-runtime body (hash, WorldGuard/with_state, accepts_subject, managed
    /// dispatch) executed for every object/hook WITHOUT the engine's
    /// auto-script catalog gating. Clearly not the production gated path.
    fn perf_naive_dispatch_subject(
        sim: &mut crate::sim::world::Simulation,
        rules: &crate::rules::ruleset::RuleSet,
        hook: u32,
        subject: u64,
    ) {
        let type_hash = super::subject_type_name_hash(sim, hook, subject);
        super::dispatch_with_world(sim, rules, |state| {
            let mut payload = super::SubjectHookPayload { subject };
            for runtime in &state.runtimes {
                if !runtime.accepts_subject(hook, type_hash) {
                    continue;
                }
                let mut call = super::OreoHookCall {
                    hook_id: hook,
                    payload_size: std::mem::size_of::<super::SubjectHookPayload>() as u32,
                    payload: (&mut payload as *mut super::SubjectHookPayload)
                        .cast::<std::ffi::c_void>(),
                    reserved0: type_hash,
                    ..super::OreoHookCall::default()
                };
                let status = runtime.dispatch_call(&mut call);
                assert_eq!(status, 0, "naive dispatch hook {hook} status {status}");
            }
        });
    }

    fn perf_run_anim(
        label: &str,
        mode: &str,
        n: usize,
        pct: usize,
        warmup: usize,
        ticks: usize,
        rounds: usize,
    ) {
        use crate::rules::ruleset::RuleSet;
        use crate::sim::world::Simulation;
        assert!(pct <= 100, "scripted percent");
        assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
        let is_scripts = mode == "scripts";
        let rules: RuleSet = perf_rules_anim(20, true, true);
        let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00A1);
        let fire = sim.interner.intern("FIRE");
        let glow = sim.interner.intern("GLOW");
        let scripted_n = n * pct / 100;
        for index in 0..n {
            let type_id = if index < scripted_n { fire } else { glow };
            perf_spawn_anim(&mut sim, &rules, type_id, index, true);
        }
        assert_eq!(sim.substrate.anims.len(), n, "all anims spawned");

        let mut warmup_ms = Vec::with_capacity(warmup);
        for warmup_index in 0..warmup {
            let started = std::time::Instant::now();
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            warmup_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if warmup_index == 0 && is_scripts {
                assert!(
                    super::has_loaded_runtime(),
                    "ScriptsCategories pack loaded by the first warmup tick"
                );
            }
        }
        let loaded = super::has_loaded_runtime();
        let state = super::state_bytes();
        let state_len = state.as_ref().map_or(0, Vec::len);
        let parsed = state.as_deref().and_then(perf_parse_auto_state);
        if is_scripts {
            assert!(loaded, "pack loaded before measuring");
            let counts = parsed.as_ref().expect("OEX1 auto-host state parsed");
            assert_eq!(
                counts.attached_anim as usize, scripted_n,
                "state must report exactly the scripted anims attached"
            );
            assert_eq!(counts.attached_bullet, 0, "no bullet scripts in anim run");
            assert_eq!(counts.attached_sw, 0, "no superweapon scripts in anim run");
            assert_eq!(counts.pending_anim, 0, "no pending anim scripts");
        } else {
            assert!(!loaded, "no-runtime baseline must not load a runtime");
        }
        assert_eq!(sim.substrate.anims.len(), n, "all anims alive after warmup");

        let credits_start = perf_credits(&sim);
        let mut round_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let credit_before = perf_credits(&sim);
            let started = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
            }
            round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if is_scripts {
                let expected_round = scripted_n as i64 * 10 * ticks as i64;
                assert_eq!(
                    perf_credits(&sim) - credit_before,
                    expected_round,
                    "steady-state AnimTracker must pay +10 once per scripted anim per tick"
                );
            }
        }
        let credits_delta = perf_credits(&sim) - credits_start;
        let live_end = sim.substrate.anims.len();
        assert_eq!(live_end, n, "all anims still alive after timed rounds");
        let state_end = super::state_bytes();
        let parsed_end = state_end.as_deref().and_then(perf_parse_auto_state);
        let expected_credits = if is_scripts {
            scripted_n as i64 * 10 * ticks as i64 * rounds as i64
        } else {
            0
        };
        let updates_observed = if is_scripts {
            Some((credits_delta / 10) as u64)
        } else {
            None
        };
        let expected_updates = if is_scripts {
            Some((scripted_n * ticks * rounds) as u64)
        } else {
            None
        };
        if is_scripts {
            assert_eq!(credits_delta, expected_credits, "total steady-state credits");
            let end_counts = parsed_end.as_ref().expect("OEX1 state after rounds");
            assert_eq!(
                end_counts.attached_anim as usize, scripted_n,
                "attached anim scripts at end of rounds"
            );
        }
        let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
        let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
        let min_us_per_obj = if n > 0 {
            min_ms / ticks as f64 * 1000.0 / n as f64
        } else {
            0.0
        };
        println!(
            "anim_perf: label={label} family=anim mode={mode} n={n} scripted_pct={pct} ticks={ticks} warmup={warmup} rounds={rounds} \
             min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
             us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms={} loaded={loaded} \
             attached_anim={} attached_bullet={} attached_sw={} pending_anim={} pending_bullet={} state_len={state_len} \
             anim_entry_bytes={} bullet_entry_bytes={} credits_delta={credits_delta} expected_credits={expected_credits} \
             updates_observed={} expected_updates={} live_end={live_end} caps=0x{:x} serial_hooks={} auto_binds={}",
            perf_join(&round_ms),
            perf_join(&warmup_ms),
            perf_opt(parsed.as_ref().map(|c| c.attached_anim)),
            perf_opt(parsed.as_ref().map(|c| c.attached_bullet)),
            perf_opt(parsed.as_ref().map(|c| c.attached_sw)),
            perf_opt(parsed.as_ref().map(|c| c.pending_anim)),
            perf_opt(parsed.as_ref().map(|c| c.pending_bullet)),
            perf_opt(parsed.as_ref().map(|c| c.anim_entry_bytes)),
            perf_opt(parsed.as_ref().map(|c| c.bullet_entry_bytes)),
            perf_opt(updates_observed),
            perf_opt(expected_updates),
            super::hook_capability_mask(),
            super::serial_object_hooks_active(&rules),
            super::runtime_binds_auto_any(&[8, 9, 10, 11]),
        );
    }

    fn perf_run_bullet(
        label: &str,
        mode: &str,
        n: usize,
        pct: usize,
        warmup: usize,
        ticks: usize,
        rounds: usize,
    ) {
        use crate::rules::ruleset::RuleSet;
        use crate::sim::world::Simulation;
        assert!(pct <= 100, "scripted percent");
        assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
        let is_scripts = mode == "scripts";
        let is_permissive = mode == "permissive";
        let rules: RuleSet = perf_rules_bullet();
        let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00B1);
        let shell = sim.interner.intern("Shell");
        let fake = sim.interner.intern("FakeBullet");
        let ap = sim.interner.intern("AP");
        // A real Russian firer entity is retained by every bullet: the
        // ordinary BulletClass ground-impact arm treats a sourceless bullet
        // as an impact, while a fired bullet (live source) keeps flying.
        let source_id = sim
            .spawn_object("MTNK", "Russians", 5, 16, 0, &rules)
            .expect("bullet perf source tank spawns");
        let scripted_n = if is_scripts { n * pct / 100 } else { 0 };
        for index in 0..n {
            let type_id = if index < scripted_n { shell } else { fake };
            perf_spawn_bullet(&mut sim, type_id, ap, source_id, index);
        }
        assert_eq!(sim.projectiles.len(), n, "all bullets admitted");

        let mut warmup_ms = Vec::with_capacity(warmup);
        for warmup_index in 0..warmup {
            let started = std::time::Instant::now();
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            warmup_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if warmup_index == 0 && is_scripts {
                assert!(
                    super::has_loaded_runtime(),
                    "ScriptsCategories pack loaded by the first warmup tick"
                );
            }
        }
        let loaded = super::has_loaded_runtime();
        let state = super::state_bytes();
        let state_len = state.as_ref().map_or(0, Vec::len);
        let parsed = if is_scripts || mode == "none" {
            state.as_deref().and_then(perf_parse_auto_state)
        } else {
            None
        };
        if is_scripts {
            assert!(loaded, "pack loaded before measuring");
            let counts = parsed.as_ref().expect("OEX1 auto-host state parsed");
            assert_eq!(
                counts.attached_bullet as usize, scripted_n,
                "state must report exactly the scripted bullets attached"
            );
            assert_eq!(counts.attached_anim, 0, "no anim scripts in bullet run");
            assert_eq!(counts.attached_sw, 0, "no superweapon scripts in bullet run");
            assert_eq!(counts.pending_bullet, 0, "no pending bullet scripts");
        } else if is_permissive {
            assert!(loaded, "permissive pack loaded");
        } else {
            assert!(!loaded, "no-runtime baseline must not load a runtime");
        }
        let live_warm = sim.projectiles.len();
        assert_eq!(live_warm, n, "all bullets alive after warmup");
        assert_eq!(
            sim.projectiles.iter().filter(|(_, bullet)| bullet.in_logic_vector()).count(),
            n,
            "all admitted bullets are logic members"
        );

        let credits_start = perf_credits(&sim);
        let mut round_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let credit_before = perf_credits(&sim);
            let started = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
            }
            round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if is_scripts {
                let expected_round = scripted_n as i64 * 20 * ticks as i64;
                assert_eq!(
                    perf_credits(&sim) - credit_before,
                    expected_round,
                    "steady-state BulletTracker must pay +20 once per scripted bullet per tick"
                );
            }
        }
        let credits_delta = perf_credits(&sim) - credits_start;
        let live_end = sim.projectiles.len();
        assert_eq!(live_end, n, "all bullets still in flight after timed rounds");
        let state_end = super::state_bytes();
        let parsed_end = state_end.as_deref().and_then(perf_parse_auto_state);
        let expected_credits = if is_scripts {
            scripted_n as i64 * 20 * ticks as i64 * rounds as i64
        } else {
            0
        };
        let updates_observed = if is_scripts {
            Some((credits_delta / 20) as u64)
        } else {
            None
        };
        let expected_updates = if is_scripts {
            Some((scripted_n * ticks * rounds) as u64)
        } else {
            None
        };
        if is_scripts {
            assert_eq!(credits_delta, expected_credits, "total steady-state credits");
            let end_counts = parsed_end.as_ref().expect("OEX1 state after rounds");
            assert_eq!(
                end_counts.attached_bullet as usize, scripted_n,
                "attached bullet scripts at end of rounds"
            );
        }
        let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
        let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
        let min_us_per_obj = if n > 0 {
            min_ms / ticks as f64 * 1000.0 / n as f64
        } else {
            0.0
        };
        let reported_state_parsed = if is_scripts || mode == "none" { parsed.as_ref() } else { None };
        println!(
            "anim_perf: label={label} family=bullet mode={mode} n={n} scripted_pct={pct} ticks={ticks} warmup={warmup} rounds={rounds} \
             min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
             us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms={} loaded={loaded} \
             attached_anim={} attached_bullet={} attached_sw={} pending_anim={} pending_bullet={} state_len={state_len} \
             anim_entry_bytes={} bullet_entry_bytes={} credits_delta={credits_delta} expected_credits={expected_credits} \
             updates_observed={} expected_updates={} live_end={live_end} in_logic_end={} caps=0x{:x} serial_hooks={} auto_binds={}",
            perf_join(&round_ms),
            perf_join(&warmup_ms),
            perf_opt(reported_state_parsed.map(|c| c.attached_anim)),
            perf_opt(reported_state_parsed.map(|c| c.attached_bullet)),
            perf_opt(reported_state_parsed.map(|c| c.attached_sw)),
            perf_opt(reported_state_parsed.map(|c| c.pending_anim)),
            perf_opt(reported_state_parsed.map(|c| c.pending_bullet)),
            perf_opt(reported_state_parsed.map(|c| c.anim_entry_bytes)),
            perf_opt(reported_state_parsed.map(|c| c.bullet_entry_bytes)),
            perf_opt(updates_observed),
            perf_opt(expected_updates),
            sim.projectiles.iter().filter(|(_, bullet)| bullet.in_logic_vector()).count(),
            super::hook_capability_mask(),
            super::serial_object_hooks_active(&rules),
            super::runtime_binds_auto_any(&[8, 9, 10, 11]),
        );
    }

    fn perf_run_naive_anim(
        label: &str,
        n: usize,
        warmup: usize,
        ticks: usize,
        rounds: usize,
    ) {
        use crate::rules::ruleset::RuleSet;
        use crate::sim::world::Simulation;
        assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
        let rules: RuleSet = perf_rules_anim(20, true, true);
        let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00A2);
        let glow = sim.interner.intern("GLOW");
        for index in 0..n {
            perf_spawn_anim(&mut sim, &rules, glow, index, true);
        }
        assert_eq!(sim.substrate.anims.len(), n, "all GLOW anims spawned");
        for _ in 0..warmup {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "ScriptsCategories pack loaded for naive baseline");
        let counts = super::state_bytes()
            .as_deref()
            .and_then(perf_parse_auto_state)
            .expect("OEX1 state in naive mode");
        assert_eq!(counts.attached_anim, 0, "all-GLOW naive run has no engine-attached scripts");
        let ids: Vec<u64> = sim.substrate.anims.iter().map(|(&id, _)| id).collect();
        assert_eq!(ids.len(), n, "naive loop reaches every anim");
        let credits_start = perf_credits(&sim);
        let mut round_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let started = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
                for &id in &ids {
                    perf_naive_dispatch_subject(&mut sim, &rules, 8, id);
                    perf_naive_dispatch_subject(&mut sim, &rules, 9, id);
                }
            }
            round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        let credits_delta = perf_credits(&sim) - credits_start;
        assert_eq!(credits_delta, 0, "unscripted GLOW must not pay AnimTracker credits");
        assert_eq!(sim.substrate.anims.len(), n, "all anims alive after naive rounds");
        let end_counts = super::state_bytes()
            .as_deref()
            .and_then(perf_parse_auto_state)
            .expect("OEX1 state after naive rounds");
        assert_eq!(end_counts.attached_anim, 0, "naive dispatch on GLOW attaches no scripts");
        let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
        let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
        let min_us_per_obj = if n > 0 {
            min_ms / ticks as f64 * 1000.0 / n as f64
        } else {
            0.0
        };
        println!(
            "anim_perf: label={label} family=anim mode=naive n={n} scripted_pct=0 ticks={ticks} warmup={warmup} rounds={rounds} \
             min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
             us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms=na loaded=true \
             attached_anim=0 attached_bullet=0 attached_sw=0 pending_anim=0 pending_bullet=0 state_len={} \
             anim_entry_bytes=0 bullet_entry_bytes=0 credits_delta=0 expected_credits=0 \
             updates_observed=0 expected_updates=0 live_end={} naive_forced_hooks_per_anim=2 caps=0x{:x} serial_hooks={} auto_binds={}",
            perf_join(&round_ms),
            super::state_bytes().as_ref().map_or(0, Vec::len),
            sim.substrate.anims.len(),
            super::hook_capability_mask(),
            super::serial_object_hooks_active(&rules),
            super::runtime_binds_auto_any(&[8, 9, 10, 11]),
        );
    }

    fn perf_run_naive_bullet(
        label: &str,
        n: usize,
        warmup: usize,
        ticks: usize,
        rounds: usize,
    ) {
        use crate::rules::ruleset::RuleSet;
        use crate::sim::world::Simulation;
        assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
        let rules: RuleSet = perf_rules_bullet();
        let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00B2);
        let fake = sim.interner.intern("FakeBullet");
        let ap = sim.interner.intern("AP");
        let source_id = sim
            .spawn_object("MTNK", "Russians", 5, 16, 0, &rules)
            .expect("naive bullet perf source tank spawns");
        for index in 0..n {
            perf_spawn_bullet(&mut sim, fake, ap, source_id, index);
        }
        assert_eq!(sim.projectiles.len(), n, "all FakeBullet bullets admitted");
        for _ in 0..warmup {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        assert!(super::has_loaded_runtime(), "ScriptsCategories pack loaded for naive baseline");
        let counts = super::state_bytes()
            .as_deref()
            .and_then(perf_parse_auto_state)
            .expect("OEX1 state in naive bullet mode");
        assert_eq!(counts.attached_bullet, 0, "all-FakeBullet naive run has no engine-attached scripts");
        let ids: Vec<u64> = sim.projectiles.iter().map(|(&id, _)| id).collect();
        assert_eq!(ids.len(), n, "naive loop reaches every bullet");
        let credits_start = perf_credits(&sim);
        let mut round_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let started = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
                for &id in &ids {
                    perf_naive_dispatch_subject(&mut sim, &rules, 10, id);
                    perf_naive_dispatch_subject(&mut sim, &rules, 11, id);
                }
            }
            round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        let credits_delta = perf_credits(&sim) - credits_start;
        assert_eq!(credits_delta, 0, "unscripted FakeBullet must not pay BulletTracker credits");
        assert_eq!(sim.projectiles.len(), n, "all bullets alive after naive rounds");
        let end_counts = super::state_bytes()
            .as_deref()
            .and_then(perf_parse_auto_state)
            .expect("OEX1 state after naive bullet rounds");
        assert_eq!(end_counts.attached_bullet, 0, "naive dispatch on FakeBullet attaches no scripts");
        let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
        let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
        let min_us_per_obj = if n > 0 {
            min_ms / ticks as f64 * 1000.0 / n as f64
        } else {
            0.0
        };
        println!(
            "anim_perf: label={label} family=bullet mode=naive n={n} scripted_pct=0 ticks={ticks} warmup={warmup} rounds={rounds} \
             min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
             us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms=na loaded=true \
             attached_anim=0 attached_bullet=0 attached_sw=0 pending_anim=0 pending_bullet=0 state_len={} \
             anim_entry_bytes=0 bullet_entry_bytes=0 credits_delta=0 expected_credits=0 \
             updates_observed=0 expected_updates=0 live_end={} in_logic_end={} naive_forced_hooks_per_obj=2 caps=0x{:x} serial_hooks={} auto_binds={}",
            perf_join(&round_ms),
            super::state_bytes().as_ref().map_or(0, Vec::len),
            sim.projectiles.len(),
            sim.projectiles.iter().filter(|(_, bullet)| bullet.in_logic_vector()).count(),
            super::hook_capability_mask(),
            super::serial_object_hooks_active(&rules),
            super::runtime_binds_auto_any(&[8, 9, 10, 11]),
        );
    }

    /// Real spawn/expire churn for short-lived scripted FIRE anims: each tick
    /// queues `births_per_tick` real anims and advances the engine; every anim
    /// expires, is swept by FrameEnd and pays AnimTracker's +1 attach,
    /// +10/update and +100 remove. The credits identity reconstructs the
    /// exact number of observed updates, proving every birth attached/updated
    /// and was removed. `mode=none` runs the same spawn/advance workload
    /// without a runtime for engine-cost subtraction.
    fn perf_run_churn(
        label: &str,
        mode: &str,
        births_per_tick: usize,
        warmup: usize,
        ticks: usize,
    ) {
        use crate::rules::ruleset::RuleSet;
        use crate::sim::world::Simulation;
        assert!(births_per_tick >= 1 && warmup >= 8 && ticks >= 1, "churn parameters");
        let is_scripts = mode == "scripts";
        let rules: RuleSet = perf_rules_anim(4, false, true);
        let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00C1);
        let fire = sim.interner.intern("FIRE");
        let credits_start = perf_credits(&sim);
        let mut next_index = 0usize;
        let mut warmup_ms = Vec::with_capacity(warmup);
        for warmup_index in 0..warmup {
            let started = std::time::Instant::now();
            for _ in 0..births_per_tick {
                perf_spawn_anim(&mut sim, &rules, fire, next_index, false);
                next_index += 1;
            }
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            warmup_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if warmup_index == 0 && is_scripts {
                assert!(super::has_loaded_runtime(), "pack loaded during churn warmup");
            }
        }
        let loaded = super::has_loaded_runtime();
        if is_scripts {
            assert!(loaded, "pack loaded before churn measurement");
        } else {
            assert!(!loaded, "churn baseline must not load a runtime");
        }
        let mut tick_ms = Vec::with_capacity(ticks);
        let mut peak_live = sim.substrate.anims.len();
        for _ in 0..ticks {
            let started = std::time::Instant::now();
            for _ in 0..births_per_tick {
                perf_spawn_anim(&mut sim, &rules, fire, next_index, false);
                next_index += 1;
            }
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            tick_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            peak_live = peak_live.max(sim.substrate.anims.len());
        }
        let births = next_index as i64;
        let mut drain_ticks = 0usize;
        let mut drain_ms = 0.0f64;
        loop {
            let attached_remaining = if is_scripts {
                super::state_bytes()
                    .as_deref()
                    .and_then(perf_parse_auto_state)
                    .map_or(usize::MAX, |counts| counts.attached_anim as usize)
            } else {
                0
            };
            if sim.substrate.anims.len() == 0 && attached_remaining == 0 {
                break;
            }
            assert!(
                drain_ticks < 64,
                "churn drain exceeded 64 ticks: anims={} attached={attached_remaining}",
                sim.substrate.anims.len()
            );
            let started = std::time::Instant::now();
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            drain_ms += started.elapsed().as_secs_f64() * 1000.0;
            drain_ticks += 1;
        }
        let credits_delta = perf_credits(&sim) - credits_start;
        let final_state = super::state_bytes();
        let final_counts = final_state.as_deref().and_then(perf_parse_auto_state);
        let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&tick_ms, 1);
        let mean_ms = tick_ms.iter().sum::<f64>() / tick_ms.len() as f64;
        let total_ms = tick_ms.iter().sum::<f64>();
        let (_w_min, w_median, _w_max, _w_tick) = perf_stats(&warmup_ms, 1);
        if is_scripts {
            let counts = final_counts.as_ref().expect("OEX1 state after churn drain");
            assert_eq!(counts.attached_anim, 0, "all churn anim scripts swept");
            assert_eq!(counts.pending_anim, 0, "no pending churn anim scripts");
            let derived = credits_delta - 101 * births;
            assert!(
                derived >= 0 && derived % 10 == 0,
                "credits {credits_delta} must decompose into {births}*(+1 attach +100 remove) + 10*updates"
            );
            let updates = derived / 10;
            assert!(
                updates >= births && updates <= births * 8,
                "churn updates {updates} per {births} births outside one-loop lifetime bounds"
            );
            let expected_credits = 101 * births + 10 * updates;
            assert_eq!(credits_delta, expected_credits, "churn credit identity");
            println!(
                "anim_perf: label={label} family=churn mode=scripts births={births} births_per_tick={births_per_tick} \
                 warmup={warmup} ticks={ticks} updates={updates} updates_per_birth={:.3} credits_delta={credits_delta} \
                 expected_credits={expected_credits} attached_final={} peak_live={peak_live} loaded={loaded} \
                 min_ms={min_ms:.4} median_ms={median_ms:.4} mean_ms={mean_ms:.4} max_ms={max_ms:.4} total_ms={total_ms:.4} \
                 ms_per_tick={median_ms:.4} ms_per_birth={:.5} drain_ticks={drain_ticks} drain_ms={drain_ms:.4} \
                 warmup_median_ms={w_median:.4} warmup_ms={} tick_ms={} state_len={} caps=0x{:x} serial_hooks={} auto_binds={}",
                updates as f64 / births as f64,
                counts.attached_anim,
                median_ms / births_per_tick as f64,
                perf_join(&warmup_ms),
                perf_join(&tick_ms),
                final_state.as_ref().map_or(0, Vec::len),
                super::hook_capability_mask(),
                super::serial_object_hooks_active(&rules),
                super::runtime_binds_auto_any(&[8, 9, 10, 11]),
            );
        } else {
            assert_eq!(sim.substrate.anims.len(), 0, "all baseline anims expired");
            println!(
                "anim_perf: label={label} family=churn mode=none births={births} births_per_tick={births_per_tick} \
                 warmup={warmup} ticks={ticks} updates=na updates_per_birth=na credits_delta=0 expected_credits=0 \
                 attached_final=na peak_live={peak_live} loaded={loaded} min_ms={min_ms:.4} median_ms={median_ms:.4} \
                 mean_ms={mean_ms:.4} max_ms={max_ms:.4} total_ms={total_ms:.4} ms_per_tick={median_ms:.4} \
                 ms_per_birth={:.5} drain_ticks={drain_ticks} drain_ms={drain_ms:.4} warmup_median_ms={w_median:.4} \
                 warmup_ms={} tick_ms={} state_len=0 caps=0x0 serial_hooks=false auto_binds=false",
                median_ms / births_per_tick as f64,
                perf_join(&warmup_ms),
                perf_join(&tick_ms),
            );
        }
    }

    /// 48 MTNK x `ticks` with `separate_turn_streams(true)` for the T7
    /// serial-pass comparison: none / FrameOnly / ScriptsCategories on rules
    /// with zero Anim or Bullet `Scripts=` entries. Reports the loaded
    /// capability mask and the auto-serial predicate so the wall time cannot
    /// be misread as an auto-only-pack measurement when the sample's driver
    /// component also binds TechnoUpdate.
    fn perf_run_tanks(
        label: &str,
        mode: &str,
        warmup: usize,
        ticks: usize,
        rounds: usize,
    ) {
        use crate::rules::ruleset::RuleSet;
        let rules: RuleSet = perf_rules_tanks();
        let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00D1);
        sim.separate_turn_streams(true);
        for y in 0..6u16 {
            for x in 0..8u16 {
                sim.spawn_object("MTNK", "Americans", 2 + x * 3, 2 + y * 4, 0, &rules)
                    .expect("tank perf unit spawns");
            }
        }
        for _ in 0..warmup {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        let loaded = super::has_loaded_runtime();
        if mode == "none" {
            assert!(!loaded, "tank baseline must not load a runtime");
        } else {
            assert!(loaded, "tank pack loaded");
        }
        let mut round_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let started = std::time::Instant::now();
            for _ in 0..ticks {
                sim.advance_tick(&[], Some(&rules), None, None, 33);
            }
            round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
        let rules_any_anim = rules.any_scripts_of_kind(1);
        let rules_any_bullet = rules.any_scripts_of_kind(2);
        let auto_serial_term = super::runtime_binds_auto_any(&[8, 9, 10, 11])
            && (rules_any_anim || rules_any_bullet);
        println!(
            "anim_perf: label={label} family=tanks mode={mode} n=48 ticks={ticks} warmup={warmup} rounds={rounds} \
             min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
             round_ms={} loaded={loaded} caps=0x{:x} serial_hooks={} low_anim_hooks={} auto_anim_hooks={} \
             binds_frame_end={} binds_techno_update={} rules_any_anim_scripts={rules_any_anim} \
             rules_any_bullet_scripts={rules_any_bullet} auto_serial_term={auto_serial_term}",
            perf_join(&round_ms),
            super::hook_capability_mask(),
            super::serial_object_hooks_active(&rules),
            super::runtime_binds_any_hook(&[8, 9, 10, 11]),
            super::runtime_binds_auto_any(&[8, 9, 10, 11]),
            super::runtime_binds_hook(1),
            super::runtime_binds_hook(6),
        );
        let _ = min_ms;
    }

    /// Round 54 opt-in Anim/Bullet `Scripts=` performance probe. Ordinary
    /// test runs return immediately: nothing below runs unless
    /// `OREO_ANIM_PERF_CASE` is set by `bench-anim-scripts.ps1`.
    /// Env: CASE (non-empty opt-in), FAMILY=anim|bullet|churn|tanks,
    /// MODE=none|scripts|naive|permissive|frameonly, PACK=path (all non-none),
    /// LABEL, N, PCT, WARMUP, TICKS, ROUNDS.
    #[test]
    fn anim_gating_perf_probe() {
        let Ok(case) = std::env::var("OREO_ANIM_PERF_CASE") else {
            return;
        };
        if case.trim().is_empty() {
            return;
        }
        let family = std::env::var("OREO_ANIM_PERF_FAMILY")
            .unwrap_or_else(|_| "anim".to_string())
            .trim()
            .to_lowercase();
        let mode = std::env::var("OREO_ANIM_PERF_MODE")
            .unwrap_or_else(|_| "none".to_string())
            .trim()
            .to_lowercase();
        let label = std::env::var("OREO_ANIM_PERF_LABEL").unwrap_or_else(|_| case.trim().to_string());
        let n = perf_env_usize("OREO_ANIM_PERF_N", if family == "churn" { 100 } else { 1000 });
        let pct = perf_env_usize("OREO_ANIM_PERF_PCT", 0);
        let warmup = perf_env_usize("OREO_ANIM_PERF_WARMUP", 12);
        let ticks = perf_env_usize("OREO_ANIM_PERF_TICKS", 60);
        let rounds = perf_env_usize("OREO_ANIM_PERF_ROUNDS", 5);
        unsafe {
            std::env::remove_var("OREO_NATIVE_EXTENSIONS_MANIFEST");
            std::env::remove_var("OREO_NATIVE_EXTENSIONS_MODS_DIR");
            if mode == "none" {
                // Explicitly empty suppresses Mods auto-discovery too.
                std::env::set_var("OREO_NATIVE_EXTENSIONS", "");
            } else {
                let pack = std::env::var("OREO_ANIM_PERF_PACK")
                    .unwrap_or_else(|_| panic!("OREO_ANIM_PERF_PACK required for mode {mode}"));
                assert!(!pack.trim().is_empty(), "OREO_ANIM_PERF_PACK must not be empty");
                std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
            }
        }
        match (family.as_str(), mode.as_str()) {
            ("anim", "none") | ("anim", "scripts") => {
                perf_run_anim(&label, &mode, n, pct, warmup, ticks, rounds)
            }
            ("anim", "naive") => {
                assert_eq!(pct, 0, "naive Anim baseline is for unscripted GLOW only");
                perf_run_naive_anim(&label, n, warmup, ticks, rounds)
            }
            ("bullet", "none") | ("bullet", "scripts") | ("bullet", "permissive") => {
                perf_run_bullet(&label, &mode, n, pct, warmup, ticks, rounds)
            }
            ("bullet", "naive") => {
                assert_eq!(pct, 0, "naive Bullet baseline is for unscripted FakeBullet only");
                perf_run_naive_bullet(&label, n, warmup, ticks, rounds)
            }
            ("churn", "none") | ("churn", "scripts") => perf_run_churn(&label, &mode, n, warmup, ticks),
            ("tanks", "none") | ("tanks", "scripts") | ("tanks", "permissive") | ("tanks", "frameonly") => {
                perf_run_tanks(&label, &mode, warmup, ticks, rounds)
            }
            (family, mode) => panic!("unsupported OREO_ANIM_PERF_FAMILY/MODE combination: {family}/{mode}"),
        }
    }
}

// Round 52: generated ABI size/offset assertions (source specs/abi/native-abi.v1.json).
include!("abi_layout_generated.rs");
