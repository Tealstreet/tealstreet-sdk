//! C ABI over the engine's native UI section decoder
//! ([`safe_cex_engine::store_frame_json`]), for app bindings such as
//! tealstreet-mobile's JSI module; `include/scxf_native.h` declares it.

#![allow(clippy::missing_safety_doc)]

pub use safe_cex_engine::store_frame_json::{
    FIRST_KIND, FrameError, LAST_KIND, PATCH_INFINITY, PATCH_NAN, PATCH_NEG_INFINITY,
    PATCH_UNDEFINED, SectionResult, Session, Status,
};

#[unsafe(no_mangle)]
pub extern "C" fn scxf_session_new() -> *mut Session {
    Box::into_raw(Box::new(Session::new()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_free(session: *mut Session) {
    if !session.is_null() {
        drop(unsafe { Box::from_raw(session) });
    }
}

/// The number of results, or -1 when the frame is not one `new Frame()` accepts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_decode(
    session: *mut Session,
    frame: *const u8,
    len: usize,
) -> i32 {
    let session = unsafe { &mut *session };
    let frame = if len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(frame, len) }
    };
    match session.decode(frame) {
        // At most eight results: one per native-store kind.
        Ok(results) => results.len() as i32,
        Err(FrameError) => -1,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_results(session: *const Session) -> *const SectionResult {
    unsafe { &*session }.results().as_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_session_arena(session: *const Session) -> *const u8 {
    unsafe { &*session }.arena().as_ptr()
}

/// A buffer the wasm host writes a frame into.
#[unsafe(no_mangle)]
pub extern "C" fn scxf_alloc(len: usize) -> *mut u8 {
    let mut buffer = std::mem::ManuallyDrop::new(Vec::<u8>::with_capacity(len));
    buffer.as_mut_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn scxf_dealloc(buffer: *mut u8, len: usize) {
    if !buffer.is_null() {
        drop(unsafe { Vec::from_raw_parts(buffer, 0, len) });
    }
}
