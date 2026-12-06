//! Test process DNS fence. The fake provider is accessible only through a loopback proxy.
use std::ffi::{c_char, c_int, c_void, CStr};

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const c_void,
    result: *mut *mut c_void,
) -> c_int {
    if !node.is_null() {
        let host = unsafe { CStr::from_ptr(node) }.to_bytes();
        if !matches!(host, b"localhost" | b"127.0.0.1" | b"::1") {
            return -2;
        }
    }
    type Lookup = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_void,
        *mut *mut c_void,
    ) -> c_int;
    let symbol = unsafe { dlsym(-1_isize as *mut c_void, c"getaddrinfo".as_ptr()) };
    let lookup = unsafe { std::mem::transmute::<*mut c_void, Lookup>(symbol) };
    unsafe { lookup(node, service, hints, result) }
}
