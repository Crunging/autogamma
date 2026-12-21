use autogamma_core::decode::Provider;
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_SUCCESS, ERROR_WMI_INSTANCE_NOT_FOUND, WIN32_ERROR,
};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, ControlTraceW, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2,
    EVENT_CONTROL_CODE_CAPTURE_STATE, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_FILTER_DESCRIPTOR,
    EVENT_FILTER_TYPE_EVENT_ID, EVENT_TRACE_CONTROL, EVENT_TRACE_CONTROL_QUERY, EVENT_TRACE_CONTROL_STOP,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, StartTraceW, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount};
use windows::core::{GUID, PCWSTR};

use crate::EtwError;

/// `FlushTimer` is in milliseconds (Windows 8+). Not in the `windows` crate's metadata.
const EVENT_TRACE_USE_MS_FLUSH_TIMER: u32 = 0x0000_0010;
/// `Wnode.ClientContext`: stamp events with raw QPC.
const CLOCK_QPC: u32 = 1;
const BUFFER_KB: u32 = 64;
/// ETW reserves at least two buffers per logical processor whatever this asks for.
const MIN_BUFFERS: u32 = 4;
/// How many buffers ETW may add to those it reserves while the consumer falls behind: 4 MiB.
const BURST_BUFFERS: u32 = 64;
/// How often partly filled buffers are flushed: the floor on delivery latency for quiet providers.
const FLUSH_MS: u32 = 100;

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
    /// Starts a real-time session `name`, replacing a stale one with the same name (left behind by a
    /// crash).
    pub fn start(name: &str) -> Result<Self, EtwError> {
        let mut replaced = false;
        loop {
            let mut props = Properties::new(name);
            let mut handle = CONTROLTRACE_HANDLE::default();
            let wide_name = wide(name);
            // SAFETY: `handle` is a valid out pointer, `wide_name` is NUL-terminated, and `props` is a
            // correctly sized EVENT_TRACE_PROPERTIES buffer with room for the session name.
            let status =
                unsafe { StartTraceW(&raw mut handle, PCWSTR(wide_name.as_ptr()), props.as_mut_ptr()) };
            match status {
                ERROR_SUCCESS => {
                    tracing::debug!(name, "ETW session started");
                    return Ok(Self { handle, name: name.to_owned(), running: true });
                }
                ERROR_ALREADY_EXISTS if !replaced => {
                    tracing::info!(name, "stopping stale ETW session");
                    replaced = true;
                    stale_gone(Self::stop_by_name(name))?;
                }
                other => return Err(EtwError::from_status("StartTraceW", other)),
            }
        }
    }

    /// Stops a session by name (no handle needed).
    fn stop_by_name(name: &str) -> Result<SessionStats, EtwError> {
        control(CONTROLTRACE_HANDLE::default(), Some(name), EVENT_TRACE_CONTROL_STOP)
    }

    /// Enables a provider with its standard subscription. A non-empty event-ID list is applied as an
    /// in-provider allow list.
    pub fn enable(&self, provider: Provider) -> Result<(), EtwError> {
        let s = provider.subscription();
        let (level, keywords, event_ids) = (s.level, s.keywords, s.event_ids);
        let guid = GUID::from_u128(provider.guid());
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

/// Stopping a stale session did its job if the session is gone: it may have stopped by itself since
/// starting this one found it, its owner exiting.
fn stale_gone(stopped: Result<SessionStats, EtwError>) -> Result<(), EtwError> {
    match stopped {
        Err(EtwError::Win32 { source, .. }) if source.code() == ERROR_WMI_INSTANCE_NOT_FOUND.to_hresult() => {
            Ok(())
        }
        stopped => stopped.map(drop),
    }
}

/// The most buffers a session may have on a machine with `processors` logical processors. ETW reserves
/// two per processor, and raises a maximum below that to it: a fixed maximum would leave nothing for
/// bursts with 32 processors.
const fn max_buffers(processors: u32) -> u32 {
    2 * processors + BURST_BUFFERS
}

/// An `EVENT_TRACE_PROPERTIES` followed by space for the logger and log-file names, 8-byte aligned.
struct Properties {
    buf: Vec<u64>,
}

impl Properties {
    const HEADER: usize = size_of::<EVENT_TRACE_PROPERTIES>();

    /// The properties of real-time session `name`.
    fn new(name: &str) -> Self {
        let mut props = Self::with_capacity(name.encode_utf16().count() + 1, 0);
        // SAFETY: no preconditions. It returns 0 on failure, which leaves only the burst buffers.
        let processors = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        let h = props.header_mut();
        h.Wnode.ClientContext = CLOCK_QPC;
        h.BufferSize = BUFFER_KB;
        h.MinimumBuffers = MIN_BUFFERS;
        h.MaximumBuffers = max_buffers(processors);
        h.LogFileMode = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_USE_MS_FLUSH_TIMER;
        h.FlushTimer = FLUSH_MS;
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

    fn header(&self) -> &EVENT_TRACE_PROPERTIES {
        // SAFETY: the buffer is at least HEADER bytes, 8-byte aligned (as the struct requires), and the
        // struct is plain old data for which any bit pattern, including all zeros, is valid.
        unsafe { &*self.buf.as_ptr().cast::<EVENT_TRACE_PROPERTIES>() }
    }

    fn header_mut(&mut self) -> &mut EVENT_TRACE_PROPERTIES {
        // SAFETY: as in `header`, and `&mut self` guarantees exclusive access.
        unsafe { &mut *self.buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>() }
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
    fn properties_layout_leaves_room_for_the_name() {
        let p = Properties::new("autogamma");
        let h = p.header();
        assert_eq!(h.LoggerNameOffset as usize, Properties::HEADER);
        assert!(h.Wnode.BufferSize as usize >= Properties::HEADER + 2 * 10);
        assert!(p.buf.len() * 8 >= h.Wnode.BufferSize as usize);
        assert_eq!(h.LogFileNameOffset, 0, "a real-time session has no log file");
    }

    #[test]
    fn a_stale_session_that_stopped_by_itself_meanwhile_is_gone() {
        assert!(stale_gone(Ok(SessionStats::default())).is_ok());
        assert!(
            stale_gone(Err(EtwError::from_status("ControlTraceW", ERROR_WMI_INSTANCE_NOT_FOUND))).is_ok()
        );
        assert!(matches!(stale_gone(Err(EtwError::AccessDenied)), Err(EtwError::AccessDenied)));
    }

    #[test]
    fn every_machine_keeps_buffers_for_bursts_beyond_those_etw_reserves() {
        for processors in [1, 8, 32, 128] {
            assert!(max_buffers(processors) >= 2 * processors + 64, "{processors} logical processors");
        }
    }
}
