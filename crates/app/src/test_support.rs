//! Fixtures for the tests of several modules.

use autogamma_display::{Display, DisplayId, Rect};

/// A display called `name` (its id and GDI name say so too), in HDR or not, at 203 nits SDR white.
pub(crate) fn display(name: &str, hdr: bool) -> Display {
    Display {
        id: DisplayId(format!(r"\\?\DISPLAY#{name}")),
        gdi_name: format!(r"\\.\{name}"),
        friendly_name: name.to_owned(),
        hmonitor: 1,
        rect: Rect::default(),
        hdr,
        sdr_white_nits: 203.0,
    }
}
