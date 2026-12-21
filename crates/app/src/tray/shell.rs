//! The notification-area icon: its glyph, the status lines in its tooltip and menu, and balloons.

use std::time::{Duration, Instant};

use autogamma_core::PresentationMode;
use autogamma_core::policy::{Correction, Reason};
use autogamma_display::{Display, DisplayId};
use windows::Win32::Foundation::HWND;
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

/// How long after the shell refuses the icon it is sent again, the first time: at a later heartbeat.
/// Each refusal in a row doubles the wait, up to [`RESEND_MAX`]: a busy Explorer is not kept busier.
const RESEND_FIRST: Duration = Duration::from_secs(1);
const RESEND_MAX: Duration = Duration::from_secs(30);

/// What the shell is asked to show: the glyph drawn for the icon (none if drawing it failed), and the
/// tooltip.
type Look = (Option<IconSpec>, String);

/// The notification-area icon, as far as the shell has taken it.
#[derive(Default)]
pub(super) struct ShellIcon {
    /// The glyph drawn last, and its handle.
    drawn: Option<(IconSpec, Owned<HICON>)>,
    /// Whether the shell holds the icon, which then takes changes rather than being added.
    added: bool,
    /// What the shell last took. `None` once it refuses one: what it shows is not known then, and the
    /// icon and its tooltip are sent again.
    shown: Option<Look>,
    /// After a refusal: when to send again, and the wait before that.
    resend: Option<(Instant, Duration)>,
}

impl ShellIcon {
    /// Whether to send the shell `look` at `now`: it has not taken it, and is not being waited out
    /// after a refusal.
    fn due(&self, look: &Look, now: Instant) -> bool {
        self.shown.as_ref() != Some(look) && self.resend.is_none_or(|(at, _)| now >= at)
    }

    /// The shell took `look`, sent at `now`, or refused it.
    fn sent(&mut self, look: Look, taken: bool, now: Instant) {
        if taken {
            self.shown = Some(look);
            self.resend = None;
        } else {
            self.shown = None;
            let wait = self.resend.map_or(RESEND_FIRST, |(_, wait)| (wait * 2).min(RESEND_MAX));
            self.resend = Some((now + wait, wait));
        }
    }
}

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
        let alert = self.link_line().1 || self.config_error.is_some();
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
        if let Some(e) = &self.config_error {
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

    /// Shows the app as it is now in the icon and its tooltip. What the shell refuses (Explorer busy or
    /// restarting) is sent again at a later call, the heartbeat's if nothing else.
    pub(super) fn refresh_shell_icon(&mut self) {
        let spec = self.icon_spec();
        let mut tooltip = format!("autogamma\n{}", self.status_lines().join("\n"));
        if tooltip.chars().count() > 127 {
            tooltip = tooltip.chars().take(126).chain(std::iter::once('…')).collect();
        }
        let shell = &mut self.shell;
        if shell.drawn.as_ref().is_none_or(|(s, _)| *s != spec) {
            match create_icon(spec, icon_size()) {
                Ok(handle) => shell.drawn = Some((spec, handle)),
                Err(e) => tracing::warn!("drawing the tray icon: {e}"),
            }
        }
        let look = (shell.drawn.as_ref().map(|(s, _)| *s), tooltip);
        let now = Instant::now();
        if !shell.due(&look, now) {
            return;
        }
        let icon = shell.drawn.as_ref().map_or_else(HICON::default, |(_, h)| **h);
        let mut data = icon_data(self.hwnd, icon, &look.1);
        let taken = if shell.added {
            notify(NIM_MODIFY, &data)
        } else {
            shell.added = notify(NIM_ADD, &data);
            if shell.added {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                notify(NIM_SETVERSION, &data);
            }
            shell.added
        };
        if !taken {
            tracing::debug!("the shell did not take the tray icon; sending it again later");
        }
        shell.sent(look, taken, now);
    }

    pub(super) fn balloon(&self, title: &str, text: &str, warning: bool) {
        let mut data = notify_data(self.hwnd);
        data.uFlags = NIF_INFO;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = (if warning { NIIF_WARNING } else { NIIF_INFO }) | NIIF_RESPECT_QUIET_TIME;
        notify(NIM_MODIFY, &data);
    }

    pub(super) fn remove_shell_icon(&mut self) {
        if self.shell.added {
            notify(NIM_DELETE, &notify_data(self.hwnd));
            self.shell.added = false;
            self.shell.shown = None;
        }
    }
}

