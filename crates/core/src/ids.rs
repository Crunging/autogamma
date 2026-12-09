use std::fmt;

use serde::{Deserialize, Serialize};

/// A process ID, taken from an ETW event header or payload.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct Pid(pub u32);

/// A window handle value.
///
/// Carried as 64 bits because that is how DXGI and DWM log it; only the low 32 bits are significant
/// on Windows, which makes the value stable across 32- and 64-bit processes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct Hwnd(pub u64);

impl Hwnd {
    /// Normalizes a logged or OS handle value: only the low 32 bits identify a window, and 32-bit
    /// processes log them zero-extended while 64-bit code may see them sign-extended.
    #[must_use]
    pub const fn from_raw(value: u64) -> Self {
        Self(value & 0xFFFF_FFFF)
    }
}

/// The LUID DWM assigns to a composition surface (one per flip-model swapchain buffer set).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct SurfaceLuid(pub u64);

/// A swapchain is identified by its owning process and its `IDXGISwapChain` pointer value.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct SwapChainKey {
    pub pid: Pid,
    pub ptr: u64,
}

impl SwapChainKey {
    #[must_use]
    pub const fn new(pid: u32, ptr: u64) -> Self {
        Self { pid: Pid(pid), ptr }
    }
}

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for Hwnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

impl fmt::Display for SurfaceLuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

impl fmt::Display for SwapChainKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{:#x}", self.pid, self.ptr)
    }
}
