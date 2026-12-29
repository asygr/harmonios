mod iokit;
mod local_queue;
mod task_vm;
mod thread_rpc;

use super::*;
use std::ffi::c_void;

fn hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2));
    (0..s.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&s[at..at + 2], 16).unwrap())
        .collect()
}

// Validate the actual MIG output with Apple's parser when running on macOS.
// Checking only its tag bytes missed the mandatory root end marker.
#[cfg(target_os = "macos")]
fn assert_native_iokit_property(data: &[u8], number: bool) {
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOCFUnserializeWithSize(
            bytes: *const u8,
            size: usize,
            allocator: *const c_void,
            options: usize,
            error: *mut *const c_void,
        ) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFGetTypeID(value: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFBooleanGetValue(value: *const c_void) -> u8;
        fn CFNumberGetValue(value: *const c_void, kind: isize, output: *mut i64) -> u8;
        fn CFRelease(value: *const c_void);
    }
    unsafe {
        let value = IOCFUnserializeWithSize(
            data.as_ptr(),
            data.len(),
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
        );
        assert!(
            !value.is_null(),
            "IOKit rejected the serialized root property"
        );
        if number {
            assert_eq!(CFGetTypeID(value), CFNumberGetTypeID());
            let mut decoded = 0i64;
            assert_ne!(CFNumberGetValue(value, 4, &mut decoded), 0); // SInt64
            assert_eq!(decoded, 1);
        } else {
            assert_eq!(CFGetTypeID(value), CFBooleanGetTypeID());
            assert_ne!(CFBooleanGetValue(value), 0);
        }
        CFRelease(value);
    }
}

#[cfg(target_os = "macos")]
fn assert_native_iokit_string(data: &[u8], expected: &str) {
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOCFUnserializeWithSize(
            bytes: *const u8,
            size: usize,
            allocator: *const c_void,
            options: usize,
            error: *mut *const c_void,
        ) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFGetTypeID(value: *const c_void) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFStringGetCString(
            value: *const c_void,
            buffer: *mut i8,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(value: *const c_void);
    }
    unsafe {
        let value = IOCFUnserializeWithSize(
            data.as_ptr(),
            data.len(),
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
        );
        assert!(!value.is_null(), "IOKit rejected the serialized string");
        assert_eq!(CFGetTypeID(value), CFStringGetTypeID());
        let mut decoded = [0i8; 16];
        assert_ne!(
            CFStringGetCString(
                value,
                decoded.as_mut_ptr(),
                decoded.len() as isize,
                0x0800_0100, // kCFStringEncodingUTF8
            ),
            0
        );
        assert_eq!(
            std::ffi::CStr::from_ptr(decoded.as_ptr()).to_str().unwrap(),
            expected
        );
        CFRelease(value);
    }
}

unsafe extern "C" fn read(
    context: *const c_void,
    address: u64,
    out: *mut u8,
    size: usize,
) -> u32 {
    let memory = &*(context as *const [u8; 128]);
    let Some(end) = (address as usize).checked_add(size) else {
        return 14;
    };
    let Some(bytes) = memory.get(address as usize..end) else {
        return 14;
    };
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, size);
    0
}
unsafe extern "C" fn write(
    context: *const c_void,
    address: u64,
    data: *const u8,
    size: usize,
) -> u32 {
    let memory = &mut *(context as *mut [u8; 128]);
    let Some(end) = (address as usize).checked_add(size) else {
        return 14;
    };
    let Some(bytes) = memory.get_mut(address as usize..end) else {
        return 14;
    };
    std::ptr::copy_nonoverlapping(data, bytes.as_mut_ptr(), size);
    0
}
unsafe extern "C" fn write_failure(
    _context: *const c_void,
    _address: u64,
    _data: *const u8,
    _size: usize,
) -> u32 {
    14
}
unsafe extern "C" fn read_send_memory(
    context: *const c_void,
    address: u64,
    out: *mut u8,
    size: usize,
) -> u32 {
    let memory = &*(context as *const [u8; 4096]);
    let Some(end) = (address as usize).checked_add(size) else {
        return 14;
    };
    let Some(bytes) = memory.get(address as usize..end) else {
        return 14;
    };
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, size);
    0
}
unsafe extern "C" fn write_send_memory(
    context: *const c_void,
    address: u64,
    data: *const u8,
    size: usize,
) -> u32 {
    let memory = &mut *(context as *mut [u8; 4096]);
    let Some(end) = (address as usize).checked_add(size) else {
        return 14;
    };
    let Some(bytes) = memory.get_mut(address as usize..end) else {
        return 14;
    };
    std::ptr::copy_nonoverlapping(data, bytes.as_mut_ptr(), size);
    0
}
fn request(memory: &mut [u8; 128], local: u32, count: u32) -> TrapFrame {
    memory.fill(0);
    for (i, value) in [0x1513, 40, 0x303, local, 0, 200, 0, 1, 5, count]
        .into_iter()
        .enumerate()
    {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (40 << 32) | 0x1513,
            ((local as u64) << 32) | 0x303,
            200 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    }
}
// The request body is the device-captured MIG3215 request, with only
// namespace-specific names redirected. Reply layout is Apple-MIG checked.
fn extract_once(process: &Process, memory: &mut [u8; 128], receive: u32, local: u32) -> u32 {
    memory.fill(0);
    let captured =
        hex("131500002800000003010000030a0000000000008f0c00000000000001000000130e000015000000");
    memory[..40].copy_from_slice(&captured);
    for (at, value) in [(12, local), (32, receive)] {
        memory[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (40 << 32) | 0x1513,
            (u64::from(local) << 32) | 0x103,
            3215 << 32,
            u64::from(local) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(process, &frame), Some(0));
    assert_eq!(
        (word(memory, 0), word(memory, 4), word(memory, 20)),
        (0x8000_1200, 40, 3315)
    );
    assert_eq!(word(memory, 24), 1);
    assert_eq!(&memory[32..40], &[0, 0, 0, 0, 0, 0, 18, 0]);
    word(memory, 28)
}

