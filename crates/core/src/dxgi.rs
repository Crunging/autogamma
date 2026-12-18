//! DXGI color spaces, formats and the presentation modes they imply.

use std::fmt;

use serde::{Deserialize, Serialize};

/// What an app is putting on screen, as far as the detector can tell.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub enum PresentationMode {
    #[default]
    Unknown,
    Sdr,
    /// PQ / ST 2084 (`RGB_FULL_G2084_NONE_P2020` and its YCbCr variants).
    Hdr10,
    /// Linear FP16 scRGB (`RGB_FULL_G10_NONE_P709`) rendered by the app itself.
    ScRgb,
    /// Hybrid log-gamma (video only in practice).
    Hlg,
    /// Windows Auto HDR: the app presents SDR and DXGI upgrades it to FP16 scRGB behind its back.
    ///
    /// Signature: `SetColorSpace1(G10)` on a swapchain whose own format is 8- or 10-bit (DXGI emits it
    /// inside `CreateSwapChain`, before the `SwapChain` start event), while DWM composes an FP16/G10
    /// surface for the window.
    AutoHdr,
    /// An HDR swapchain presented for the app by a browser-style compositor in a child process
    /// (Chromium's GPU process) while that process shows possible-HDR video (see [`crate::video`]).
    /// Its encoding is the compositor's output space, not the content's range: Chromium goes FP16 scRGB
    /// for HDR video and images, and also for wide-gamut content such as a Display P3 photo. With HDR video
    /// being decoded, the page is taken to show it. The compositor's video swapchains are not this: their
    /// HDR is the video's own (see [`crate::resolve`]).
    BrowserHdr,
    /// Such a compositor swapchain while its process shows no possible-HDR video: a page in FP16 for
    /// wide-gamut SDR content (a Display P3 photo, Brave's New Tab background, a screenshot from a Mac in
    /// a chat app). Not HDR: corrected like SDR.
    WideColor,
}

impl PresentationMode {
    /// HDR output of any kind, Auto HDR and browser HDR included.
    #[must_use]
    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Hdr10 | Self::ScRgb | Self::Hlg | Self::AutoHdr | Self::BrowserHdr)
    }

    /// The app itself renders HDR content (as opposed to Windows Auto HDR or a browser's HDR output).
    #[must_use]
    pub const fn is_native_hdr(self) -> bool {
        matches!(self, Self::Hdr10 | Self::ScRgb | Self::Hlg)
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Sdr => "SDR",
            Self::Hdr10 => "HDR10",
            Self::ScRgb => "scRGB",
            Self::Hlg => "HLG",
            Self::AutoHdr => "Auto HDR",
            Self::BrowserHdr => "browser HDR",
            Self::WideColor => "wide color",
        }
    }

    /// Distinguishes Auto HDR from native scRGB: G10 on a swapchain whose format cannot carry scRGB.
    #[must_use]
    pub const fn refine(self, swapchain_format: Format) -> Self {
        match (self, swapchain_format.kind()) {
            (Self::ScRgb, FormatKind::Bpc8 | FormatKind::Bpc10) => Self::AutoHdr,
            _ => self,
        }
    }
}

impl fmt::Display for PresentationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.label())
    }
}

/// A `DXGI_COLOR_SPACE_TYPE`. `D3DDDI_COLOR_SPACE_TYPE` uses the same numbering.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct ColorSpace(pub u32);

