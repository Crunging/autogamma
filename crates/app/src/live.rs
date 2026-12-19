//! The controller's [`Environment`] over the real desktop and the current display list.

use autogamma_core::arbiter::{Focus, Owner};
use autogamma_core::resolve::Desktop;
use autogamma_core::{Hwnd, Pid};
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

impl Desktop for LiveEnvironment<'_> {
    fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd> {
        self.desktop.root_of(hwnd)
    }

    fn owner_of(&self, hwnd: Hwnd) -> Option<Pid> {
        self.desktop.owner_of(hwnd)
    }

    fn children_of(&self, pid: Pid) -> Vec<Pid> {
        self.desktop.children_of(pid)
    }

    fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)> {
        self.desktop.client_size(hwnd)
    }

    fn windows_of(&self, pid: Pid) -> Vec<Hwnd> {
        self.desktop.windows_of(pid)
    }
}

impl Environment for LiveEnvironment<'_> {
    type Display = DisplayId;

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
