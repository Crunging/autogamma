//! Normalized facts extracted from ETW events: the only input the state model accepts.

use serde::{Deserialize, Serialize};

use crate::{ColorSpace, Format, Hwnd, MonoTime, Pid, SurfaceLuid, SwapChainKey};

/// The parts of a swapchain description that matter for classification and matching.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SwapChainDesc {
    /// Output window of an HWND swapchain; `None` for composition swapchains (Chromium, Electron, UWP).
    pub hwnd: Option<Hwnd>,
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub swap_effect: u32,
    pub flags: u32,
}

impl SwapChainDesc {
    /// A swapchain we only know by pointer (first seen through `SetColorSpace1` or `Present`).
    pub const UNKNOWN: Self =
        Self { hwnd: None, format: Format::UNKNOWN, width: 0, height: 0, swap_effect: 0, flags: 0 };

    /// `DXGI_SWAP_CHAIN_FLAG_FULLSCREEN_VIDEO`, which Chromium and Firefox set on every video swapchain.
    pub const FULLSCREEN_VIDEO: u32 = 0x100;

    /// Created to show video (`DXGI_SWAP_CHAIN_FLAG_FULLSCREEN_VIDEO`).
    #[must_use]
    pub const fn is_video(&self) -> bool {
        self.flags & Self::FULLSCREEN_VIDEO != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Observation {
    /// DXGI `SwapChain` start (`rundown == false`) or `DC_Start` capture-state rundown (`rundown == true`).
    SwapChainCreated {
        key: SwapChainKey,
        desc: SwapChainDesc,
        rundown: bool,
    },
    SwapChainDestroyed {
        key: SwapChainKey,
    },
    /// `IDXGISwapChain3::SetColorSpace1`.
    ColorSpaceSet {
        key: SwapChainKey,
        color_space: ColorSpace,
    },
    /// A successful `ResizeBuffers`. `Format::UNKNOWN` and zero sizes mean "unchanged".
    BuffersResized {
        key: SwapChainKey,
        format: Format,
        width: u32,
        height: u32,
    },
    Presented {
        key: SwapChainKey,
    },
    /// DWM's view of a composition surface: the buffer format and color space it actually composes.
    DwmSurface {
        surface: SurfaceLuid,
        format: Format,
        color_space: ColorSpace,
    },
    /// DWM consumed a windowed flip-model present for `hwnd` from `surface`.
    DwmWindowFlip {
        hwnd: Hwnd,
        surface: SurfaceLuid,
    },
    ProcessStarted {
        pid: Pid,
        parent: Pid,
    },
    ProcessExited {
        pid: Pid,
    },
}

/// An observation and the (event) time it happened.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Stamped {
    pub time: MonoTime,
    pub observation: Observation,
}

impl Stamped {
    #[must_use]
    pub const fn new(time: MonoTime, observation: Observation) -> Self {
        Self { time, observation }
    }
}
