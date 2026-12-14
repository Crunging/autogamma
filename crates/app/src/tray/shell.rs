//! The notification-area icon: its glyph, the status lines in its tooltip and menu, and balloons.

use autogamma_core::PresentationMode;
use autogamma_core::policy::{Correction, Reason};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    HBITMAP,
};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO, SM_CXSMICON};
use windows::core::Owned;

use super::icon::{self, Glyph, IconSpec};
use super::link::LinkStatus;
use super::{App, TRAY_ID, WM_APP_TRAY};
use crate::win::{copy_wide, size_u32};

impl App {
    fn icon_spec(&self) -> IconSpec {
        let alert =
            matches!(self.status, LinkStatus::NotInstalled | LinkStatus::NotRunning | LinkStatus::Failed(_));
        let glyph = if self.config.paused {
            Glyph::Paused
        } else if self.managed.is_empty() || self.assessments.iter().all(|a| a.stable.is_none()) {
            Glyph::Idle
        } else if self
            .managed
            .iter()
            .any(|d| self.corrector.is_correcting(d) || self.corrector.is_releasing(d))
        {
            Glyph::Correcting
        } else {
            Glyph::Passthrough
        };
        IconSpec { glyph, alert }
    }

    pub(super) fn status_lines(&self) -> Vec<String> {
        let headline = match &self.status {
            LinkStatus::NotInstalled => Some("Background service not set up".to_owned()),
            LinkStatus::NotRunning => Some("Background service not running".to_owned()),
            LinkStatus::Failed(e) => Some(format!("Service problem: {e}")),
            LinkStatus::Connecting => Some("Connecting to the background service…".to_owned()),
            LinkStatus::Connected { .. } => None,
        };
        let mut lines: Vec<String> = headline.into_iter().collect();
        if self.config.paused {
            lines.push("Paused: no corrections".into());
        }
        if self.managed.is_empty() {
            lines.push("No HDR displays: nothing to correct".into());
        }
        for a in &self.assessments {
            let name = self
                .displays
                .iter()
                .find(|d| d.id == a.display)
                .map_or_else(|| a.display.to_string(), |d| d.friendly_name.clone());
            let line = match &a.stable {
                None => format!("{name}: settling…"),
                Some(s) => {
                    let app = s.exe.as_deref().unwrap_or("desktop");
                    let mode =
                        if s.mode == PresentationMode::Unknown { PresentationMode::Sdr } else { s.mode };
                    // What the display actually shows, which a failed write or a pause can keep from
                    // matching the decision.
                    let correcting = self.corrector.is_correcting(&a.display);
                    let wanted = s.decision.correction == Correction::On && !self.config.paused;
                    let action = if self.corrector.is_releasing(&a.display) {
                        "switching correction off…"
                    } else if correcting == wanted {
                        if correcting { "correcting" } else { "not correcting" }
                    } else if wanted {
                        "correction failed, retrying"
                    } else {
                        "correcting"
                    };
                    let why = if s.decision.reason == Reason::AppOverride && correcting == wanted {
                        " (your choice)"
                    } else {
                        ""
                    };
                    format!("{name}: {app} · {mode} · {action}{why}")
                }
            };
            lines.push(line);
        }
        lines
    }

    pub(super) fn refresh_shell_icon(&mut self) {
        let spec = self.icon_spec();
        let mut tooltip = format!("autogamma\n{}", self.status_lines().join("\n"));
        if tooltip.chars().count() > 127 {
            tooltip = tooltip.chars().take(126).chain(std::iter::once('…')).collect();
        }
        let icon_changed = self.icon.as_ref().is_none_or(|(s, _)| *s != spec);
        if icon_changed {
            match create_icon(spec, icon_size()) {
                Ok(handle) => self.icon = Some((spec, handle)),
                Err(e) => tracing::warn!("drawing the tray icon: {e}"),
            }
        }
        if !icon_changed && self.icon_added && tooltip == self.tooltip {
            return;
        }
        self.tooltip = tooltip;
        let mut data = self.notify_data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_APP_TRAY;
        data.hIcon = self.icon.as_ref().map_or_else(HICON::default, |(_, h)| **h);
        copy_wide(&mut data.szTip, &self.tooltip);
        if self.icon_added {
            // SAFETY: `data` is fully initialized.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
        } else {
            // SAFETY: as above.
            self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const data) }.as_bool();
            if self.icon_added {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                // SAFETY: as above.
                let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &raw const data) };
            }
        }
    }

    pub(super) fn balloon(&self, title: &str, text: &str, warning: bool) {
        let mut data = self.notify_data();
        data.uFlags = NIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = (if warning { NIIF_WARNING } else { NIIF_INFO }) | NIIF_RESPECT_QUIET_TIME;
        // SAFETY: `data` is fully initialized.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
    }

    fn notify_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_u32::<NOTIFYICONDATAW>(),
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    pub(super) fn remove_shell_icon(&mut self) {
        if self.icon_added {
            let data = self.notify_data();
            // SAFETY: `data` identifies our icon.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
            self.icon_added = false;
        }
    }
}

fn icon_size() -> u32 {
    // SAFETY: no preconditions.
    let dpi = unsafe { GetDpiForSystem() };
    // SAFETY: no preconditions.
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    u32::try_from(size).ok().filter(|&s| s > 0).unwrap_or(16)
}

/// Builds an `HICON` from [`icon::render`]. The caller owns it.
fn create_icon(spec: IconSpec, size: u32) -> windows::core::Result<Owned<HICON>> {
    let pixels = icon::render(spec, size);
    let edge = i32::try_from(size).unwrap_or(32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_u32::<BITMAPINFOHEADER>(),
            biWidth: edge,
            biHeight: -edge, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `info` describes a 32-bpp top-down DIB; `bits` receives its pixel buffer.
    let color = unsafe { CreateDIBSection(None, &raw const info, DIB_RGB_COLORS, &raw mut bits, None, 0) }?;
    let color = GdiBitmap(color);
    // SAFETY: the DIB section holds exactly size*size u32 pixels at `bits`, which we fill completely.
    unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u32>(), pixels.len()) };
    // An all-zero 1-bpp mask (rows padded to 16 bits): transparency comes from the alpha channel.
    let mask_bits = vec![0u8; size.div_ceil(16) as usize * 2 * size as usize];
    // SAFETY: `mask_bits` holds a full monochrome bitmap of this size; CreateBitmap copies it.
    let mask = GdiBitmap(unsafe { CreateBitmap(edge, edge, 1, 1, Some(mask_bits.as_ptr().cast())) });
    let icon_info =
        ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask.0, hbmColor: color.0 };
    // SAFETY: both bitmaps are valid; CreateIconIndirect copies them.
    let icon = unsafe { CreateIconIndirect(&raw const icon_info) }?;
    // SAFETY: a fresh icon we own.
    Ok(unsafe { Owned::new(icon) })
}

/// A GDI bitmap deleted on drop.
struct GdiBitmap(HBITMAP);

impl Drop for GdiBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: a bitmap we created and no longer use.
            unsafe {
                let _ = DeleteObject(self.0.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_a_real_icon() {
        let icon = create_icon(IconSpec { glyph: Glyph::Idle, alert: true }, 32).unwrap();
        assert!(!icon.is_invalid());
    }
}
