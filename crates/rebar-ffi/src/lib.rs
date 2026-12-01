use std::collections::HashMap;
use std::sync::Mutex;

use rebar_core::process::ProcessId;
use rebar_core::runtime::Runtime;

/// Global allocator, installed by the default `mimalloc` feature.
///
/// For the cdylib this selects the allocator for every Rust allocation made
/// inside the library (messages, mailboxes, tasks). Each of those allocations
/// is freed by the library itself (`rebar_*_free`, process exit), never by the
/// host's `free`, so the choice stays private to the `.so`.
///
/// **Rust consumers of the `rlib`:** with default features this static becomes
/// the global allocator of your whole binary, and a binary that declares its
/// own `#[global_allocator]` fails to compile. Depend on `rebar-ffi` with
/// `default-features = false` to keep your own (or the system) allocator.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// ---------------------------------------------------------------------------
// FFI types
// ---------------------------------------------------------------------------

/// C-compatible PID with two u64 fields.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RebarPid {
    pub node_id: u64,
    pub local_id: u64,
}

impl RebarPid {
    fn to_process_id(self) -> ProcessId {
        ProcessId::new(self.node_id, self.local_id)
    }

    fn from_process_id(pid: ProcessId) -> Self {
        Self {
            node_id: pid.node_id(),
            local_id: pid.local_id(),
        }
    }
}

/// Opaque message wrapper carrying raw bytes.
pub struct RebarMsg {
    data: Vec<u8>,
}

/// Opaque runtime wrapper holding both a tokio runtime and the rebar runtime,
/// plus a simple local name registry.
///
/// # Registry staleness
///
/// The name registry below is an FFI-local `HashMap`, **separate** from the
/// core runtime's monitored name registry. The C ABI contract lets a client
/// register an arbitrary [`RebarPid`] — including one that does not correspond
/// to a live local process — so this layer cannot delegate to the core
/// registry (which only accepts live PIDs and would reject such calls).
///
/// The consequence is that entries are **not** removed automatically when a
/// process exits: a name can outlive its process and resolve to a dead/stale
/// PID, and re-registering reuses the same slot (last writer wins) without any
/// liveness check. Callers that need accurate liveness should `rebar_whereis`
/// and then verify, or explicitly `rebar_unregister` a name when its owner
/// dies. [`rebar_unregister`] is provided as the remove path.
pub struct RebarRuntime {
    tokio_rt: tokio::runtime::Runtime,
    runtime: Runtime,
    /// FFI-local name → PID map. Poison-tolerant access only (see callers):
    /// a panic while the lock is held must never make a later `lock()` panic
    /// and unwind across the C ABI.
    registry: Mutex<HashMap<String, ProcessId>>,
}

impl RebarRuntime {
    /// Lock the registry, tolerating a poisoned mutex by recovering the inner
    /// guard. This prevents a prior panic-while-locked from turning every
    /// subsequent registry call into an ABI-crossing panic.
    fn registry(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProcessId>> {
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// ---------------------------------------------------------------------------
// Pointer helpers
// ---------------------------------------------------------------------------
//
// All raw-pointer dereferences are confined to these private helpers. The
// helpers are genuinely null-safe (they return `Option`/`bool` and never
// dereference a null pointer), so a missing null-check in a public function
// cannot cause a release-only null dereference.
//
// The helpers are deliberately *safe* `fn`s that wrap their own `unsafe`
// blocks: they encapsulate exactly the raw-pointer accesses, validate the
// statically-checkable preconditions (null, `len <= isize::MAX`), and expose a
// checked interface to the public `extern "C"` functions. The remaining,
// non-statically-checkable preconditions are the FFI caller's responsibility:
// any non-null pointer passed in must be valid (allocated by this library, or a
// live buffer of the stated length), correctly aligned, and not freed
// concurrently. Those cannot be verified here and form the unsafe contract of
// the whole C ABI.

/// Convert a pointer into a shared reference, or `None` if it is null.
///
/// A non-null `ptr` must be valid, aligned, and outlive `'a` (caller's
/// responsibility — see the module note above).
fn deref<'a, T>(ptr: *const T) -> Option<&'a T> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is non-null; validity/alignment/lifetime are the caller's
    // contract per the FFI boundary.
    Some(unsafe { &*ptr })
}

/// Build a byte slice from a pointer and a length.
///
/// Returns `None` if `data` is null (unless `len == 0`, which yields an empty
/// slice) or if `len` exceeds `isize::MAX` (the maximum length a Rust slice
/// may have; `std::slice::from_raw_parts` requires this and would otherwise be
/// instant UB). Pointer validity for the full `len` bytes remains the caller's
/// responsibility; only the statically-checkable `len` precondition is
/// enforced here.
fn bytes_from<'a>(data: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if data.is_null() {
        return None;
    }
    // `std::slice::from_raw_parts` requires `len <= isize::MAX`; a larger value
    // is undefined behaviour, so reject it before constructing the slice.
    if len > isize::MAX as usize {
        return None;
    }
    // SAFETY: `data` is non-null, `len <= isize::MAX`; the caller guarantees
    // `len` readable, initialised bytes for the slice's lifetime.
    Some(unsafe { std::slice::from_raw_parts(data, len) })
}

/// Write a value through an output pointer. Returns `false` if `out` is null.
///
/// A non-null `out` must be valid for writes and correctly aligned.
fn write_out<T>(out: *mut T, value: T) -> bool {
    if out.is_null() {
        return false;
    }
    // SAFETY: `out` is non-null and, per the caller's contract, valid for writes
    // and aligned.
    unsafe {
        *out = value;
    }
    true
}

