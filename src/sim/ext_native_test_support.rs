//! Round 60/61: safe, test-only facade for the `ext_native_host_contract`
//! Cargo integration test target.
//!
//! Round 59 §4 planned to move the pure host-contract tests out of the giant
//! `sim::ext_native::tests` module. An integration test is a separate crate,
//! so it cannot reach the private thread-local world/decision state or the
//! `extern "C"` Host callbacks directly. This module is a child of
//! `sim::ext_native` compiled only with the non-default `test-support`
//! feature. It exposes the minimal safe surface those moved tests need:
//! restoring scopes that install the same world / safe-dispatch /
//! read-only-decision state the production hook dispatch installs, and safe
//! wrappers around the Host callbacks that keep the raw pointers, `unsafe`
//! calls and sentinel outputs inside the crate.
//!
//! Round 61 (second split slice) adds the narrow world/frame helpers the
//! migrated `host_money_read_and_action_prevalidation_contract` needs:
//! [`with_host_world`], [`with_world_safe_frame`], [`safe_handle_action`],
//! [`action_targets_entity_slot`], [`HOST_PROPERTY_MONEY`] and [`cell_ref`].
//! No production build enables this module and nothing here is part of the
//! game, SDK or extension ABI. Every scope restores the thread-local state it
//! changed, including while an assertion inside it unwinds.

use super::{
    CURRENT_RULES, CURRENT_WORLD, DecisionReadOnlyGuard, SAFE_ACTIVE, SAFE_FRAMES, SafeFrame,
    WORLD_DEPTH, WorldGuard,
};
use crate::rules::ruleset::RuleSet;
use crate::sim::world::Simulation;

pub use super::{
    OreoReadModelRequest, OreoReadModelResult, READ_MODEL_MAX_CUSTOM_ARG_BYTES,
    READ_MODEL_MAX_REQUESTS, ReadModelProviderFn,
};

/// Safe test-facing wrapper for the S1 set-once provider installer.
pub fn install_read_model_provider(provider: ReadModelProviderFn) -> bool {
    super::install_read_model_provider(provider)
}

/// Whether the S1 generic read-model provider is installed in this process.
pub fn has_read_model_provider() -> bool {
    super::has_read_model_provider()
}

/// Safe wrapper around the S1 generic read-model host callback. The caller
/// supplies live request/result slices; world/rules still come only from the
/// current `WorldGuard`, and the same buffer/limit checks run as production.
///
/// # Safety
/// The caller must keep the slices alive for the synchronous call. World
/// pointers are never supplied by the caller; call inside
/// [`with_world_guard`] for the forwarding path.
pub unsafe fn host_read_model(
    requests: &[OreoReadModelRequest],
    results: &mut [OreoReadModelResult],
) -> i32 {
    let Ok(request_count) = u32::try_from(requests.len()) else {
        return 1;
    };
    let Ok(result_capacity) = u32::try_from(results.len()) else {
        return 1;
    };
    // SAFETY: the host callback only reads `requests`/`results` within the
    // supplied lengths; pointers come from live slices for this sync call.
    unsafe {
        super::host_read_model(
            std::ptr::null_mut(),
            requests.as_ptr(),
            request_count,
            results.as_mut_ptr(),
            result_capacity,
        )
    }
}

/// Maximum nesting depth accepted by the Host world callbacks.
pub const MAX_WORLD_REENTRANCY_DEPTH: usize = super::MAX_WORLD_REENTRANCY_DEPTH;
/// Positive status returned by Host get/set/action past the depth bound.
pub const HOST_WORLD_REFUSED: i32 = super::HOST_WORLD_REFUSED;
/// Status returned by Host Set / non-Log Action / Modify while a read-only
/// damage decision Hook (`16` / `17`) is dispatching.
pub const HOST_DECISION_READONLY_REFUSED: i32 = super::HOST_DECISION_READONLY_REFUSED;
/// Read-only House credit property (`OreoProperty.Money`, 82).
pub const HOST_PROPERTY_MONEY: i32 = super::HOST_PROPERTY_MONEY;

struct RestoreWorldDepth(usize);

impl Drop for RestoreWorldDepth {
    fn drop(&mut self) {
        WORLD_DEPTH.with(|cell| cell.set(self.0));
    }
}

/// The calling thread's current world reentrancy depth.
pub fn world_depth() -> usize {
    WORLD_DEPTH.with(|cell| cell.get())
}

/// True only while the calling thread may use Host world access (inside the
/// reentrancy bound).
pub fn host_world_access_permitted() -> bool {
    super::host_world_access_permitted()
}

/// Temporarily sets the calling thread's world reentrancy depth to `depth` for
/// `body`, restoring the previous depth on return or unwind. Used by the
/// over-deep refusal tests without handing out the thread-local cell.
pub fn with_world_depth_override<R>(depth: usize, body: impl FnOnce() -> R) -> R {
    let previous = WORLD_DEPTH.with(|cell| cell.replace(depth));
    let _restore = RestoreWorldDepth(previous);
    body()
}

