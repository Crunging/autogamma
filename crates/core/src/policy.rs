//! Turning a presentation mode into a gamma-correction decision.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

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
    /// A browser page composited in HDR with no possible-HDR video decoded; see
    /// [`PresentationMode::WideColor`]. Wide-gamut SDR content (a Display P3 photo), so corrected by
    /// default. `off` is for PCs that decode HDR video in software, which the detection cannot see; it
    /// also leaves HDR images uncorrected. Set in the settings file only, and written there only when off,
    /// so a file the tray saves stays readable by versions that predate it.
    #[serde(skip_serializing_if = "is_on")]
    pub wide_color: Correction,
    /// Per-executable overrides keyed by file name (`wow.exe`), matched case-insensitively.
    pub apps: BTreeMap<String, Correction>,
    /// `browser_hdr = "on"` or `"off"`, which settings files saved by earlier versions may hold: read, so
    /// those files load, and ignored. Never written. A page showing HDR video is corrected only by an app
    /// override.
    #[serde(skip_serializing)]
    browser_hdr: Ignored,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            auto_hdr: Correction::On,
            wide_color: Correction::On,
            apps: BTreeMap::new(),
            browser_hdr: Ignored,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    NativeHdr,
    AutoHdr,
    BrowserHdr,
    WideColor,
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
            Self::WideColor => "wide color",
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

/// For `skip_serializing_if`, which passes a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_on(correction: &Correction) -> bool {
    *correction == Correction::On
}

/// A [`Correction`] read from the settings file and not kept.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ignored;

impl<'de> Deserialize<'de> for Ignored {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Correction::deserialize(deserializer).map(|_| Self)
    }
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
            // HDR video in a page, playing or paused: left alone like native HDR.
            PresentationMode::BrowserHdr => {
                Decision { correction: Correction::Off, reason: Reason::BrowserHdr }
            }
            PresentationMode::WideColor => {
                Decision { correction: self.wide_color, reason: Reason::WideColor }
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
    use crate::PresentationMode::{AutoHdr, BrowserHdr, Hdr10, Hlg, ScRgb, Sdr, Unknown, WideColor};

    #[test]
    fn hdr_turns_correction_off_by_default_and_sdr_or_auto_hdr_on() {
        let p = Policy::default();
        for m in [Hdr10, ScRgb, Hlg, BrowserHdr] {
            assert_eq!(p.decide(m, None).correction, Correction::Off, "{m}");
        }
        for m in [Sdr, Unknown, AutoHdr, WideColor] {
            assert_eq!(p.decide(m, None).correction, Correction::On, "{m}");
        }
    }

    #[test]
    fn wide_color_follows_its_own_setting() {
        assert_eq!(
            Policy::default().decide(WideColor, None),
            Decision { correction: Correction::On, reason: Reason::WideColor }
        );
        let p = Policy { wide_color: Correction::Off, ..Policy::default() };
        assert_eq!(
            p.decide(WideColor, None),
            Decision { correction: Correction::Off, reason: Reason::WideColor }
        );
        assert_eq!(p.decide(BrowserHdr, None).correction, Correction::Off, "independent of browser HDR");
    }

    #[test]
    fn an_app_override_beats_wide_color() {
        let mut p = Policy { wide_color: Correction::Off, ..Policy::default() };
        p.set_app_override("discord.exe", Some(Correction::On));
        assert_eq!(
            p.decide(WideColor, Some("Discord.exe")),
            Decision { correction: Correction::On, reason: Reason::AppOverride }
        );
        let mut p = Policy::default();
        p.set_app_override("brave.exe", Some(Correction::Off));
        assert_eq!(p.decide(WideColor, Some("brave.exe")).correction, Correction::Off);
    }

    #[test]
    fn browser_hdr_is_never_corrected_by_a_setting() {
        for p in [
            Policy::default(),
            Policy { auto_hdr: Correction::Off, wide_color: Correction::Off, ..Policy::default() },
        ] {
            assert_eq!(
                p.decide(BrowserHdr, Some("brave.exe")),
                Decision { correction: Correction::Off, reason: Reason::BrowserHdr },
                "{p:?}"
            );
        }
    }

    #[test]
    fn an_app_override_corrects_browser_hdr() {
        let mut p = Policy::default();
        p.set_app_override("Brave.exe", Some(Correction::On));
        assert_eq!(
            p.decide(BrowserHdr, Some("brave.exe")),
            Decision { correction: Correction::On, reason: Reason::AppOverride }
        );
        assert_eq!(p.decide(BrowserHdr, Some("chrome.exe")).correction, Correction::Off, "only that app");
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
}
