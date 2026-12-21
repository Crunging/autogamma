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
    pub flags: u32,
    /// DXGI has Windows' Auto HDR attached to the swapchain (`EffectsEnabledMask` in its events): what the
    /// app presents is converted to HDR behind its back. False where the event does not say, as on a
    /// Windows build whose events end before that field.
    pub auto_hdr: bool,
}

impl SwapChainDesc {
    /// A swapchain we only know by pointer (first seen through `SetColorSpace1` or `Present`).
    pub const UNKNOWN: Self =
        Self { hwnd: None, format: Format::UNKNOWN, width: 0, height: 0, flags: 0, auto_hdr: false };

    /// `DXGI_SWAP_CHAIN_FLAG_FULLSCREEN_VIDEO`, which Chromium and Firefox set on every video swapchain.
    pub const FULLSCREEN_VIDEO: u32 = 0x100;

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
    /// A successful `ResizeBuffers`. `Format::UNKNOWN` and zero sizes mean "unchanged", and so does an
    /// `auto_hdr` of `None`: the event did not say (see [`SwapChainDesc::auto_hdr`]).
    BuffersResized {
        key: SwapChainKey,
        format: Format,
        width: u32,
        height: u32,
        auto_hdr: Option<bool>,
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
    },
    ProcessExited {
        pid: Pid,
    },
}

impl Observation {
    /// The swapchain it is about, if it is about one.
    #[must_use]
    pub const fn swapchain(&self) -> Option<SwapChainKey> {
        match *self {
            Self::SwapChainCreated { key, .. }
            | Self::SwapChainDestroyed { key }
            | Self::ColorSpaceSet { key, .. }
            | Self::BuffersResized { key, .. }
            | Self::Presented { key } => Some(key),
            _ => None,
        }
    }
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