/// Runs `body` inside the production RAII world guard: the same pointer
/// installation and depth accounting a real hook dispatch uses. The guard
/// drops (clearing the world/rules pointers and decrementing the depth) before
/// this function returns or unwinds. `sim` and `rules` stay borrowed for the
/// whole scope, so the pointers the callbacks observe cannot dangle.
pub fn with_world_guard<R>(
    sim: &mut Simulation,
    rules: &RuleSet,
    body: impl FnOnce() -> R,
) -> R {
    let _guard = WorldGuard::enter(sim, rules);
    body()
}

/// Safe Host `Get` wrapper: reads `property` of `subject` into `out` without
/// the callback context. Returns the callback status; `out` is only written on
/// success.
pub fn host_get(subject: u64, property: i32, out: &mut i64) -> i32 {
    // SAFETY: the Host callbacks ignore their context; `out` is a live,
    // aligned `i64` for the duration of the synchronous call.
    unsafe { super::host_get(std::ptr::null_mut(), subject, property, out) }
}

/// Safe Host `Set` wrapper without the callback context.
pub fn host_set(subject: u64, property: i32, value: i64) -> i32 {
    // SAFETY: the Host callbacks ignore their context.
    unsafe { super::host_set(std::ptr::null_mut(), subject, property, value) }
}

/// Safe Host `Action` wrapper without the callback context. `out` is the
/// caller-owned receipt slot; a refused action leaves it untouched.
pub fn host_action(action: i32, target: u64, value: i64, out: &mut i64) -> i32 {
    // SAFETY: the Host callbacks ignore their context; `out` is a live,
    // aligned `i64` for the duration of the synchronous call.
    unsafe { super::host_action(std::ptr::null_mut(), action, target, value, out) }
}

/// Safe Host `Modify` wrapper without the callback context. `out` is the
/// caller-owned handle receipt slot; a refused Modify leaves it untouched.
#[allow(clippy::too_many_arguments)]
pub fn host_modify(
    subject: u64,
    property: i32,
    op: i32,
    value: i64,
    frames: i32,
    source: u64,
    group: i32,
    out: &mut i64,
) -> i32 {
    // SAFETY: the Host callbacks ignore their context; `out` is a live,
    // aligned `i64` for the duration of the synchronous call.
    unsafe {
        super::host_modify_api(
            std::ptr::null_mut(),
            subject,
            property,
            op,
            value,
            frames,
            source,
            group,
            out,
        )
    }
}

/// Buffer shape for [`host_ini_value`]. It names the raw C ABI cases the
/// callback contract distinguishes without exposing a raw pointer to tests.
pub enum IniValueBuffer<'a> {
    /// Null buffer with zero capacity: sizing query only.
    Sizing,
    /// Null buffer with a non-zero declared capacity: still a sizing query
    /// and never a write.
    NullWithCapacity(u32),
    /// Writable buffer; the callback copies when its capacity covers the
    /// required UTF-8 length and otherwise writes nothing.
    Buffer(&'a mut [u8]),
}

/// Safe Host `IniValue` wrapper without the callback context.
///
/// `key` is validated by the callback itself (empty or non-UTF-8 bytes answer
/// `-1`), so the facade forwards the slice unchanged. The category is passed
/// through so the contract's `category > 255` rejection stays observable.
pub fn host_ini_value(
    category: u32,
    type_name_hash: u64,
    key: &[u8],
    buffer: IniValueBuffer<'_>,
) -> i32 {
    let key_len = u32::try_from(key.len()).expect("Host IniValue key length fits u32");
    let (out_ptr, out_cap): (*mut u8, u32) = match buffer {
        IniValueBuffer::Sizing => (std::ptr::null_mut(), 0),
        IniValueBuffer::NullWithCapacity(capacity) => (std::ptr::null_mut(), capacity),
        IniValueBuffer::Buffer(bytes) => (
            bytes.as_mut_ptr(),
            u32::try_from(bytes.len()).expect("Host IniValue buffer length fits u32"),
        ),
    };
    // SAFETY: the Host callbacks ignore their context; `key` is readable for
    // `key_len` bytes and the buffer shape supplies either a null output or a
    // live slice for the synchronous call.
    unsafe {
        super::host_ini_value(
            std::ptr::null_mut(),
            category,
            type_name_hash,
            key.as_ptr(),
            key_len,
            out_ptr,
            out_cap,
        )
    }
}

/// Invalid-argument probe: calls Host `IniValue` with a null key pointer and a
/// non-zero declared length. The callback must reject it before reading.
pub fn host_ini_value_with_null_key(category: u32, type_name_hash: u64, key_len: u32) -> i32 {
    // SAFETY: the null key is exactly the invalid argument under test; the
    // callback checks the pointer and length before forming a slice.
    unsafe {
        super::host_ini_value(
            std::ptr::null_mut(),
            category,
            type_name_hash,
            std::ptr::null(),
            key_len,
            std::ptr::null_mut(),
            0,
        )
    }
}

