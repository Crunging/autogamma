//! Small Win32 conversions shared by the OS-facing modules.

/// `s` as a NUL-terminated UTF-16 string, or `None` if it is empty or contains a NUL (which
/// would silently truncate it on the way into Win32).
pub(crate) fn to_wide_nul(s: &str) -> Option<Vec<u16>> {
    if s.is_empty() || s.contains('\0') {
        return None;
    }
    Some(s.encode_utf16().chain(Some(0)).collect())
}

/// A fixed-size UTF-16 buffer filled by Win32 (NUL-terminated unless full), as a `String`.
/// Unpaired surrogates become U+FFFD.
pub(crate) fn from_wide_buf(buf: &[u16]) -> String {
    let len = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// `size_of::<T>()` as the `u32` that Win32 `cbSize`/`size` fields take.
pub(crate) const fn size_of_u32<T>() -> u32 {
    const { assert!(size_of::<T>() <= u32::MAX as usize) };
    #[expect(clippy::cast_possible_truncation, reason = "asserted to fit at compile time")]
    let size = size_of::<T>() as u32;
    size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_round_trip() {
        let wide = to_wide_nul(r"\\.\DISPLAY1").unwrap();
        assert_eq!(wide.last(), Some(&0));
        let mut buf = [0_u16; 32];
        buf[..wide.len()].copy_from_slice(&wide);
        assert_eq!(from_wide_buf(&buf), r"\\.\DISPLAY1");
    }

    #[test]
    fn rejects_names_win32_would_truncate() {
        assert_eq!(to_wide_nul(""), None);
        assert_eq!(to_wide_nul("DISPLAY\0 1"), None);
    }

    #[test]
    fn unterminated_buffer_uses_full_length() {
        let full = [u16::from(b'A'); 4];
        assert_eq!(from_wide_buf(&full), "AAAA");
    }

    #[test]
    fn sizes() {
        assert_eq!(size_of_u32::<u64>(), 8);
        assert_eq!(size_of_u32::<[u16; 3]>(), 6);
    }
}