/// What names our icon to the shell, owned by `hwnd`.
fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_u32::<NOTIFYICONDATAW>(), hWnd: hwnd, uID: TRAY_ID, ..Default::default() }
}

/// The icon and its tooltip, to add or change. Nothing else: a notification shown before is not shown
/// again.
fn icon_data(hwnd: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut data = notify_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_APP_TRAY;
    data.hIcon = icon;
    copy_wide(&mut data.szTip, tooltip);
    data
}

/// Tells the shell `message` about our icon. Whether it took it.
fn notify(message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
    // Tests run the app without a window, and nothing of theirs reaches the notification area.
    if cfg!(test) && data.hWnd.is_invalid() {
        return false;
    }
    // SAFETY: `data` is fully initialized and names our icon.
    unsafe { Shell_NotifyIconW(message, data) }.as_bool()
}

/// The status line for when no display is managed, if none is. With none managed, every display in HDR
/// is one the settings exclude (see [`crate::config::Config::managed_ids`]), and the line says so:
/// "No HDR displays" would send the user looking for a fault in Windows' HDR settings.
fn unmanaged_line(displays: &[Display], managed: &[DisplayId]) -> Option<&'static str> {
    if !managed.is_empty() {
        return None;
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
    fn an_icon_the_shell_refused_is_sent_again_later_until_it_takes_it() {
        let (t, s) = (Instant::now(), Duration::from_secs);
        let paused = Some(IconSpec { glyph: Glyph::Paused, alert: false });
        let look: Look = (paused, "autogamma\nPaused".into());
        let mut shell = ShellIcon::default();
        assert!(shell.due(&look, t));
        // Explorer is busy and refuses it.
        shell.sent(look.clone(), false, t);
        assert!(!shell.due(&look, t), "not again at once");
        assert!(shell.due(&look, t + s(1)), "the same icon and tooltip, at a later heartbeat");
        shell.sent(look.clone(), false, t + s(1));
        assert!(!shell.due(&look, t + s(2)), "refused again: a longer wait");
        assert!(shell.due(&look, t + s(3)));
        shell.sent(look.clone(), true, t + s(3));
        assert!(!shell.due(&look, t + s(4)), "taken: nothing more to send");
        let changed = (paused, "autogamma\nPaused\nHDR display excluded: nothing to correct".to_owned());
        assert!(shell.due(&changed, t + s(4)), "a change goes at once");

        // However often it is refused, it is tried again within half a minute.
        let mut at = t;
        for _ in 0..20 {
            shell.sent(changed.clone(), false, at);
            at += RESEND_MAX;
            assert!(shell.due(&changed, at));
        }

        // What is sent again is the icon and its tooltip, never a notification shown earlier.
        let data = icon_data(HWND::default(), HICON::default(), &look.1);
        assert!(!data.uFlags.contains(NIF_INFO), "{:?}", data.uFlags);
        assert!(data.szInfoTitle.iter().chain(&data.szInfo).all(|&c| c == 0));
    }

    #[test]
    fn paused_promises_nothing_about_the_displays() {
        // A correction whose removal failed is still on its display while paused, and its own line
        // says so: the summary does not claim otherwise.
        let mut app = super::super::tests::app(None);
        app.config.paused = true;
        let lines = app.status_lines();
        assert_eq!(lines.first().map(String::as_str), Some("Paused"), "{lines:?}");
    }
}
