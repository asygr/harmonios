use std::cell::RefCell;
use std::ffi::{CString, c_char};
use std::ptr;

thread_local! {
    static LAST_ERROR_SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new(Vec::<u8>::new()).unwrap());
}

fn clear_error() {
    LAST_ERROR_SET.with(|flag| flag.set(false));
}

fn set_error(error: impl ToString) {
    let text = error.to_string().replace('\0', " ");
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = CString::new(text).unwrap_or_default();
    });
    LAST_ERROR_SET.with(|flag| flag.set(true));
}

pub(crate) fn protect<T>(fallback: T, operation: impl FnOnce() -> Result<T, String>) -> T {
    clear_error();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            set_error(error);
            fallback
        }
        Err(_) => {
            set_error("metal2vulkan panicked across the Objective-C bridge operation");
            fallback
        }
    }
}

pub(crate) fn owned_handle<T>(value: T) -> u64 {
    Box::into_raw(Box::new(value)) as usize as u64
}

/// Borrow a handle for one protected operation.
///
/// # Safety
/// `handle` must be a live handle of `T` returned by this module and must not
/// be released concurrently. The Objective-C facade provides that lifetime.
pub(crate) unsafe fn handle_ref<'a, T>(handle: u64, kind: &str) -> Result<&'a T, String> {
    if handle == 0 || handle > usize::MAX as u64 {
        return Err(format!("invalid {kind} handle {handle:#x}"));
    }
    // SAFETY: the caller establishes the handle type and lifetime contract.
    Ok(unsafe { &*(handle as usize as *const T) })
}

pub(crate) unsafe fn take_handle<T>(handle: u64) -> Option<Box<T>> {
    if handle == 0 || handle > usize::MAX as u64 {
        return None;
    }
    // SAFETY: handle was created by owned_handle::<T>.
    Some(unsafe { Box::from_raw(handle as usize as *mut T) })
}

pub(crate) unsafe fn copy_c_string_out(text: &str, output: *mut c_char, output_len: usize) -> Result<(), String> {
    unsafe { copy_c_string(text, output, output_len) }
}

/// Mutably borrow an encoder handle for one protected Objective-C call.
///
/// # Safety
/// The caller must provide unique access to a live handle of `T`.
pub(crate) unsafe fn handle_mut<'a, T>(handle: u64, kind: &str) -> Result<&'a mut T, String> {
    if handle == 0 || handle > usize::MAX as u64 {
        return Err(format!("invalid {kind} handle {handle:#x}"));
    }
    // SAFETY: the caller establishes the handle type, lifetime and uniqueness.
    Ok(unsafe { &mut *(handle as usize as *mut T) })
}

/// Release a handle exactly once.
///
/// # Safety
/// `handle` must be zero or a live handle of `T` from this module.
pub(super) unsafe fn release_handle<T>(handle: u64) {
    if handle != 0 {
        // SAFETY: the caller transfers the single owned handle back to Rust.
        drop(unsafe { Box::from_raw(handle as usize as *mut T) });
    }
}

/// Copy a bounded C string without exposing Rust-owned storage to the guest.
///
/// # Safety
/// `output` must address `output_len` writable bytes.
pub(super) unsafe fn copy_c_string(text: &str, output: *mut c_char, output_len: usize) -> Result<(), String> {
    if output.is_null() || output_len == 0 {
        return Err("null or zero-length C string output".into());
    }
    let bytes = text.as_bytes();
    let count = bytes.len().min(output_len - 1);
    // SAFETY: the caller supplies the output range; the NUL fits by construction.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), output.cast::<u8>(), count);
        *output.add(count) = 0;
    }
    Ok(())
}

/// The most recent protected-bridge error on this thread, or an empty string.
/// The pointer remains valid until the next bridge call on the same thread.
#[no_mangle]
pub extern "C" fn hm_metal_objc_last_error() -> *const c_char {
    static EMPTY: &[u8] = b"\0";
    if LAST_ERROR_SET.with(|flag| flag.get()) {
        LAST_ERROR.with(|slot| slot.borrow().as_ptr())
    } else {
        EMPTY.as_ptr().cast()
    }
}