/// Runs `body` inside a fresh safe-dispatch frame: `SAFE_ACTIVE` is set and a
/// new `SAFE_FRAMES` frame is pushed, as `dispatch_with_world_value` does for
/// a real hook callback. Returns the body's result together with the number of
/// commands queued on that frame. Both thread-local states are restored even
/// if the body unwinds.
pub fn with_safe_dispatch_frame<R>(body: impl FnOnce() -> R) -> (R, usize) {
    let previous_active = SAFE_ACTIVE.with(|cell| cell.replace(true));
    SAFE_FRAMES.with(|frames| frames.borrow_mut().push(SafeFrame::default()));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    let queued = SAFE_FRAMES
        .with(|frames| frames.borrow_mut().pop())
        .map_or(0, |frame| frame.queue.len());
    SAFE_ACTIVE.with(|cell| cell.set(previous_active));
    match outcome {
        Ok(result) => (result, queued),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Opaque RAII scope for a read-only damage decision Hook (`16` / `17`). Drop
/// restores the previous hook id.
pub struct DecisionReadOnlyScope {
    _guard: DecisionReadOnlyGuard,
}

/// Enters the read-only decision state of Hook `hook`; nested scopes restore
/// the outer hook on drop.
pub fn enter_decision_readonly_hook(hook: u32) -> DecisionReadOnlyScope {
    DecisionReadOnlyScope {
        _guard: DecisionReadOnlyGuard::enter(hook),
    }
}

/// The read-only decision hook currently dispatching on this thread, if any.
pub fn decision_readonly_hook() -> Option<u32> {
    super::decision_readonly_hook()
}

struct RestoreWorldPointers {
    world: *const Simulation,
    rules: *const RuleSet,
}

impl Drop for RestoreWorldPointers {
    fn drop(&mut self) {
        CURRENT_WORLD.with(|cell| cell.set(self.world));
        CURRENT_RULES.with(|cell| cell.set(self.rules));
    }
}

/// Installs `sim` and `rules` as the calling thread's Host world/rules
/// pointers for `body`, restoring the previous pointers on return or unwind.
/// Does not change the world reentrancy depth or the safe-dispatch frame
/// stack: this is the read-only world context alone, as a host callback sees
/// it while reading a House before any deferred command is drained.
pub fn with_host_world<R>(sim: &Simulation, rules: &RuleSet, body: impl FnOnce() -> R) -> R {
    let previous_world = CURRENT_WORLD.with(|cell| cell.replace(sim as *const Simulation));
    let previous_rules = CURRENT_RULES.with(|cell| cell.replace(rules as *const RuleSet));
    let _restore = RestoreWorldPointers {
        world: previous_world,
        rules: previous_rules,
    };
    body()
}

/// Safe wrapper around the production enqueue-time Action validation and
/// queueing path. `sim`/`rules` are passed explicitly, as `safe_handle_action`
/// receives them from the live callback; `out` is the caller-owned receipt
/// slot. Queue commands in a [`with_world_safe_frame`] or
/// [`with_safe_dispatch_frame`] scope.
pub fn safe_handle_action(
    sim: &Simulation,
    rules: &RuleSet,
    action: i32,
    target: u64,
    value: i64,
    out: &mut i64,
) -> i32 {
    // SAFETY: `out` is a live, aligned `i64` for the duration of the
    // synchronous call; the production helper only writes through it.
    super::safe_handle_action(sim, rules, action, target, value, out as *mut i64)
}

/// True when an Action target is an entity slot (rather than e.g. the stock
/// variable id used by SetVar).
pub fn action_targets_entity_slot(action: i32) -> bool {
    super::action_targets_entity_slot(action)
}

/// The engine's packed cell reference helper used by the prevalidation test.
pub fn cell_ref(x: u16, y: u16) -> i64 {
    crate::sim::ext_modules::cell_ref(x, y)
}

/// Runs `body(sim, rules)` with a fresh safe-dispatch frame active and
/// `sim`/`rules` installed as the Host world/rules pointers. On normal return
/// the frame is popped, the previous world pointers and `SAFE_ACTIVE` are
/// restored, and the frame's queued commands are drained through the
/// production `drain_safe_commands` before the result is returned. If the
/// body unwinds, thread-local state is restored and the panic is resumed
/// without draining anything.
pub fn with_world_safe_frame<R>(
    sim: &mut Simulation,
    rules: &RuleSet,
    body: impl FnOnce(&Simulation, &RuleSet) -> R,
) -> R {
    let previous_active = SAFE_ACTIVE.with(|cell| cell.replace(true));
    SAFE_FRAMES.with(|frames| frames.borrow_mut().push(SafeFrame::default()));
    let previous_world = CURRENT_WORLD.with(|cell| cell.replace(&*sim as *const Simulation));
    let previous_rules = CURRENT_RULES.with(|cell| cell.replace(rules as *const RuleSet));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&*sim, rules)));
    CURRENT_WORLD.with(|cell| cell.set(previous_world));
    CURRENT_RULES.with(|cell| cell.set(previous_rules));
    let frame = SAFE_FRAMES.with(|frames| frames.borrow_mut().pop());
    SAFE_ACTIVE.with(|cell| cell.set(previous_active));
    match outcome {
        Ok(result) => {
            if let Some(frame) = frame {
                super::drain_safe_commands(sim, rules, frame);
            }
            result
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}