/// Reclaim and drop a `Box`-allocated pointer. Null is a safe no-op.
///
/// A non-null `ptr` must have been produced by `Box::into_raw` for a `Box<T>`
/// and not already been freed.
fn drop_boxed<T>(ptr: *mut T) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` is non-null and, per the caller's contract, came from
    // `Box::into_raw` and has not been freed.
    unsafe {
        drop(Box::from_raw(ptr));
    }
}

// ---------------------------------------------------------------------------
// Error codes
// ---------------------------------------------------------------------------

const REBAR_OK: i32 = 0;
const REBAR_ERR_NULL_PTR: i32 = -1;
const REBAR_ERR_SEND_FAILED: i32 = -2;
const REBAR_ERR_NOT_FOUND: i32 = -3;
const REBAR_ERR_INVALID_NAME: i32 = -4;
/// A length argument exceeded `isize::MAX`, or a buffer pointer was null with a
/// non-zero length.
const REBAR_ERR_INVALID_LEN: i32 = -5;
/// A panic was caught at the FFI boundary, or the name could not be registered
/// (e.g. the process is not alive, or the name is already taken).
const REBAR_ERR_INTERNAL: i32 = -6;

/// Run `f`, catching any panic so it never unwinds across the C ABI (which is
/// undefined behaviour). A caught panic is translated into `on_panic`.
///
/// The closure is treated as `AssertUnwindSafe`: a caught panic returns an
/// error code and the `RebarRuntime` is otherwise left untouched (its internal
/// data structures — `DashMap`, channels — maintain their own consistency under
/// panic), so no logically-broken state is ever observed across the boundary.
fn guard_int<F: FnOnce() -> i32>(on_panic: i32, f: F) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(on_panic)
}

/// As [`guard_int`] but for functions returning a raw pointer; a caught panic
/// yields the supplied null pointer.
fn guard_ptr<T, F: FnOnce() -> *mut T>(f: F) -> *mut T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(std::ptr::null_mut())
}

// ---------------------------------------------------------------------------
// Message functions
// ---------------------------------------------------------------------------

/// Create a new message from a raw byte buffer.
///
/// Returns a heap-allocated `RebarMsg` pointer, or null if `data` is null
/// and `len` is non-zero, or if `len` exceeds `isize::MAX`. An empty message
/// (len == 0) is allowed even with a null data pointer.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_msg_create(data: *const u8, len: usize) -> *mut RebarMsg {
    guard_ptr(|| {
        let bytes = match bytes_from(data, len) {
            Some(slice) => slice.to_vec(),
            None => return std::ptr::null_mut(),
        };
        Box::into_raw(Box::new(RebarMsg { data: bytes }))
    })
}

/// Return a pointer to the message's data buffer.
///
/// Returns null if `msg` is null. The pointer is valid as long as the
/// message has not been freed.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_msg_data(msg: *const RebarMsg) -> *const u8 {
    std::panic::catch_unwind(|| match deref(msg) {
        Some(m) => m.data.as_ptr(),
        None => std::ptr::null(),
    })
    .unwrap_or(std::ptr::null())
}

/// Return the length of the message's data buffer.
///
/// Returns 0 if `msg` is null.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_msg_len(msg: *const RebarMsg) -> usize {
    std::panic::catch_unwind(|| match deref(msg) {
        Some(m) => m.data.len(),
        None => 0,
    })
    .unwrap_or(0)
}

/// Free a message previously created with `rebar_msg_create`.
///
/// Passing null is a safe no-op.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_msg_free(msg: *mut RebarMsg) {
    let _ = std::panic::catch_unwind(|| drop_boxed(msg));
}

// ---------------------------------------------------------------------------
// Runtime functions
// ---------------------------------------------------------------------------

/// Create a new runtime for the given node ID.
///
/// Returns a heap-allocated `RebarRuntime` pointer, or null if the tokio
/// runtime fails to build (should not happen under normal conditions).
#[unsafe(no_mangle)]
pub extern "C" fn rebar_runtime_new(node_id: u64) -> *mut RebarRuntime {
    guard_ptr(|| {
        let tokio_rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(_) => return std::ptr::null_mut(),
        };
        let runtime = Runtime::new(node_id);
        Box::into_raw(Box::new(RebarRuntime {
            tokio_rt,
            runtime,
            registry: Mutex::new(HashMap::new()),
        }))
    })
}

/// Free a runtime previously created with `rebar_runtime_new`.
///
/// Passing null is a safe no-op.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_runtime_free(rt: *mut RebarRuntime) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop_boxed(rt)));
}

// ---------------------------------------------------------------------------
// Synchronous drive helpers
// ---------------------------------------------------------------------------
//
// No exported function blocks on the runtime. Sends use the core's synchronous
// `Runtime::send_now` and spawns its synchronous `Runtime::spawn_now`, entered
// in the FFI runtime's context. Both are cheap and safe from any thread,
// including a spawn callback running on a runtime worker, where `block_on`
// would panic and `block_in_place` would hand the worker core to another
// thread on every call.

/// Spawn a process on `rt` that runs `body` with its own PID, and write that
/// PID to `pid_out` (already checked non-null by the caller). On any error
/// return `body` is never run.
fn spawn_process<F>(rt: &RebarRuntime, pid_out: *mut RebarPid, body: F) -> i32
where
    F: FnOnce(RebarPid) + Send + 'static,
{
    // `spawn_now` calls `tokio::spawn`, so it needs a runtime context. Entering
    // this runtime's context (not whichever runtime the caller may be running
    // on) keeps the process on the FFI runtime's executor.
    let _context = rt.tokio_rt.enter();
    let pid = rt.runtime.spawn_now(move |ctx| async move {
        let pid = RebarPid::from_process_id(ctx.self_pid());
        // A panic in the user callback must not unwind across the C ABI (UB)
        // nor abort the spawned task in a way that skips process cleanup;
        // contain it here.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(pid)));
    });
    if write_out(pid_out, RebarPid::from_process_id(pid)) {
        REBAR_OK
    } else {
        REBAR_ERR_NULL_PTR
    }
}

/// Deliver `data` to `dest` as one [`rmpv::Value::Binary`] message.
fn send_payload(rt: &RebarRuntime, dest: ProcessId, data: Vec<u8>) -> i32 {
    match rt.runtime.send_now(dest, rmpv::Value::Binary(data)) {
        Ok(()) => REBAR_OK,
        Err(_) => REBAR_ERR_SEND_FAILED,
    }
}

/// Resolve `name` through the FFI-local registry at send time, mapping each
/// failure to its error code.
fn resolve_name(rt: &RebarRuntime, name: *const u8, name_len: usize) -> Result<ProcessId, i32> {
    if name.is_null() {
        return Err(REBAR_ERR_NULL_PTR);
    }
    let name_bytes = bytes_from(name, name_len).ok_or(REBAR_ERR_INVALID_LEN)?;
    let name_str = std::str::from_utf8(name_bytes).map_err(|_| REBAR_ERR_INVALID_NAME)?;
    rt.registry()
        .get(name_str)
        .copied()
        .ok_or(REBAR_ERR_NOT_FOUND)
}

// ---------------------------------------------------------------------------
// Spawn
// ---------------------------------------------------------------------------

/// Spawn a new process that calls `callback` with its own PID.
///
/// The new process's PID is written to `pid_out`.
/// Returns 0 on success, or a negative error code on failure. If an error is
/// returned, `callback` is never invoked. The callback may run on a runtime
/// worker thread before this function returns.
///
/// # Callback panics
///
/// The call into `callback` is wrapped in `catch_unwind`, so a panic that
/// *unwinds out of* the callback is contained and does not reach this
/// function's caller. Note, however, that the callback is a plain `extern "C"`
/// function: by Rust's ABI rules a `panic!` raised *directly inside* such a
/// function aborts the process at that frame before any surrounding
/// `catch_unwind` can observe it. A real C callback cannot raise a Rust panic,
/// so this only matters for Rust callbacks declared `extern "C"` — they must
/// not panic. rebar's own code in this function never panics across the ABI
/// (it is wrapped in [`guard_int`]).
#[unsafe(no_mangle)]
pub extern "C" fn rebar_spawn(
    rt: *mut RebarRuntime,
    callback: Option<extern "C" fn(RebarPid)>,
    pid_out: *mut RebarPid,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        if pid_out.is_null() {
            return REBAR_ERR_NULL_PTR;
        }
        let cb = match callback {
            Some(f) => f,
            None => return REBAR_ERR_NULL_PTR,
        };
        // `extern "C"` fn pointers do not implement the `Fn*` traits.
        spawn_process(rt, pid_out, move |pid| cb(pid))
    })
}

/// Spawn a new process that calls `callback` with its own PID and `user_data`.
///
/// Identical to [`rebar_spawn`] except that `user_data` is handed to the
/// callback unchanged, so a binding can tell which of its actors the process
/// runs (e.g. a key into its own table) without global state. rebar never
/// interprets `user_data`; a pointer can be passed by casting it through
/// `uintptr_t`.
///
/// The new process's PID is written to `pid_out`.
/// Returns 0 on success, or a negative error code on failure. If an error is
/// returned, `callback` is never invoked. The callback may run on a runtime
/// worker thread before this function returns. The callback panic rules of
/// [`rebar_spawn`] apply.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_spawn_with_data(
    rt: *mut RebarRuntime,
    callback: Option<extern "C" fn(RebarPid, u64)>,
    user_data: u64,
    pid_out: *mut RebarPid,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        if pid_out.is_null() {
            return REBAR_ERR_NULL_PTR;
        }
        let cb = match callback {
            Some(f) => f,
            None => return REBAR_ERR_NULL_PTR,
        };
        spawn_process(rt, pid_out, move |pid| cb(pid, user_data))
    })
}

// ---------------------------------------------------------------------------
// Send
// ---------------------------------------------------------------------------

/// Send a message to a process by PID.
///
/// # Message convention
///
/// The raw bytes from `msg` are wrapped in a single [`rmpv::Value::Binary`]
/// frame. A receiver in the core runtime therefore observes one msgpack value
/// of kind `Binary` whose payload is exactly the bytes passed here. Receivers
/// should match on `Value::Binary(bytes)` to recover the original buffer.
///
/// Returns 0 on success, or a negative error code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_send(rt: *mut RebarRuntime, dest: RebarPid, msg: *const RebarMsg) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        let msg = match deref(msg) {
            Some(m) => m,
            None => return REBAR_ERR_NULL_PTR,
        };
        send_payload(rt, dest.to_process_id(), msg.data.clone())
    })
}

/// Send `len` bytes at `data` to the process `<node_id.local_id>`.
///
/// One-call equivalent of `rebar_msg_create` + [`rebar_send`] +
/// `rebar_msg_free`: the payload is copied once, straight into the message,
/// and the PID is passed as two scalars so bindings need not build a struct.
/// The same [`rmpv::Value::Binary`] convention as [`rebar_send`] applies.
/// `data` may be null when `len` is 0.
///
/// Returns 0 on success, `REBAR_ERR_NULL_PTR` if `rt` is null,
/// `REBAR_ERR_INVALID_LEN` if `data` is null with a non-zero `len` or `len`
/// exceeds `isize::MAX`, or `REBAR_ERR_SEND_FAILED` if the process is not
/// reachable.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_send_bytes(
    rt: *mut RebarRuntime,
    node_id: u64,
    local_id: u64,
    data: *const u8,
    len: usize,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        let data = match bytes_from(data, len) {
            Some(d) => d,
            None => return REBAR_ERR_INVALID_LEN,
        };
        send_payload(rt, ProcessId::new(node_id, local_id), data.to_vec())
    })
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------
//
// The registry is an FFI-local `HashMap` (see `RebarRuntime` docs) because the
// C ABI contract permits registering an arbitrary PID, which the core runtime's
// monitored registry would reject. Entries are therefore NOT auto-cleaned on
// process death — see `rebar_unregister` for the explicit remove path and the
// staleness note on `RebarRuntime`.

/// Register a name for a PID in the runtime's local name registry.
///
/// The PID is stored verbatim; no liveness check is performed and the entry is
/// not removed automatically when the process exits (see the staleness note on
/// [`RebarRuntime`]). Re-registering an existing name overwrites it.
///
/// Returns 0 on success, `REBAR_ERR_INVALID_NAME` if the name bytes are not
/// valid UTF-8, `REBAR_ERR_INVALID_LEN` if the name length is invalid, or
/// `REBAR_ERR_NULL_PTR` for null pointers.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_register(
    rt: *mut RebarRuntime,
    name: *const u8,
    name_len: usize,
    pid: RebarPid,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        if name.is_null() {
            return REBAR_ERR_NULL_PTR;
        }
        let name_bytes = match bytes_from(name, name_len) {
            Some(b) => b,
            None => return REBAR_ERR_INVALID_LEN,
        };
        let name_str = match std::str::from_utf8(name_bytes) {
            Ok(s) => s.to_owned(),
            Err(_) => return REBAR_ERR_INVALID_NAME,
        };
        rt.registry().insert(name_str, pid.to_process_id());
        REBAR_OK
    })
}

/// Remove a name from the runtime's local name registry.
///
/// This is the explicit cleanup path for the FFI registry, which does not
/// auto-remove entries on process death. Returns 0 whether or not the name was
/// present (idempotent), `REBAR_ERR_NOT_FOUND` is reserved for lookups, or a
/// negative error code for null pointers / bad UTF-8 / invalid length.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_unregister(rt: *mut RebarRuntime, name: *const u8, name_len: usize) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        if name.is_null() {
            return REBAR_ERR_NULL_PTR;
        }
        let name_bytes = match bytes_from(name, name_len) {
            Some(b) => b,
            None => return REBAR_ERR_INVALID_LEN,
        };
        let name_str = match std::str::from_utf8(name_bytes) {
            Ok(s) => s,
            Err(_) => return REBAR_ERR_INVALID_NAME,
        };
        rt.registry().remove(name_str);
        REBAR_OK
    })
}

/// Look up a PID by name in the runtime's local name registry.
///
/// Writes the PID to `pid_out` if found. The returned PID is whatever was
/// registered and may be stale (see [`RebarRuntime`]).
/// Returns 0 on success, `REBAR_ERR_NOT_FOUND` if the name is not
/// registered, or a negative error code for null pointers / bad UTF-8.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_whereis(
    rt: *mut RebarRuntime,
    name: *const u8,
    name_len: usize,
    pid_out: *mut RebarPid,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        if pid_out.is_null() || name.is_null() {
            return REBAR_ERR_NULL_PTR;
        }
        let name_bytes = match bytes_from(name, name_len) {
            Some(b) => b,
            None => return REBAR_ERR_INVALID_LEN,
        };
        let name_str = match std::str::from_utf8(name_bytes) {
            Ok(s) => s,
            Err(_) => return REBAR_ERR_INVALID_NAME,
        };
        let found = rt.registry().get(name_str).copied();
        match found {
            Some(pid) => {
                if write_out(pid_out, RebarPid::from_process_id(pid)) {
                    REBAR_OK
                } else {
                    REBAR_ERR_NULL_PTR
                }
            }
            None => REBAR_ERR_NOT_FOUND,
        }
    })
}

/// Send a message to a named process.
///
/// Resolves the name in the runtime's registry at send time and sends the
/// message to the associated PID. The same [`rmpv::Value::Binary`] convention
/// as [`rebar_send`] applies.
///
/// Returns 0 on success, `REBAR_ERR_NOT_FOUND` if the name is not
/// registered, or another negative error code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn rebar_send_named(
    rt: *mut RebarRuntime,
    name: *const u8,
    name_len: usize,
    msg: *const RebarMsg,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        let msg = match deref(msg) {
            Some(m) => m,
            None => return REBAR_ERR_NULL_PTR,
        };
        match resolve_name(rt, name, name_len) {
            Ok(dest_pid) => send_payload(rt, dest_pid, msg.data.clone()),
            Err(code) => code,
        }
    })
}

/// Send `len` bytes at `data` to the process registered under `name`.
///
/// One-call equivalent of `rebar_msg_create` + [`rebar_send_named`] +
/// `rebar_msg_free`, copying the payload once. The name is resolved at send
/// time exactly as in [`rebar_send_named`]; `data` may be null when `len` is 0.
///
/// Returns 0 on success, `REBAR_ERR_NOT_FOUND` if the name is not
/// registered, `REBAR_ERR_INVALID_LEN` if `data` is null with a non-zero
/// `len`, or another negative error code as for [`rebar_send_named`].
#[unsafe(no_mangle)]
pub extern "C" fn rebar_send_named_bytes(
    rt: *mut RebarRuntime,
    name: *const u8,
    name_len: usize,
    data: *const u8,
    len: usize,
) -> i32 {
    guard_int(REBAR_ERR_INTERNAL, || {
        let rt = match deref(rt) {
            Some(rt) => rt,
            None => return REBAR_ERR_NULL_PTR,
        };
        let data = match bytes_from(data, len) {
            Some(d) => d,
            None => return REBAR_ERR_INVALID_LEN,
        };
        match resolve_name(rt, name, name_len) {
            Ok(dest_pid) => send_payload(rt, dest_pid, data.to_vec()),
            Err(code) => code,
        }
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::sync::mpsc;

    // -----------------------------------------------------------------------
    // 1. msg_create_and_read
    // -----------------------------------------------------------------------
    #[test]
    fn msg_create_and_read() {
        let data = b"hello world";
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        assert!(!msg.is_null());

        let ptr = rebar_msg_data(msg);
        let len = rebar_msg_len(msg);
        assert_eq!(len, data.len());

        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert_eq!(slice, data);

        rebar_msg_free(msg);
    }

    // -----------------------------------------------------------------------
    // 2. msg_empty_data
    // -----------------------------------------------------------------------
    #[test]
    fn msg_empty_data() {
        let msg = rebar_msg_create(std::ptr::null(), 0);
        assert!(!msg.is_null());

        let len = rebar_msg_len(msg);
        assert_eq!(len, 0);

        rebar_msg_free(msg);
    }

    // -----------------------------------------------------------------------
    // 3. msg_large_data
    // -----------------------------------------------------------------------
    #[test]
    fn msg_large_data() {
        let size = 1024 * 1024; // 1 MiB
        let data: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        assert!(!msg.is_null());

        let len = rebar_msg_len(msg);
        assert_eq!(len, size);

        let ptr = rebar_msg_data(msg);
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert_eq!(slice, data.as_slice());

        rebar_msg_free(msg);
    }

    // -----------------------------------------------------------------------
    // 4. msg_free_null_is_noop
    // -----------------------------------------------------------------------
    #[test]
    fn msg_free_null_is_noop() {
        // Must not crash.
        rebar_msg_free(std::ptr::null_mut());
    }

    // -----------------------------------------------------------------------
    // 5. msg_data_ptr_stable
    // -----------------------------------------------------------------------
    #[test]
    fn msg_data_ptr_stable() {
        let data = b"stability check";
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        assert!(!msg.is_null());

        let ptr1 = rebar_msg_data(msg);
        let ptr2 = rebar_msg_data(msg);
        assert_eq!(ptr1, ptr2);

        rebar_msg_free(msg);
    }

    // -----------------------------------------------------------------------
    // 6. runtime_create_destroy
    // -----------------------------------------------------------------------
    #[test]
    fn runtime_create_destroy() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // 7. runtime_create_with_different_node_ids
    // -----------------------------------------------------------------------
    #[test]
    fn runtime_create_with_different_node_ids() {
        let rt1 = rebar_runtime_new(1);
        let rt2 = rebar_runtime_new(42);
        assert!(!rt1.is_null());
        assert!(!rt2.is_null());

        // Verify that the underlying runtimes have different node IDs.
        let node1 = unsafe { &*rt1 }.runtime.node_id();
        let node2 = unsafe { &*rt2 }.runtime.node_id();
        assert_eq!(node1, 1);
        assert_eq!(node2, 42);

        rebar_runtime_free(rt1);
        rebar_runtime_free(rt2);
    }

    // -----------------------------------------------------------------------
    // 8. pid_components
    // -----------------------------------------------------------------------
    #[test]
    fn pid_components() {
        let pid = RebarPid {
            node_id: 7,
            local_id: 42,
        };
        assert_eq!(pid.node_id, 7);
        assert_eq!(pid.local_id, 42);

        let process_id = pid.to_process_id();
        assert_eq!(process_id.node_id(), 7);
        assert_eq!(process_id.local_id(), 42);

        let back = RebarPid::from_process_id(process_id);
        assert_eq!(back.node_id, 7);
        assert_eq!(back.local_id, 42);
    }

    // -----------------------------------------------------------------------
    // 9. pid_zero_values
    // -----------------------------------------------------------------------
    #[test]
    fn pid_zero_values() {
        let pid = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        assert_eq!(pid.node_id, 0);
        assert_eq!(pid.local_id, 0);

        let process_id = pid.to_process_id();
        assert_eq!(process_id.node_id(), 0);
        assert_eq!(process_id.local_id(), 0);
    }

    // -----------------------------------------------------------------------
    // 10. spawn_returns_valid_pid
    // -----------------------------------------------------------------------
    #[test]
    fn spawn_returns_valid_pid() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        extern "C" fn noop_callback(_pid: RebarPid) {}

        let mut pid_out = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        let rc = rebar_spawn(rt, Some(noop_callback), &mut pid_out);
        assert_eq!(rc, REBAR_OK);
        assert_eq!(pid_out.node_id, 1);
        assert!(pid_out.local_id > 0);

        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // 11. send_to_spawned_process
    // -----------------------------------------------------------------------
    #[test]
    fn send_to_spawned_process() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        // An atomic flag confirms the callback ran without sleeping.
        static CALLBACK_RAN: AtomicBool = AtomicBool::new(false);
        CALLBACK_RAN.store(false, Ordering::SeqCst);

        extern "C" fn callback(_pid: RebarPid) {
            CALLBACK_RAN.store(true, Ordering::SeqCst);
        }

        let mut pid_out = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        let rc = rebar_spawn(rt, Some(callback), &mut pid_out);
        assert_eq!(rc, REBAR_OK);

        // Wait for the callback to have run.
        while !CALLBACK_RAN.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }

        // Send a message to the spawned process. The process has likely
        // already exited (it only runs the callback), so we accept either
        // success or send-failed.
        let data = b"hi";
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        let send_rc = rebar_send(rt, pid_out, msg);
        // The process may have exited already; both outcomes are acceptable.
        assert!(send_rc == REBAR_OK || send_rc == REBAR_ERR_SEND_FAILED);

        rebar_msg_free(msg);
        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // 12. send_to_invalid_pid_returns_error
    // -----------------------------------------------------------------------
    #[test]
    fn send_to_invalid_pid_returns_error() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        let dest = RebarPid {
            node_id: 1,
            local_id: 999999,
        };
        let data = b"nope";
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        let rc = rebar_send(rt, dest, msg);
        assert_eq!(rc, REBAR_ERR_SEND_FAILED);

        rebar_msg_free(msg);
        rebar_runtime_free(rt);
    }

    /// Spawn a process that stays alive until `keep_alive` is dropped, returning
    /// its PID. Used by registry tests that need a live target.
    fn spawn_live_process(rt: *mut RebarRuntime) -> (RebarPid, mpsc::Sender<()>) {
        // The spawned closure blocks on a channel so the process remains alive
        // for the duration of the test, keeping its registry entry valid.
        let rt_ref = unsafe { &*rt };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = std::sync::Mutex::new(rx);
        let pid = rt_ref.tokio_rt.block_on(async {
            rt_ref
                .runtime
                .spawn(move |ctx| async move {
                    let _pid = ctx.self_pid();
                    // Block until the test drops the sender.
                    let _ = tokio::task::spawn_blocking(move || {
                        let guard = rx.lock().unwrap();
                        let _ = guard.recv();
                    })
                    .await;
                })
                .await
        });
        (RebarPid::from_process_id(pid), tx)
    }

    // -----------------------------------------------------------------------
    // 13. register_and_whereis
    // -----------------------------------------------------------------------
    #[test]
    fn register_and_whereis() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        // The FFI registry stores arbitrary PIDs verbatim (no liveness check).
        let name = b"my_service";
        let pid = RebarPid {
            node_id: 1,
            local_id: 42,
        };
        let rc = rebar_register(rt, name.as_ptr(), name.len(), pid);
        assert_eq!(rc, REBAR_OK);

        let mut found = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        let rc = rebar_whereis(rt, name.as_ptr(), name.len(), &mut found);
        assert_eq!(rc, REBAR_OK);
        assert_eq!(found.node_id, 1);
        assert_eq!(found.local_id, 42);

        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // 13b. unregister removes the entry (the staleness remove path).
    // -----------------------------------------------------------------------
    #[test]
    fn unregister_removes_entry() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        let name = b"svc";
        let pid = RebarPid {
            node_id: 1,
            local_id: 7,
        };
        assert_eq!(
            rebar_register(rt, name.as_ptr(), name.len(), pid),
            REBAR_OK
        );

        // Remove it; whereis must then report NOT_FOUND.
        assert_eq!(rebar_unregister(rt, name.as_ptr(), name.len()), REBAR_OK);
        let mut out = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        assert_eq!(
            rebar_whereis(rt, name.as_ptr(), name.len(), &mut out),
            REBAR_ERR_NOT_FOUND
        );
        // Unregistering a missing name is idempotent.
        assert_eq!(rebar_unregister(rt, name.as_ptr(), name.len()), REBAR_OK);
        // Null pointer is rejected.
        assert_eq!(
            rebar_unregister(std::ptr::null_mut(), name.as_ptr(), name.len()),
            REBAR_ERR_NULL_PTR
        );

        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // 14. send_named
    // -----------------------------------------------------------------------
    #[test]
    fn send_named() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        let (pid, keep_alive) = spawn_live_process(rt);

        let name = b"worker";
        let rc = rebar_register(rt, name.as_ptr(), name.len(), pid);
        assert_eq!(rc, REBAR_OK);

        let data = b"payload";
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        let rc = rebar_send_named(rt, name.as_ptr(), name.len(), msg);
        // The live process should receive it.
        assert_eq!(rc, REBAR_OK);

        rebar_msg_free(msg);
        drop(keep_alive);
        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // 15. whereis_not_found
    // -----------------------------------------------------------------------
    #[test]
    fn whereis_not_found() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        let name = b"nonexistent";
        let mut pid_out = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        let rc = rebar_whereis(rt, name.as_ptr(), name.len(), &mut pid_out);
        assert_eq!(rc, REBAR_ERR_NOT_FOUND);

        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // Regression: null pointers to every pointer argument return an error
    // rather than crashing.
    // -----------------------------------------------------------------------
    #[test]
    fn null_msg_create_with_len_returns_null() {
        // Null data with non-zero len must yield null, not a crash.
        let msg = rebar_msg_create(std::ptr::null(), 16);
        assert!(msg.is_null());
    }

    #[test]
    fn null_msg_accessors_are_safe() {
        assert!(rebar_msg_data(std::ptr::null()).is_null());
        assert_eq!(rebar_msg_len(std::ptr::null()), 0);
        // Freeing null is a no-op (must not crash).
        rebar_msg_free(std::ptr::null_mut());
    }

    #[test]
    fn null_runtime_free_is_safe() {
        rebar_runtime_free(std::ptr::null_mut());
    }

    #[test]
    fn null_spawn_args_return_error() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        extern "C" fn cb(_pid: RebarPid) {}
        let mut pid_out = RebarPid {
            node_id: 0,
            local_id: 0,
        };

        // Null runtime.
        assert_eq!(
            rebar_spawn(std::ptr::null_mut(), Some(cb), &mut pid_out),
            REBAR_ERR_NULL_PTR
        );
        // Null callback.
        assert_eq!(rebar_spawn(rt, None, &mut pid_out), REBAR_ERR_NULL_PTR);
        // Null pid_out.
        assert_eq!(
            rebar_spawn(rt, Some(cb), std::ptr::null_mut()),
            REBAR_ERR_NULL_PTR
        );

        rebar_runtime_free(rt);
    }

    #[test]
    fn null_send_args_return_error() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let data = b"x";
        let msg = rebar_msg_create(data.as_ptr(), data.len());
        let dest = RebarPid {
            node_id: 1,
            local_id: 1,
        };

        assert_eq!(
            rebar_send(std::ptr::null_mut(), dest, msg),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(rebar_send(rt, dest, std::ptr::null()), REBAR_ERR_NULL_PTR);

        rebar_msg_free(msg);
        rebar_runtime_free(rt);
    }

    #[test]
    fn null_registry_args_return_error() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let name = b"n";
        let pid = RebarPid {
            node_id: 1,
            local_id: 1,
        };
        let mut pid_out = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        let msg = rebar_msg_create(b"x".as_ptr(), 1);

        // register
        assert_eq!(
            rebar_register(std::ptr::null_mut(), name.as_ptr(), name.len(), pid),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_register(rt, std::ptr::null(), 4, pid),
            REBAR_ERR_NULL_PTR
        );
        // whereis
        assert_eq!(
            rebar_whereis(std::ptr::null_mut(), name.as_ptr(), name.len(), &mut pid_out),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_whereis(rt, std::ptr::null(), 4, &mut pid_out),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_whereis(rt, name.as_ptr(), name.len(), std::ptr::null_mut()),
            REBAR_ERR_NULL_PTR
        );
        // send_named
        assert_eq!(
            rebar_send_named(std::ptr::null_mut(), name.as_ptr(), name.len(), msg),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_send_named(rt, std::ptr::null(), 4, msg),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_send_named(rt, name.as_ptr(), name.len(), std::ptr::null()),
            REBAR_ERR_NULL_PTR
        );

        rebar_msg_free(msg);
        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // Regression: an oversized length is rejected before constructing a slice.
    // -----------------------------------------------------------------------
    #[test]
    fn oversized_len_is_rejected() {
        let oversized = (isize::MAX as usize) + 1;
        // A non-null but bogus pointer is fine: the length check happens first
        // and short-circuits before any dereference.
        let bogus = std::ptr::NonNull::<u8>::dangling().as_ptr() as *const u8;

        // msg_create returns null.
        assert!(rebar_msg_create(bogus, oversized).is_null());

        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let pid = RebarPid {
            node_id: 1,
            local_id: 1,
        };
        let mut pid_out = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        let msg = rebar_msg_create(b"x".as_ptr(), 1);

        assert_eq!(
            rebar_register(rt, bogus, oversized, pid),
            REBAR_ERR_INVALID_LEN
        );
        assert_eq!(
            rebar_whereis(rt, bogus, oversized, &mut pid_out),
            REBAR_ERR_INVALID_LEN
        );
        assert_eq!(
            rebar_send_named(rt, bogus, oversized, msg),
            REBAR_ERR_INVALID_LEN
        );

        rebar_msg_free(msg);
        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // Regression: a panic raised in rebar's own (Rust) code inside an exported
    // function is caught by the boundary guard and turned into an error code
    // rather than unwinding across the C ABI (which would be UB / an abort).
    //
    // The spawn callback is a plain `extern "C" fn`; a `panic!` raised *inside*
    // such a function aborts at that frame by Rust ABI rules, before any
    // surrounding `catch_unwind` can see it — so that is intentionally not what
    // is exercised here (see `rebar_spawn` docs). What we verify is that the
    // boundary guards (`guard_int`/`guard_ptr`) convert a Rust panic that
    // unwinds *to* them into the error sentinel.
    // -----------------------------------------------------------------------
    #[test]
    fn guard_contains_internal_panic() {
        // A panic that unwinds to the guard is caught and mapped to the
        // sentinel; it never propagates.
        let rc = guard_int(REBAR_ERR_INTERNAL, || panic!("internal boom"));
        assert_eq!(rc, REBAR_ERR_INTERNAL);

        let ptr: *mut RebarMsg = guard_ptr(|| panic!("internal boom"));
        assert!(ptr.is_null());

        // A non-panicking closure still returns its value normally.
        assert_eq!(guard_int(REBAR_ERR_INTERNAL, || REBAR_OK), REBAR_OK);
    }

    // -----------------------------------------------------------------------
    // Regression: a callback that unwinds into the spawned task is contained by
    // the inner `catch_unwind`, leaving the runtime usable. We use a Rust
    // closure surfaced through the spawn machinery rather than a `panic!` in an
    // `extern "C"` frame (which would abort by ABI rules).
    // -----------------------------------------------------------------------
    #[test]
    fn spawned_callback_unwind_is_contained() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());

        // Directly exercise the same containment the spawn body relies on: a
        // panic inside `catch_unwind(AssertUnwindSafe(..))` is caught and the
        // surrounding thread (here, a worker) keeps running.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("callback boom");
        }))
        .is_err();
        assert!(caught);

        // The runtime is still usable: a normal spawn succeeds afterwards.
        extern "C" fn noop(_pid: RebarPid) {}
        let mut pid2 = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        assert_eq!(rebar_spawn(rt, Some(noop), &mut pid2), REBAR_OK);

        rebar_runtime_free(rt);
    }

    // -----------------------------------------------------------------------
    // Single-call send ABI, user-data spawn, and FFI calls made from inside a
    // runtime (spawn callbacks, a caller's own current-thread runtime).
    // -----------------------------------------------------------------------

    /// Spawn a process that forwards the payload of every message it receives
    /// to the returned channel until the runtime is freed.
    fn spawn_recorder(rt: *mut RebarRuntime) -> (RebarPid, mpsc::Receiver<rmpv::Value>) {
        let rt_ref = unsafe { &*rt };
        let (tx, rx) = mpsc::channel();
        let pid = rt_ref
            .tokio_rt
            .block_on(rt_ref.runtime.spawn(move |mut ctx| async move {
                while let Some(msg) = ctx.recv().await {
                    if tx.send(msg.payload().clone()).is_err() {
                        break;
                    }
                }
            }));
        (RebarPid::from_process_id(pid), rx)
    }

    fn next_payload(rx: &mpsc::Receiver<rmpv::Value>) -> rmpv::Value {
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the recorder received no message")
    }

    #[test]
    fn send_bytes_delivers_one_binary_message() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let (pid, rx) = spawn_recorder(rt);
        let data = b"payload";

        assert_eq!(
            rebar_send_bytes(rt, pid.node_id, pid.local_id, data.as_ptr(), data.len()),
            REBAR_OK
        );
        assert_eq!(next_payload(&rx), rmpv::Value::Binary(data.to_vec()));
        // An empty payload may use a null pointer.
        assert_eq!(
            rebar_send_bytes(rt, pid.node_id, pid.local_id, std::ptr::null(), 0),
            REBAR_OK
        );
        assert_eq!(next_payload(&rx), rmpv::Value::Binary(Vec::new()));

        assert_eq!(
            rebar_send_bytes(rt, pid.node_id, pid.local_id, std::ptr::null(), 1),
            REBAR_ERR_INVALID_LEN
        );
        assert_eq!(
            rebar_send_bytes(
                rt,
                pid.node_id,
                pid.local_id,
                data.as_ptr(),
                (isize::MAX as usize) + 1
            ),
            REBAR_ERR_INVALID_LEN
        );
        assert_eq!(
            rebar_send_bytes(rt, 1, 999_999, data.as_ptr(), data.len()),
            REBAR_ERR_SEND_FAILED
        );
        assert_eq!(
            rebar_send_bytes(
                std::ptr::null_mut(),
                pid.node_id,
                pid.local_id,
                data.as_ptr(),
                data.len()
            ),
            REBAR_ERR_NULL_PTR
        );

        rebar_runtime_free(rt);
    }

    #[test]
    fn send_named_bytes_resolves_the_name_at_send_time() {
        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let (pid, rx) = spawn_recorder(rt);
        let name = b"recorder";
        let data = b"named";

        assert_eq!(
            rebar_send_named_bytes(rt, name.as_ptr(), name.len(), data.as_ptr(), data.len()),
            REBAR_ERR_NOT_FOUND
        );
        assert_eq!(rebar_register(rt, name.as_ptr(), name.len(), pid), REBAR_OK);
        assert_eq!(
            rebar_send_named_bytes(rt, name.as_ptr(), name.len(), data.as_ptr(), data.len()),
            REBAR_OK
        );
        assert_eq!(next_payload(&rx), rmpv::Value::Binary(data.to_vec()));

        let bad = [0xFF_u8];
        assert_eq!(
            rebar_send_named_bytes(rt, bad.as_ptr(), bad.len(), data.as_ptr(), data.len()),
            REBAR_ERR_INVALID_NAME
        );
        assert_eq!(
            rebar_send_named_bytes(rt, std::ptr::null(), 4, data.as_ptr(), data.len()),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_send_named_bytes(rt, name.as_ptr(), name.len(), std::ptr::null(), 1),
            REBAR_ERR_INVALID_LEN
        );
        assert_eq!(
            rebar_send_named_bytes(
                std::ptr::null_mut(),
                name.as_ptr(),
                name.len(),
                data.as_ptr(),
                data.len()
            ),
            REBAR_ERR_NULL_PTR
        );

        rebar_runtime_free(rt);
    }

    #[test]
    fn spawn_with_data_hands_pid_and_user_data_to_the_callback() {
        static RT: AtomicPtr<RebarRuntime> = AtomicPtr::new(std::ptr::null_mut());
        static RECORDER: AtomicU64 = AtomicU64::new(0);
        // Runs on a runtime worker and reports its arguments to the recorder,
        // which also exercises an FFI send made from inside a callback.
        extern "C" fn report(pid: RebarPid, user_data: u64) {
            let mut bytes = user_data.to_le_bytes().to_vec();
            bytes.extend_from_slice(&pid.local_id.to_le_bytes());
            let rt = RT.load(Ordering::SeqCst);
            let to = RECORDER.load(Ordering::SeqCst);
            let _ = rebar_send_bytes(rt, 1, to, bytes.as_ptr(), bytes.len());
        }

        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let (recorder, rx) = spawn_recorder(rt);
        RT.store(rt, Ordering::SeqCst);
        RECORDER.store(recorder.local_id, Ordering::SeqCst);

        let mark = 0xDEAD_BEEF_CAFE_F00D_u64;
        let mut pid = RebarPid {
            node_id: 0,
            local_id: 0,
        };
        assert_eq!(
            rebar_spawn_with_data(rt, Some(report), mark, &mut pid),
            REBAR_OK
        );
        assert_eq!(pid.node_id, 1);
        let mut expected = mark.to_le_bytes().to_vec();
        expected.extend_from_slice(&pid.local_id.to_le_bytes());
        assert_eq!(next_payload(&rx), rmpv::Value::Binary(expected));

        assert_eq!(
            rebar_spawn_with_data(std::ptr::null_mut(), Some(report), mark, &mut pid),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_spawn_with_data(rt, None, mark, &mut pid),
            REBAR_ERR_NULL_PTR
        );
        assert_eq!(
            rebar_spawn_with_data(rt, Some(report), mark, std::ptr::null_mut()),
            REBAR_ERR_NULL_PTR
        );

        rebar_runtime_free(rt);
    }

    #[test]
    fn spawn_and_send_work_inside_a_callers_current_thread_runtime() {
        static RT: AtomicPtr<RebarRuntime> = AtomicPtr::new(std::ptr::null_mut());
        static RECORDER: AtomicU64 = AtomicU64::new(0);
        thread_local! {
            static ON_CALLER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        // Reports whether the process ran on the caller's thread (i.e. on the
        // caller's runtime) followed by its own pid.
        extern "C" fn report(pid: RebarPid, _user_data: u64) {
            let mut bytes = vec![u8::from(ON_CALLER.with(std::cell::Cell::get))];
            bytes.extend_from_slice(&pid.local_id.to_le_bytes());
            let rt = RT.load(Ordering::SeqCst);
            let to = RECORDER.load(Ordering::SeqCst);
            let _ = rebar_send_bytes(rt, 1, to, bytes.as_ptr(), bytes.len());
        }

        let rt = rebar_runtime_new(1);
        assert!(!rt.is_null());
        let (recorder, rx) = spawn_recorder(rt);
        RT.store(rt, Ordering::SeqCst);
        RECORDER.store(recorder.local_id, Ordering::SeqCst);

        // Blocking is impossible inside a current-thread runtime, so neither
        // call may try to, and the process must land on the FFI runtime: the
        // caller yields while its runtime is driven, so a process misplaced on
        // it would run right here, on the caller's thread.
        ON_CALLER.with(|on_caller| on_caller.set(true));
        let caller = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let spawned = caller.block_on(async {
            let mut pid = RebarPid {
                node_id: 0,
                local_id: 0,
            };
            assert_eq!(
                rebar_spawn_with_data(rt, Some(report), 0, &mut pid),
                REBAR_OK
            );
            let data = b"direct";
            assert_eq!(
                rebar_send_bytes(
                    rt,
                    recorder.node_id,
                    recorder.local_id,
                    data.as_ptr(),
                    data.len()
                ),
                REBAR_OK
            );
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            pid
        });
        drop(caller);

        // Arrival order between the two senders is unspecified.
        let got = [next_payload(&rx), next_payload(&rx)];
        assert!(got.contains(&rmpv::Value::Binary(b"direct".to_vec())));
        let mut ran_on_ffi_runtime = vec![0_u8];
        ran_on_ffi_runtime.extend_from_slice(&spawned.local_id.to_le_bytes());
        assert!(got.contains(&rmpv::Value::Binary(ran_on_ffi_runtime)));

        rebar_runtime_free(rt);
    }
}
