//! Round 60: safe, test-only facade for the `ext_native_host_contract`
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
//! No production build enables this module and nothing here is part of the
//! game, SDK or extension ABI. Every scope restores the thread-local state it
//! changed, including while an assertion inside it unwinds.

use super::{
    DecisionReadOnlyGuard, SAFE_ACTIVE, SAFE_FRAMES, SafeFrame, WORLD_DEPTH, WorldGuard,
};
use crate::rules::ruleset::RuleSet;
use crate::sim::world::Simulation;

/// Maximum nesting depth accepted by the Host world callbacks.
pub const MAX_WORLD_REENTRANCY_DEPTH: usize = super::MAX_WORLD_REENTRANCY_DEPTH;
/// Positive status returned by Host get/set/action past the depth bound.
pub const HOST_WORLD_REFUSED: i32 = super::HOST_WORLD_REFUSED;
/// Status returned by Host Set / non-Log Action / Modify while a read-only
/// damage decision Hook (`16` / `17`) is dispatching.
pub const HOST_DECISION_READONLY_REFUSED: i32 = super::HOST_DECISION_READONLY_REFUSED;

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
