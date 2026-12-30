//! UTF-16 string helper shared by every module that calls a wide (`*W`)
//! Win32 API. Kept as a dependency-free leaf so modules do not need to
//! import `win32` just for this.

/// Encodes a Rust string as a null-terminated UTF-16 buffer, the string
/// format every wide (`*W`) Win32 API used here expects.
pub(crate) fn encode_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reads a null-terminated UTF-16 string back, for tests that check a
/// compile-time `w!` string.
///
/// # Safety
///
/// `value` must point to a null-terminated UTF-16 string.
#[cfg(test)]
pub(crate) unsafe fn decode_wide(value: windows_sys::core::PCWSTR) -> String {
    // SAFETY: the caller guarantees a terminator, and nothing past it is read.
    let units = (0..).map(|i| unsafe { *value.add(i) });
    String::from_utf16_lossy(&units.take_while(|&c| c != 0).collect::<Vec<_>>())
}
