//! The notification-area icon: its glyph, the status lines in its tooltip and menu, and balloons.

use std::time::{Duration, Instant};

use autogamma_core::PresentationMode;
use autogamma_core::policy::{Correction, Reason};
use autogamma_display::{Display, DisplayId};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    HBITMAP,
};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO, SM_CXSMICON};
use windows::core::Owned;

use super::icon::{self, Glyph, IconSpec};
use super::link::LinkStatus;
use super::setup::HelperTask;
use super::{App, TRAY_ID, WM_APP_TRAY};
use crate::corrector::Corrector;
use crate::win::{copy_wide, size_u32};

/// Where a display's gamma ramp stands, as far as the corrector knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ramp {
    /// The correction is on it.
    Correcting,
    /// Nothing of ours is on it.
    Untouched,
    /// Taking the correction off failed and is being retried; it most likely still shows.
    Releasing,
}

impl Ramp {
    fn of(corrector: &Corrector, id: &DisplayId) -> Self {
        if corrector.is_releasing(id) {
            Self::Releasing
        } else if corrector.is_correcting(id) {
            Self::Correcting
        } else {
            Self::Untouched
        }
    }

    /// What the status line says about the ramp while the decision wants the correction on
    /// (`wanted`) or off.
    const fn action(self, wanted: bool) -> &'static str {
        match self {
            Self::Releasing => "switching correction off…",
            Self::Correcting => "correcting",
            Self::Untouched if wanted => "correction failed, retrying",
            Self::Untouched => "not correcting",
        }
    }

    /// Whether the ramp is what the decision asked for, so the decision's reason explains it.
    const fn follows(self, wanted: bool) -> bool {
        match self {
            Self::Correcting => wanted,
            Self::Untouched | Self::Releasing => !wanted,
        }
    }
}

/// What to say about the service link, and whether it is a problem (the icon then flags it and the
/// menu offers a repair).
///
/// While this copy's elevated helper works on the installation (`helper`), the service being gone,
/// stopped, or a version this copy cannot talk to is the helper doing what was asked. An update swaps
/// the service in a few seconds before this copy hands over to the new one, and for those seconds the
/// two can speak different protocols. That is said as what it is.
fn link_line(status: &LinkStatus, helper: Option<&HelperTask>) -> (Option<String>, bool) {
    let problem = match status {
        LinkStatus::Connected => return (None, false),
        LinkStatus::Connecting => return (Some("Connecting to the background service…".to_owned()), false),
        LinkStatus::NotInstalled => "Background service not set up".to_owned(),
        LinkStatus::NotRunning => "Background service not running".to_owned(),
        LinkStatus::Failed(e) => format!("Service problem: {e}"),
    };
    let working = match helper {
        None => return (Some(problem), true),
        Some(HelperTask::Install { .. }) => "Setting up the background service…",
        Some(HelperTask::Update { .. }) => "Restarting the background service…",
        Some(HelperTask::Uninstall) => "Removing the background service…",
    };
    (Some(working.to_owned()), false)
}

impl App {
    /// See [`link_line`].
    pub(super) fn link_line(&self) -> (Option<String>, bool) {
        link_line(&self.status, self.helper.as_ref())
    }

