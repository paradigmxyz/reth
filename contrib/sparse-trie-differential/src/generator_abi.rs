//! The generator-only ABI; fresh-input revisions cannot replace the executor ABI in Rift.

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GeneratorConfig {
    args: Empty,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FreshRequest {
    args: Empty,
    seed: u64,
}

/// Describes the complete, unchanged version-4 differential input format.
///
/// # Safety
/// `reply` must be a valid synchronous callback that does not unwind or reenter this library.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rift_generator_describe_v1(reply: Reply, context: *mut c_void) -> i32 {
    // SAFETY: The caller supplies the documented callback; the static reply outlives it.
    unsafe {
        send(reply, context, br#"{"abi_version":1,"input_format":"sparse-trie-differential-v4"}"#)
    };
    0
}

/// Creates an independent generator handle; success invokes no callback.
///
/// # Safety
/// `config` is readable for `len` bytes; `reply` is synchronous and must not unwind or reenter.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rift_generator_create_v1(
    config: *const u8,
    len: usize,
    reply: Reply,
    context: *mut c_void,
) -> *mut c_void {
    let mut handle = Workload { poisoned: false, pending: None };
    let (status, bytes) = guarded_call(&mut handle, |_| {
        // SAFETY: The caller supplies the documented readable request buffer.
        let GeneratorConfig { args: Empty {} } =
            serde_json::from_slice(unsafe { request_bytes(config, len)? })?;
        Ok(Vec::new())
    });
    if status == 0 {
        Box::into_raw(Box::new(handle)).cast()
    } else {
        // SAFETY: The callback borrows the reply only until it returns.
        unsafe { send(reply, context, &bytes) };
        ptr::null_mut()
    }
}

/// Produces one deterministic input; it never executes target code.
///
/// # Safety
/// `handle` is live and exclusive; `request` is readable for `len` bytes. The synchronous
/// callback must not unwind, retain pointers or reenter this library.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rift_generator_fresh_input_v1(
    handle: *mut c_void,
    request: *const u8,
    len: usize,
    reply: Reply,
    context: *mut c_void,
) -> i32 {
    if handle.is_null() {
        // SAFETY: The caller supplies the documented callback.
        unsafe { send(reply, context, b"null generator handle") };
        return 1;
    }
    // SAFETY: Creation returns this exact handle type and the caller grants exclusive access.
    let handle = unsafe { &mut *handle.cast::<Workload>() };
    let (status, bytes) = guarded_call(handle, |_| {
        // SAFETY: The caller supplies the documented readable request buffer.
        let FreshRequest { args: Empty {}, seed } =
            serde_json::from_slice(unsafe { request_bytes(request, len)? })?;
        serde_json::to_vec(&json!({"input": generator::generate(seed)?})).map_err(Error::from)
    });
    // SAFETY: The callback borrows the reply only until it returns.
    unsafe { send(reply, context, &bytes) };
    status
}

/// Releases the generator handle exactly once and contains destructor unwinds.
///
/// # Safety
/// `handle` is null or a live, exclusive handle returned by generator creation, not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rift_generator_destroy_v1(handle: *mut c_void) {
    // SAFETY: Both ABIs allocate the same handle type and require identical exclusive ownership.
    unsafe { rift_workload_destroy_v1(handle) };
}