const COLOR_SPACE_NAMES: [&str; 25] = [
    "RGB_FULL_G22_NONE_P709",
    "RGB_FULL_G10_NONE_P709",
    "RGB_STUDIO_G22_NONE_P709",
    "RGB_STUDIO_G22_NONE_P2020",
    "RESERVED",
    "YCBCR_FULL_G22_NONE_P709_X601",
    "YCBCR_STUDIO_G22_LEFT_P601",
    "YCBCR_FULL_G22_LEFT_P601",
    "YCBCR_STUDIO_G22_LEFT_P709",
    "YCBCR_FULL_G22_LEFT_P709",
    "YCBCR_STUDIO_G22_LEFT_P2020",
    "YCBCR_FULL_G22_LEFT_P2020",
    "RGB_FULL_G2084_NONE_P2020",
    "YCBCR_STUDIO_G2084_LEFT_P2020",
    "RGB_STUDIO_G2084_NONE_P2020",
    "YCBCR_STUDIO_G22_TOPLEFT_P2020",
    "YCBCR_STUDIO_G2084_TOPLEFT_P2020",
    "RGB_FULL_G22_NONE_P2020",
    "YCBCR_STUDIO_GHLG_TOPLEFT_P2020",
    "YCBCR_FULL_GHLG_TOPLEFT_P2020",
    "RGB_STUDIO_G24_NONE_P709",
    "RGB_STUDIO_G24_NONE_P2020",
    "YCBCR_STUDIO_G24_LEFT_P709",
    "YCBCR_STUDIO_G24_LEFT_P2020",
    "YCBCR_STUDIO_G24_TOPLEFT_P2020",
];

impl ColorSpace {
    pub const RGB_FULL_G22_NONE_P709: Self = Self(0);
    pub const RGB_FULL_G10_NONE_P709: Self = Self(1);
    pub const RGB_FULL_G2084_NONE_P2020: Self = Self(12);
    pub const YCBCR_STUDIO_G2084_LEFT_P2020: Self = Self(13);
    pub const YCBCR_STUDIO_GHLG_TOPLEFT_P2020: Self = Self(18);
    pub const CUSTOM: Self = Self(u32::MAX);

    /// The presentation mode this color space implies, before Auto HDR refinement.
    #[must_use]
    pub const fn mode(self) -> PresentationMode {
        match self.0 {
            1 => PresentationMode::ScRgb,
            12 | 13 | 14 | 16 => PresentationMode::Hdr10,
            18 | 19 => PresentationMode::Hlg,
            0..=24 => PresentationMode::Sdr,
            // CUSTOM, or newer than this table.
            _ => PresentationMode::Unknown,
        }
    }

    #[must_use]
    pub fn name(self) -> Option<&'static str> {
        match self {
            Self::CUSTOM => Some("CUSTOM"),
            Self(n) => COLOR_SPACE_NAMES.get(usize::try_from(n).ok()?).copied(),
        }
    }

    /// Whether `DXGI_COLOR_SPACE_TYPE` defines this value.
    #[must_use]
    pub fn is_defined(self) -> bool {
        self.name().is_some()
    }
}

impl fmt::Display for ColorSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (*self, self.name()) {
            (Self::CUSTOM, _) => f.write_str("CUSTOM"),
            (Self(n), Some(name)) => write!(f, "{n} ({name})"),
            (Self(n), None) => write!(f, "{n}"),
        }
    }
}

/// Bit depth class of a swapchain format, which is what decides SDR vs HDR capability.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FormatKind {
    Unknown,
    Bpc8,
    Bpc10,
    Fp16,
    Other,
}

/// A `DXGI_FORMAT`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct Format(pub u32);

impl Format {
    pub const UNKNOWN: Self = Self(0);
    pub const R16G16B16A16_FLOAT: Self = Self(10);
    pub const R10G10B10A2_UNORM: Self = Self(24);
    pub const R8G8B8A8_UNORM: Self = Self(28);
    pub const B8G8R8A8_UNORM: Self = Self(87);
    pub const NV12: Self = Self(103);
    pub const P010: Self = Self(104);

    #[must_use]
    pub const fn kind(self) -> FormatKind {
        match self.0 {
            0 => FormatKind::Unknown,
            28 | 29 | 87 | 88 | 91 | 93 | 103 | 107 => FormatKind::Bpc8,
            24 | 25 | 89 | 104 | 108 => FormatKind::Bpc10,
            10 => FormatKind::Fp16,
            _ => FormatKind::Other,
        }
    }