    fn icon_spec(&self) -> IconSpec {
        let alert = self.link_line().1 || self.config_error.is_some() || self.save_error.is_some();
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
        let mut lines: Vec<String> = self.link_line().0.into_iter().collect();
        if let Some(e) = self.config_error.as_ref().or(self.save_error.as_ref()) {
            lines.push(format!("{}; changes are not saved", e.summary()));
        }
        if self.config.paused {
            // A correction whose removal failed is still on its display, whose own line says so.
            lines.push("Paused".into());
        }
        if let Some(line) = unmanaged_line(&self.displays, &self.managed) {
            lines.push(line.into());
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
                    // What the display actually shows, which a failed write, a pause or another
                    // program can keep from matching the decision.
                    let ramp = Ramp::of(&self.corrector, &a.display);
                    // Ahead of its decision, a display is asked for what the decision is about to
                    // become: that, not a failure, is why it differs.
                    let decided = s.decision.correction == Correction::On && !self.config.paused;
                    let wanted =
                        self.corrector.asked(&a.display).map_or(decided, |asked| asked == Correction::On);
                    let action = ramp.action(wanted);
                    let why = if s.decision.reason == Reason::AppOverride && ramp.follows(wanted) {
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
        // A few seconds after the shell refused the last change: a hung Explorer would hold up this
        // thread at every heartbeat.
        if self.icon_retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let mut data = self.notify_data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_APP_TRAY;
        data.hIcon = self.icon.as_ref().map_or_else(HICON::default, |(_, h)| **h);
        copy_wide(&mut data.szTip, &tooltip);
        let taken = if self.icon_added {
            notify(NIM_MODIFY, &data)
        } else {
            // A slow Explorer (at sign-in, say) can add the icon after the call gave up waiting, and then
            // refuses to add it again.
            self.icon_added = notify(NIM_ADD, &data) || notify(NIM_MODIFY, &data);
            if self.icon_added {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                notify(NIM_SETVERSION, &data);
            }
            self.icon_added
        };
        // A change the shell refused is not shown, and goes again at a later heartbeat.
        self.tooltip = if taken { tooltip } else { String::new() };
        self.icon_retry = (!taken).then(|| Instant::now() + Duration::from_secs(5));
    }

    pub(super) fn balloon(&self, title: &str, text: &str, warning: bool) {
        let mut data = self.notify_data();
        data.uFlags = NIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = (if warning { NIIF_WARNING } else { NIIF_INFO }) | NIIF_RESPECT_QUIET_TIME;
        notify(NIM_MODIFY, &data);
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
            notify(NIM_DELETE, &self.notify_data());
            self.icon_added = false;
        }
    }
}

/// Tells the shell `message` about our icon. Whether it took it.
fn notify(message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
    // No window, no icon: as in the tests.
    if data.hWnd.is_invalid() {
        return false;
    }
    // SAFETY: `data` is fully initialized and names our icon.
    let taken = unsafe { Shell_NotifyIconW(message, data) }.as_bool();
    if !taken {
        tracing::debug!(
            message = message.0,
            "the shell refused the tray icon: {}",
            windows::core::Error::from_thread()
        );
    }
    taken
}

/// The status line for when no display is managed, if none is. With none managed, every display in HDR
/// is one the settings exclude or one duplicated to an SDR display, which the correction would wreck
/// (see [`crate::config::Config::managed_ids`]), and the line says so: "No HDR displays" would send
/// the user looking for a fault in Windows' HDR settings.
fn unmanaged_line(displays: &[Display], managed: &[DisplayId]) -> Option<&'static str> {
    if !managed.is_empty() {
        return None;
    }
    let sdr_clone = |hdr: &Display| displays.iter().any(|d| !d.hdr && d.gdi_name == hdr.gdi_name);
    if displays.iter().any(|d| d.hdr && sdr_clone(d)) {
        return Some("HDR display duplicated to an SDR one: nothing to correct");
    }
    Some(match displays.iter().filter(|d| d.hdr).count() {
        0 => "No HDR displays: nothing to correct",
        1 => "HDR display excluded: nothing to correct",
        _ => "All HDR displays excluded: nothing to correct",
    })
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
    fn a_service_the_helper_is_working_on_is_not_called_a_problem() {
        let mismatch = LinkStatus::Failed("the service speaks protocol 3, this app 2".into());
        let problems = [LinkStatus::NotInstalled, LinkStatus::NotRunning, mismatch.clone()];
        for status in &problems {
            let (line, problem) = link_line(status, None);
            assert!(problem && line.is_some(), "{status:?}");
        }
        assert_eq!(
            link_line(&mismatch, None).0.as_deref(),
            Some("Service problem: the service speaks protocol 3, this app 2")
        );

        // An update: the new service is up a few seconds before this copy hands over to the new tray.
        let update = HelperTask::Update { dir: "staged".into() };
        let tasks =
            [update, HelperTask::Install { first_install: true, automatic: true }, HelperTask::Uninstall];
        for task in &tasks {
            for status in &problems {
                let (line, problem) = link_line(status, Some(task));
                assert!(!problem, "{task:?} {status:?}");
                assert!(line.is_some_and(|line| line.ends_with("the background service…")), "{task:?}");
            }
        }

        // A link that is up or coming up reads the same with or without a helper.
        for status in [LinkStatus::Connected, LinkStatus::Connecting] {
            assert_eq!(link_line(&status, Some(&tasks[0])), link_line(&status, None), "{status:?}");
            assert!(!link_line(&status, None).1, "{status:?}");
        }
    }

    #[test]
    fn creates_a_real_icon() {
        let icon = create_icon(IconSpec { glyph: Glyph::Idle, alert: true }, 32).unwrap();
        assert!(!icon.is_invalid());
    }

    #[test]
    fn excluded_hdr_displays_are_not_called_missing() {
        let display = |name: &str, hdr: bool| Display {
            id: DisplayId(format!(r"\\?\DISPLAY#{name}")),
            gdi_name: format!(r"\\.\{name}"),
            friendly_name: name.to_owned(),
            hmonitor: 1,
            rect: autogamma_display::Rect::default(),
            hdr,
            sdr_white_nits: 203.0,
        };
        let (hdr, other, sdr) = (display("A", true), display("B", true), display("C", false));
        assert_eq!(unmanaged_line(&[], &[]), Some("No HDR displays: nothing to correct"));
        let none = [sdr.clone()];
        assert_eq!(unmanaged_line(&none, &[]), Some("No HDR displays: nothing to correct"));
        let one = [hdr.clone(), sdr.clone()];
        assert_eq!(unmanaged_line(&one, &[]), Some("HDR display excluded: nothing to correct"));
        let mirror = Display { id: DisplayId(r"\\?\DISPLAY#M".to_owned()), hdr: false, ..hdr.clone() };
        let duplicated = [hdr.clone(), mirror];
        let line = Some("HDR display duplicated to an SDR one: nothing to correct");
        assert_eq!(unmanaged_line(&duplicated, &[]), line);
        let both = [hdr.clone(), other, sdr];
        assert_eq!(unmanaged_line(&both, &[]), Some("All HDR displays excluded: nothing to correct"));
        assert_eq!(unmanaged_line(&both, &[hdr.id]), None, "one is managed");
    }

    #[test]
    fn the_status_follows_what_the_display_shows() {
        assert_eq!(Ramp::Correcting.action(true), "correcting");
        assert_eq!(Ramp::Correcting.action(false), "correcting");
        assert_eq!(Ramp::Untouched.action(true), "correction failed, retrying");
        assert_eq!(Ramp::Untouched.action(false), "not correcting");
        assert_eq!(Ramp::Releasing.action(false), "switching correction off…");
        assert!(Ramp::Correcting.follows(true) && !Ramp::Correcting.follows(false));
        assert!(Ramp::Untouched.follows(false) && Ramp::Releasing.follows(false));
    }

    #[test]
    fn a_change_the_shell_refused_is_not_taken_as_shown() {
        // Tests have no window, so the shell takes nothing from them.
        let mut app = super::super::tests::app(None);
        app.icon_added = true;
        app.refresh_shell_icon();
        assert!(app.tooltip.is_empty(), "sent again at a later heartbeat");
        assert!(app.icon_retry.is_some());
    }
}
