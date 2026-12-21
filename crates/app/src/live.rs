//! The controller's [`Environment`] over the real desktop and the current display list.

use autogamma_core::Pid;
use autogamma_core::arbiter::{Focus, Owner};
use autogamma_core::resolve::Desktop;
use autogamma_display::{Display, DisplayId, display_for_monitor};
use windows::Win32::Graphics::Gdi::HMONITOR;

use crate::controller::Environment;
use crate::desktop::{Win32Desktop, foreground_window, monitor_of, visible_monitor, window_owner};

#[derive(Clone, Copy, Debug)]
pub struct LiveEnvironment<'a> {
    pub desktop: &'a Win32Desktop,
    pub displays: &'a [Display],
}

impl LiveEnvironment<'_> {
    fn display_of(&self, monitor: HMONITOR) -> Option<DisplayId> {
        display_for_monitor(self.displays, monitor.0.addr().cast_signed()).map(|d| d.id.clone())
    }
}

impl Environment for LiveEnvironment<'_> {
    type Display = DisplayId;

    fn desktop(&self) -> &impl Desktop {
        self.desktop
    }

    fn focus(&self) -> Focus<DisplayId> {
        let Some(window) = foreground_window() else { return Focus::Transient };
        let Some(pid) = window_owner(window) else { return Focus::Transient };
        self.desktop.front_window(window, pid);
        if self.desktop.is_transient(window, pid) {
            return Focus::Transient;
        }
        // A focused window off every monitor (or on one we cannot map yet) claims nothing.
        match monitor_of(window).and_then(|m| self.display_of(m)) {
            Some(display) => Focus::Window { owner: Owner { window, pid }, display },
            None => Focus::Transient,
        }
    }

    fn shown_on(&self, owner: &Owner) -> Option<DisplayId> {
        if window_owner(owner.window) != Some(owner.pid) {
            return None; // closed, or the handle now belongs to someone else
        }
        visible_monitor(owner.window).and_then(|m| self.display_of(m))
    }

    fn exe_name(&self, pid: Pid) -> Option<String> {
        self.desktop.exe_name(pid)
    }
}
