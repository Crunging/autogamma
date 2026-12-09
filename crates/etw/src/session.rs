use std::path::{Path, PathBuf};
use std::time::Duration;

use autogamma_core::decode::Provider;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, ControlTraceW, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2,
    EVENT_CONTROL_CODE_CAPTURE_STATE, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_FILTER_DESCRIPTOR,
    EVENT_FILTER_TYPE_EVENT_ID, EVENT_TRACE_CONTROL, EVENT_TRACE_CONTROL_QUERY, EVENT_TRACE_CONTROL_STOP,
    EVENT_TRACE_FILE_MODE_SEQUENTIAL, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2,
    StartTraceW, WNODE_FLAG_TRACED_GUID,
};
use windows::core::{GUID, PCWSTR};

use crate::EtwError;

/// `FlushTimer` is in milliseconds (Windows 8+). Not in the `windows` crate's metadata.
const EVENT_TRACE_USE_MS_FLUSH_TIMER: u32 = 0x0000_0010;
/// `Wnode.ClientContext`: stamp events with raw QPC.
const CLOCK_QPC: u32 = 1;

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub name: String,
    /// `None` for a real-time session, or the `.etl` file to write.
    pub log_file: Option<PathBuf>,
    pub buffer_kb: u32,
    pub min_buffers: u32,
    pub max_buffers: u32,
    /// How often partly filled buffers are flushed: the floor on delivery latency for quiet providers.
    pub flush: Duration,
}

impl SessionConfig {
    #[must_use]
    pub fn realtime(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            log_file: None,
            buffer_kb: 64,
            min_buffers: 4,
            max_buffers: 64,
            flush: Duration::from_millis(100),
        }
    }

    #[must_use]
    pub fn file(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self { log_file: Some(path.into()), ..Self::realtime(name) }
    }
}

/// Counters ETW keeps for a session.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SessionStats {
    pub events_lost: u32,
    pub buffers_written: u32,
    pub log_buffers_lost: u32,
    pub realtime_buffers_lost: u32,
}

/// A running trace session, stopped on drop.
#[derive(Debug)]
pub struct Session {
    handle: CONTROLTRACE_HANDLE,
    name: String,
    running: bool,
}

impl Session {
    /// Starts the session, replacing a stale one with the same name (left behind by a crash).
    pub fn start(cfg: &SessionConfig) -> Result<Self, EtwError> {
        let mut ms_flush = true;
        let mut replaced = false;
        loop {
            let mut props = Properties::new(&cfg.name, cfg.log_file.as_deref());
            props.configure(cfg, ms_flush);
            let mut handle = CONTROLTRACE_HANDLE::default();
            let name = wide(&cfg.name);
            // SAFETY: `handle` is a valid out pointer, `name` is NUL-terminated, and `props` is a
            // correctly sized EVENT_TRACE_PROPERTIES buffer with room for the session and file names.
            let status = unsafe { StartTraceW(&raw mut handle, PCWSTR(name.as_ptr()), props.as_mut_ptr()) };
            match status {
                ERROR_SUCCESS => {
                    tracing::debug!(name = cfg.name, ms_flush, "ETW session started");
                    return Ok(Self { handle, name: cfg.name.clone(), running: true });
                }
                ERROR_ALREADY_EXISTS if !replaced => {
                    tracing::info!(name = cfg.name, "stopping stale ETW session");
                    replaced = true;
                    Self::stop_by_name(&cfg.name)?;
                }
                ERROR_INVALID_PARAMETER if ms_flush => ms_flush = false,
                other => return Err(EtwError::from_status("StartTraceW", other)),
            }
        }
    }