    /// Whether `DXGI_FORMAT` defines this value (Windows 11 SDK).
    #[must_use]
    pub const fn is_defined(self) -> bool {
        matches!(self.0, 0..=115 | 130..=132 | 189..=191)
    }

    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            0 => "UNKNOWN",
            2 => "R32G32B32A32_FLOAT",
            10 => "R16G16B16A16_FLOAT",
            11 => "R16G16B16A16_UNORM",
            24 => "R10G10B10A2_UNORM",
            25 => "R10G10B10A2_UINT",
            28 => "R8G8B8A8_UNORM",
            29 => "R8G8B8A8_UNORM_SRGB",
            87 => "B8G8R8A8_UNORM",
            88 => "B8G8R8X8_UNORM",
            89 => "R10G10B10_XR_BIAS_A2_UNORM",
            91 => "B8G8R8A8_UNORM_SRGB",
            93 => "B8G8R8X8_UNORM_SRGB",
            103 => "NV12",
            104 => "P010",
            105 => "P016",
            107 => "YUY2",
            108 => "Y210",
            115 => "B4G4R4A4_UNORM",
            _ => return None,
        })
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => write!(f, "{} ({name})", self.0),
            None => write!(f, "{}", self.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PresentationMode::{AutoHdr, BrowserHdr, Hdr10, Hlg, ScRgb, Sdr, Unknown, WideColor};
    use super::*;

    #[test]
    fn classifies_color_spaces() {
        for (cs, expected) in [
            (0, Sdr),
            (1, ScRgb),
            (12, Hdr10),
            (14, Hdr10),
            (16, Hdr10),
            (17, Sdr),
            (18, Hlg),
            (24, Sdr),
            (25, Unknown),
            (u32::MAX, Unknown),
        ] {
            assert_eq!(ColorSpace(cs).mode(), expected, "color space {cs}");
        }
    }

    #[test]
    fn g10_on_sdr_formats_is_auto_hdr() {
        assert_eq!(ScRgb.refine(Format::B8G8R8A8_UNORM), AutoHdr);
        assert_eq!(ScRgb.refine(Format::R10G10B10A2_UNORM), AutoHdr);
        assert_eq!(ScRgb.refine(Format::R16G16B16A16_FLOAT), ScRgb);
        assert_eq!(ScRgb.refine(Format::UNKNOWN), ScRgb);
        assert_eq!(Hdr10.refine(Format::R10G10B10A2_UNORM), Hdr10);
    }

    #[test]
    fn auto_hdr_is_hdr_but_not_native() {
        assert!(AutoHdr.is_hdr() && !AutoHdr.is_native_hdr());
        assert!(Hdr10.is_native_hdr() && ScRgb.is_native_hdr() && Hlg.is_native_hdr());
        assert!(!Sdr.is_hdr() && !Unknown.is_hdr());
    }

    #[test]
    fn a_wide_color_page_is_not_hdr() {
        assert!(!WideColor.is_hdr() && !WideColor.is_native_hdr());
        assert!(BrowserHdr.is_hdr() && !BrowserHdr.is_native_hdr());
        assert_eq!(WideColor.to_string(), "wide color");
    }

    #[test]
    fn defined_values_follow_the_dxgi_enums() {
        for (n, defined) in [(0, true), (24, true), (25, false), (u32::MAX, true)] {
            assert_eq!(ColorSpace(n).is_defined(), defined, "color space {n}");
        }
        for (n, defined) in [(0, true), (115, true), (116, false), (130, true), (132, true), (133, false)] {
            assert_eq!(Format(n).is_defined(), defined, "format {n}");
        }
        for (n, defined) in [(188, false), (189, true), (191, true), (192, false), (u32::MAX, false)] {
            assert_eq!(Format(n).is_defined(), defined, "format {n}");
        }
    }

    #[test]
    fn y210_is_ten_bit_under_its_own_number() {
        assert_eq!(Format(108).kind(), FormatKind::Bpc10);
        assert_eq!(Format(108).name(), Some("Y210"));
        // 115 is a 4-bit format, once mistaken for Y210 here.
        assert_eq!(Format(115).kind(), FormatKind::Other);
    }

    #[test]
    fn names_render() {
        assert_eq!(ColorSpace(12).to_string(), "12 (RGB_FULL_G2084_NONE_P2020)");
        assert_eq!(ColorSpace::CUSTOM.to_string(), "CUSTOM");
        assert_eq!(ColorSpace(99).to_string(), "99");
        assert_eq!(Format(87).to_string(), "87 (B8G8R8A8_UNORM)");
        assert_eq!(Format(9999).to_string(), "9999");
    }
}
