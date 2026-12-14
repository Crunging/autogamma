//! Turning a presentation mode into a gamma-correction decision.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::PresentationMode;

/// Whether the SDR gamma correction should be applied to a display.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Correction {
    On,
    Off,
}

impl Correction {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::On => Self::Off,
            Self::Off => Self::On,
        }
    }
}

impl fmt::Display for Correction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::On => "on",
            Self::Off => "off",
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// Windows Auto HDR upgrades SDR content, whose shadows still benefit from the correction.
    pub auto_hdr: Correction,
    /// A browser page composited in HDR; see [`PresentationMode::BrowserHdr`]. Chrome and its kin do
    /// that for HDR video or images and wide-gamut photos, so it is left alone by default. Brave's New
    /// Tab page is the common exception: an SDR page with a wide-gamut background photo.
    pub browser_hdr: Correction,
    /// Per-executable overrides keyed by file name (`wow.exe`), matched case-insensitively.
    pub apps: BTreeMap<String, Correction>,
}

impl Default for Policy {
    fn default() -> Self {
        Self { auto_hdr: Correction::On, browser_hdr: Correction::Off, apps: BTreeMap::new() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    NativeHdr,
    AutoHdr,
    BrowserHdr,
    Sdr,
    AppOverride,
}

impl Reason {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NativeHdr => "native HDR",
            Self::AutoHdr => "Auto HDR",
            Self::BrowserHdr => "browser HDR",
            Self::Sdr => "SDR",
            Self::AppOverride => "app override",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.label())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Decision {
    pub correction: Correction,
    pub reason: Reason,
}

impl Policy {
    #[must_use]
    pub fn decide(&self, mode: PresentationMode, exe: Option<&str>) -> Decision {
        if let Some(correction) = exe.and_then(|exe| self.app_override(exe)) {
            return Decision { correction, reason: Reason::AppOverride };
        }
        match mode {
            m if m.is_native_hdr() => Decision { correction: Correction::Off, reason: Reason::NativeHdr },
            PresentationMode::AutoHdr => Decision { correction: self.auto_hdr, reason: Reason::AutoHdr },
            PresentationMode::BrowserHdr => {
                Decision { correction: self.browser_hdr, reason: Reason::BrowserHdr }
            }
            _ => Decision { correction: Correction::On, reason: Reason::Sdr },
        }
    }

    #[must_use]
    pub fn app_override(&self, exe: &str) -> Option<Correction> {
        self.apps.iter().find_map(|(name, c)| name.eq_ignore_ascii_case(exe).then_some(*c))
    }

    /// Sets or clears (`None`) the override for `exe`, normalizing the key to lower case.
    pub fn set_app_override(&mut self, exe: &str, correction: Option<Correction>) {
        self.apps.retain(|name, _| !name.eq_ignore_ascii_case(exe));
        if let Some(c) = correction {
            self.apps.insert(exe.to_ascii_lowercase(), c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PresentationMode::{AutoHdr, BrowserHdr, Hdr10, Hlg, ScRgb, Sdr, Unknown};

    #[test]
    fn hdr_turns_correction_off_by_default_and_sdr_or_auto_hdr_on() {
        let p = Policy::default();
        for m in [Hdr10, ScRgb, Hlg, BrowserHdr] {
            assert_eq!(p.decide(m, None).correction, Correction::Off, "{m}");
        }
        for m in [Sdr, Unknown, AutoHdr] {
            assert_eq!(p.decide(m, None).correction, Correction::On, "{m}");
        }
    }

    #[test]
    fn browser_hdr_follows_setting() {
        let p = Policy { browser_hdr: Correction::On, ..Policy::default() };
        assert_eq!(
            p.decide(BrowserHdr, None),
            Decision { correction: Correction::On, reason: Reason::BrowserHdr }
        );
        assert_eq!(p.decide(AutoHdr, None).correction, Correction::On, "independent of Auto HDR");
    }

    #[test]
    fn auto_hdr_follows_setting() {
        let p = Policy { auto_hdr: Correction::Off, ..Policy::default() };
        assert_eq!(
            p.decide(AutoHdr, None),
            Decision { correction: Correction::Off, reason: Reason::AutoHdr }
        );
    }

    #[test]
    fn app_override_wins_case_insensitively() {
        let mut p = Policy::default();
        p.set_app_override("Wow.exe", Some(Correction::On));
        assert_eq!(p.decide(Hdr10, Some("WOW.EXE")).reason, Reason::AppOverride);
        assert_eq!(p.decide(Hdr10, Some("wow.exe")).correction, Correction::On);
        p.set_app_override("WOW.exe", None);
        assert!(p.apps.is_empty());
    }

    #[test]
    fn round_trips_through_serde() {
        let p: Policy = postcard::from_bytes(&postcard::to_stdvec(&Policy::default()).unwrap()).unwrap();
        assert_eq!(p, Policy::default());
    }
}