    /// Stops a session by name (no handle needed), returning its final counters.
    pub fn stop_by_name(name: &str) -> Result<SessionStats, EtwError> {
        control(CONTROLTRACE_HANDLE::default(), Some(name), EVENT_TRACE_CONTROL_STOP)
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Enables a provider with its standard subscription.
    pub fn enable(&self, provider: Provider) -> Result<(), EtwError> {
        let s = provider.subscription();
        self.enable_with(provider.guid(), s.level, s.keywords, s.event_ids)
    }

    /// Enables a provider. A non-empty `event_ids` is applied as an in-provider allow list.
    pub fn enable_with(
        &self,
        provider: u128,
        level: u8,
        keywords: u64,
        event_ids: &[u16],
    ) -> Result<(), EtwError> {
        let guid = GUID::from_u128(provider);
        // EVENT_FILTER_EVENT_ID as u16 words: { FilterIn: TRUE, Reserved: 0 }, Count, Events[Count].
        let count = u16::try_from(event_ids.len()).expect("fewer than 65536 event IDs");
        let filter: Vec<u16> = [1, count].into_iter().chain(event_ids.iter().copied()).collect();
        let mut descriptor = EVENT_FILTER_DESCRIPTOR {
            Ptr: filter.as_ptr() as u64,
            Size: u32::try_from(filter.len() * 2).expect("small filter"),
            Type: EVENT_FILTER_TYPE_EVENT_ID,
        };
        let params = ENABLE_TRACE_PARAMETERS {
            Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
            EnableFilterDesc: &raw mut descriptor,
            FilterDescCount: u32::from(!event_ids.is_empty()),
            ..Default::default()
        };
        // SAFETY: `guid`, `params`, `descriptor` and `filter` all outlive this synchronous call.
        let status = unsafe {
            EnableTraceEx2(
                self.handle,
                &raw const guid,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                level,
                keywords,
                0,
                0,
                Some(&raw const params),
            )
        };
        EtwError::check("EnableTraceEx2(enable)", status)
    }

    /// Asks an enabled provider to log its current state (e.g. DXGI `SwapChain` `DC_Start` rundown).
    pub fn capture_state(&self, provider: u128, level: u8, keywords: u64) -> Result<(), EtwError> {
        let guid = GUID::from_u128(provider);
        // SAFETY: `guid` outlives this synchronous call; no parameters are passed.
        let status = unsafe {
            EnableTraceEx2(
                self.handle,
                &raw const guid,
                EVENT_CONTROL_CODE_CAPTURE_STATE.0,
                level,
                keywords,
                0,
                0,
                None,
            )
        };
        EtwError::check("EnableTraceEx2(capture state)", status)
    }

    pub fn stats(&self) -> Result<SessionStats, EtwError> {
        control(self.handle, None, EVENT_TRACE_CONTROL_QUERY)
    }

    pub fn stop(mut self) -> Result<SessionStats, EtwError> {
        self.running = false;
        control(self.handle, None, EVENT_TRACE_CONTROL_STOP)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.running
            && let Err(e) = control(self.handle, None, EVENT_TRACE_CONTROL_STOP)
        {
            tracing::warn!(name = self.name, "stopping ETW session failed: {e}");
        }
    }
}

fn control(
    handle: CONTROLTRACE_HANDLE,
    name: Option<&str>,
    code: EVENT_TRACE_CONTROL,
) -> Result<SessionStats, EtwError> {
    // ETW writes the session (and file) name back into the buffer, so leave room for the longest.
    let mut props = Properties::with_capacity(1024, 1024);
    let name = name.map(wide);
    let name_ptr = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    // SAFETY: `props` is a correctly sized properties buffer; `name_ptr` is null or NUL-terminated.
    let status: WIN32_ERROR = unsafe { ControlTraceW(handle, name_ptr, props.as_mut_ptr(), code) };
    EtwError::check("ControlTraceW", status)?;
    Ok(props.stats())
}

/// An `EVENT_TRACE_PROPERTIES` followed by space for the logger and log-file names, 8-byte aligned.
struct Properties {
    buf: Vec<u64>,
}

impl Properties {
    const HEADER: usize = size_of::<EVENT_TRACE_PROPERTIES>();

    fn new(name: &str, log_file: Option<&Path>) -> Self {
        let file = log_file.map(|p| wide(&p.to_string_lossy()));
        let mut props =
            Self::with_capacity(name.encode_utf16().count() + 1, file.as_ref().map_or(0, Vec::len));
        if let Some(file) = file {
            let offset = props.header().LogFileNameOffset as usize;
            props.tail_mut(offset)[..file.len()].copy_from_slice(&file);
        }
        props
    }

