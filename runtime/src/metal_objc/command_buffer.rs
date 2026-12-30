use super::ffi::{copy_c_string, handle_ref, owned_handle, protect, release_handle};
use metal2vulkan_runtime::{CommandBuffer, CommandBufferStatus, CommandQueue};
use std::ffi::c_char;
use std::time::Duration;

pub(super) fn command_buffer_failure(command_buffer: &CommandBuffer) -> String {
    if let Some(description) = command_buffer.error_description() {
        if !description.is_empty() {
            return description;
        }
    }
    if let Some(refusal) = command_buffer.refusal() {
        return refusal.to_string();
    }
    format!("{:?}", command_buffer.error())
}

/// Clone (retain) a command queue handle.
///
/// # Safety
/// `queue` must be a live command queue handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_clone(queue: u64) -> u64 {
    crate::vgpu_dispatch!(queue_clone(queue));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandQueue>(queue, "command queue")? }.clone(),
        ))
    })
}

/// Release a command queue handle. Zero is accepted.
///
/// # Safety
/// `queue` must be zero or a live queue handle owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_release(queue: u64) {
    crate::vgpu_dispatch!(queue_release(queue));
    protect((), || {
        unsafe { release_handle::<CommandQueue>(queue) };
        Ok(())
    });
}

/// Clone the queue's device into a new owned handle.
///
/// # Safety
/// `queue` must be a live command queue handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_device(queue: u64) -> u64 {
    crate::vgpu_dispatch!(queue_device(queue));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandQueue>(queue, "command queue")? }
                .device()
                .clone(),
        ))
    })
}

/// Create a command buffer. Returns zero on failure.
///
/// # Safety
/// `queue` must be a live command queue handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_command_buffer(queue: u64) -> u64 {
    crate::vgpu_dispatch!(queue_command_buffer(queue));
    protect(0, || {
        let command_buffer = unsafe { handle_ref::<CommandQueue>(queue, "command queue")? }
            .command_buffer()
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(command_buffer))
    })
}

/// Release a command buffer handle. Zero is accepted.
///
/// # Safety
/// `command_buffer` must be zero or a live command buffer owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_clone(command_buffer: u64) -> u64 {
    crate::vgpu_dispatch!(command_buffer_clone(command_buffer));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_release(command_buffer: u64) {
    crate::vgpu_dispatch!(command_buffer_release(command_buffer));
    protect((), || {
        unsafe { release_handle::<CommandBuffer>(command_buffer) };
        Ok(())
    });
}

/// Clone the command buffer's device into a new owned handle.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_device(command_buffer: u64) -> u64 {
    crate::vgpu_dispatch!(command_buffer_device(command_buffer));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
                .device()
                .clone(),
        ))
    })
}

/// Commit real recorded work. Returns zero on success and one on refusal.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_commit(command_buffer: u64) -> i32 {
    crate::vgpu_dispatch!(command_buffer_commit(command_buffer));
    protect(1, || {
        unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
            .commit()
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Wait for completion, requiring `MTLCommandBufferStatusCompleted`.
/// `timeout_ms == 0` selects the runtime's unbounded wait; otherwise the wait
/// is bounded. Returns zero only for successful completion.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_wait(
    command_buffer: u64,
    timeout_ms: u64,
) -> i32 {
    crate::vgpu_dispatch!(command_buffer_wait(command_buffer, timeout_ms));
    protect(1, || {
        let command_buffer =
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        if timeout_ms == 0 {
            command_buffer
                .wait_until_completed()
                .map_err(|e| e.to_string())?;
        } else {
            command_buffer
                .wait_until_completed_for(Duration::from_millis(timeout_ms))
                .map_err(|_| format!("command buffer did not complete within {timeout_ms} ms"))?;
        }
        if command_buffer.status() != CommandBufferStatus::Completed {
            return Err(command_buffer_failure(command_buffer));
        }
        Ok(0)
    })
}

/// Return the real `MTLCommandBufferStatus` ordinal, or -1 for a bad handle.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_status(command_buffer: u64) -> i32 {
    crate::vgpu_dispatch!(command_buffer_status(command_buffer));
    protect(-1, || {
        Ok(
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
                .status()
                .raw() as i32,
        )
    })
}

/// Copy the command buffer's real error description, or an empty string when
/// it has not failed. Returns zero on success and one on bridge failure.
///
/// # Safety
/// `command_buffer` must be live and `output` must address `output_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_error(
    command_buffer: u64,
    output: *mut c_char,
    output_len: usize,
) -> i32 {
    crate::vgpu_dispatch!(command_buffer_error(command_buffer, output, output_len));
    protect(1, || {
        let command_buffer =
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let text = if command_buffer.status() == CommandBufferStatus::Error {
            command_buffer_failure(command_buffer)
        } else {
            String::new()
        };
        unsafe { copy_c_string(&text, output, output_len)? };
        Ok(0)
    })
}

/// Apply Metal's real command-buffer protection state transition.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_set_protection_options(
    command_buffer: u64,
    options: u64,
) -> i32 {
    crate::vgpu_dispatch!(command_buffer_set_protection_options(command_buffer, options));
    protect(1, || {
        unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
            .set_protection_options(options)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}