    /// Room for `name_chars` and `file_chars` UTF-16 units (each including its NUL).
    fn with_capacity(name_chars: usize, file_chars: usize) -> Self {
        let total = Self::HEADER + 2 * (name_chars + file_chars);
        let mut props = Self { buf: vec![0; total.div_ceil(8)] };
        let header = props.header_mut();
        header.Wnode.BufferSize = u32::try_from(total).expect("small properties buffer");
        header.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        header.LoggerNameOffset = u32::try_from(Self::HEADER).expect("small header");
        if file_chars > 0 {
            header.LogFileNameOffset = u32::try_from(Self::HEADER + 2 * name_chars).expect("small buffer");
        }
        props
    }

    fn configure(&mut self, cfg: &SessionConfig, ms_flush: bool) {
        let is_file = cfg.log_file.is_some();
        let h = self.header_mut();
        h.Wnode.ClientContext = CLOCK_QPC;
        h.BufferSize = cfg.buffer_kb;
        h.MinimumBuffers = cfg.min_buffers;
        h.MaximumBuffers = cfg.max_buffers;
        h.LogFileMode = if is_file { EVENT_TRACE_FILE_MODE_SEQUENTIAL } else { EVENT_TRACE_REAL_TIME_MODE };
        if ms_flush {
            h.LogFileMode |= EVENT_TRACE_USE_MS_FLUSH_TIMER;
            h.FlushTimer = u32::try_from(cfg.flush.as_millis()).unwrap_or(u32::MAX).max(1);
        } else {
            h.FlushTimer = u32::try_from(cfg.flush.as_secs()).unwrap_or(u32::MAX).max(1);
        }
    }

    fn header(&self) -> &EVENT_TRACE_PROPERTIES {
        // SAFETY: the buffer is at least HEADER bytes, 8-byte aligned (as the struct requires), and the
        // struct is plain old data for which any bit pattern, including all zeros, is valid.
        unsafe { &*self.buf.as_ptr().cast::<EVENT_TRACE_PROPERTIES>() }
    }

    fn header_mut(&mut self) -> &mut EVENT_TRACE_PROPERTIES {
        // SAFETY: as in `header`, and `&mut self` guarantees exclusive access.
        unsafe { &mut *self.buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>() }
    }

    /// The UTF-16 region starting `byte_offset` bytes into the buffer.
    fn tail_mut(&mut self, byte_offset: usize) -> &mut [u16] {
        let words = self.buf.len() * 4;
        // SAFETY: u16 has weaker alignment than u64 and the slice covers exactly the buffer's bytes.
        let all = unsafe { std::slice::from_raw_parts_mut(self.buf.as_mut_ptr().cast::<u16>(), words) };
        &mut all[byte_offset / 2..]
    }

    fn as_mut_ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.buf.as_mut_ptr().cast()
    }

    fn stats(&self) -> SessionStats {
        let h = self.header();
        SessionStats {
            events_lost: h.EventsLost,
            buffers_written: h.BuffersWritten,
            log_buffers_lost: h.LogBuffersLost,
            realtime_buffers_lost: h.RealTimeBuffersLost,
        }
    }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_layout_leaves_room_for_names() {
        let p = Properties::new("autogamma", Some(Path::new(r"C:\t\x.etl")));
        let h = p.header();
        assert_eq!(h.LoggerNameOffset as usize, Properties::HEADER);
        assert_eq!(h.LogFileNameOffset as usize, Properties::HEADER + 2 * 10);
        assert!(h.Wnode.BufferSize as usize >= Properties::HEADER + 2 * (10 + 11));
        assert!(p.buf.len() * 8 >= h.Wnode.BufferSize as usize);
    }

    #[test]
    fn realtime_config_uses_millisecond_flush() {
        let mut p = Properties::new("x", None);
        p.configure(&SessionConfig::realtime("x"), true);
        let h = p.header();
        assert_eq!(h.LogFileMode, EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_USE_MS_FLUSH_TIMER);
        assert_eq!(h.FlushTimer, 100);
        assert_eq!(h.LogFileNameOffset, 0);
    }
}
