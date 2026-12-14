use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, EVENT_RECORD, EVENT_TRACE_LOGFILEW, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_RAW_TIMESTAMP, PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, ProcessTrace,
};
use windows::core::PWSTR;

use crate::session::wide;
use crate::{EtwError, EventRecord, qpc_frequency};

/// `(TRACEHANDLE)INVALID_HANDLE_VALUE`, what `OpenTraceW` returns on failure in 64-bit processes.
const INVALID_PROCESSTRACE_HANDLE: u64 = u64::MAX;
/// `CloseTrace` while `ProcessTrace` is still draining buffers.
const ERROR_CTX_CLOSE_PENDING: WIN32_ERROR = WIN32_ERROR(7007);

/// Why a real-time consumer stopped delivering events before it was closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsumerFailure {
    /// `ProcessTrace` returned: the session was stopped from outside, or broke.
    Ended(WIN32_ERROR),
    /// The callback panicked. Every later event is dropped.
    Panicked(String),
}

impl fmt::Display for ConsumerFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended(status) if *status == ERROR_SUCCESS => f.write_str("event processing ended"),
            Self::Ended(status) => {
                write!(f, "event processing ended: {}", windows::core::Error::from(*status))
            }
            Self::Panicked(message) => write!(f, "event callback panicked: {message}"),
        }
    }
}

/// Called once, on the consumer thread, when a consumer fails.
type OnFailure = Arc<dyn Fn(ConsumerFailure) + Send + Sync>;

/// A real-time consumer delivering events on its own thread. Closed on drop.
pub struct Consumer {
    handle: PROCESSTRACE_HANDLE,
    thread: Option<JoinHandle<()>>,
    attached: Arc<Latch>,
    /// Set before closing, so the consumer thread can tell its own shutdown from a failure.
    closing: Arc<AtomicBool>,
}

impl fmt::Debug for Consumer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Consumer").field("handle", &self.handle.Value).finish_non_exhaustive()
    }
}

impl Consumer {
    /// Attaches to the running real-time session `session` and calls `callback` for every event.
    ///
    /// `on_failure` hears, once, if events stop flowing before the consumer is dropped: the
    /// session ended under it, or `callback` panicked. A panicking callback is caught (unwinding
    /// into ETW would abort the process); the consumer then drops all further events.
    pub fn realtime<F, G>(session: &str, callback: F, on_failure: G) -> Result<Self, EtwError>
    where
        F: FnMut(&EventRecord<'_>) + Send + 'static,
        G: Fn(ConsumerFailure) + Send + Sync + 'static,
    {
        let attached = Arc::new(Latch::default());
        let closing = Arc::new(AtomicBool::new(false));
        let on_failure: OnFailure = Arc::new(on_failure);
        let name = wide(session);
        let ctx = Box::into_raw(Box::new(Context {
            callback,
            qpc_frequency: qpc_frequency(),
            attached: attached.clone(),
            failed: false,
            on_failure: Some(Arc::clone(&on_failure)),
        }));
        let mut logfile = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(name.as_ptr().cast_mut()),
            Context: ctx.cast(),
            ..Default::default()
        };
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
        logfile.Anonymous2.EventRecordCallback = Some(on_event::<F>);
        logfile.BufferCallback = Some(on_buffer::<F>);

        let handle = match open(&mut logfile) {
            Ok(handle) => handle,
            Err(e) => {
                // SAFETY: OpenTraceW failed, so ETW never saw `ctx`; reclaim the box we leaked above.
                drop(unsafe { Box::from_raw(ctx) });
                return Err(e);
            }
        };

        let raw = ctx;
        let ctx = ContextPtr(ctx);
        let closed = Arc::clone(&closing);
        let spawned = std::thread::Builder::new().name("etw-consumer".into()).spawn(move || {
            let ctx = ctx;
            // SAFETY: `handle` came from OpenTraceW and is closed only after this thread is joined.
            let status = unsafe { ProcessTrace(&[handle], None, None) };
            // SAFETY: ProcessTrace has returned, so no callback can touch the context again.
            drop(unsafe { Box::from_raw(ctx.0) });
            if closed.load(Ordering::Acquire) {
                return;
            }
            tracing::error!(
                "ProcessTrace returned while still in use: {}",
                windows::core::Error::from(status)
            );
            report(&on_failure, ConsumerFailure::Ended(status));
        });
        match spawned {
            Ok(thread) => Ok(Self { handle, thread: Some(thread), attached, closing }),
            Err(e) => {
                // SAFETY: `handle` is valid and no ProcessTrace call is using it.
                let _ = unsafe { CloseTrace(handle) };
                // SAFETY: the thread never ran, so no callback ever saw the context, and the closure that
                // carried it was dropped without freeing it.
                drop(unsafe { Box::from_raw(raw) });
                Err(EtwError::Win32 { call: "spawn consumer thread", source: windows::core::Error::from(e) })
            }
        }
    }

    /// Replays an `.etl` file synchronously, returning once every event was delivered.
    pub fn replay_file<F>(path: &Path, callback: F) -> Result<(), EtwError>
    where
        F: FnMut(&EventRecord<'_>),
    {
        let file = wide(&path.to_string_lossy());
        let mut ctx =
            Context { callback, qpc_frequency: 1, attached: Arc::default(), failed: false, on_failure: None };
        let mut logfile = EVENT_TRACE_LOGFILEW {
            LogFileName: PWSTR(file.as_ptr().cast_mut()),
            Context: (&raw mut ctx).cast(),
            ..Default::default()
        };
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
        logfile.Anonymous2.EventRecordCallback = Some(on_event::<F>);
        let handle = open(&mut logfile)?;
        // The session that wrote the file stamped events with QPC; its frequency is in the header.
        ctx.qpc_frequency = u64::try_from(logfile.LogfileHeader.PerfFreq).unwrap_or(0).max(1);
        // SAFETY: `handle` is valid; `ctx` lives on this stack frame until after ProcessTrace returns.
        let status = unsafe { ProcessTrace(&[handle], None, None) };
        // SAFETY: `handle` is valid and processing has finished.
        let _ = unsafe { CloseTrace(handle) };
        EtwError::check("ProcessTrace", status)
    }

    /// Waits until the first buffer or event arrives, which proves the consumer is connected (needed
    /// before requesting rundown, or the rundown events could go to a session nobody reads yet).
    #[must_use]
    pub fn wait_attached(&self, timeout: Duration) -> bool {
        self.attached.wait(timeout)
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        // SAFETY: `handle` came from OpenTraceW and is closed exactly once, here.
        let status = unsafe { CloseTrace(self.handle) };
        if status != ERROR_SUCCESS && status != ERROR_CTX_CLOSE_PENDING {
            tracing::warn!("CloseTrace: {}", windows::core::Error::from(status));
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("ETW consumer thread panicked");
        }
    }
}

fn open(logfile: &mut EVENT_TRACE_LOGFILEW) -> Result<PROCESSTRACE_HANDLE, EtwError> {
    // SAFETY: `logfile` is fully initialized and its name pointers outlive the call.
    let handle = unsafe { OpenTraceW(logfile) };
    if handle.Value == INVALID_PROCESSTRACE_HANDLE {
        // SAFETY: reads the calling thread's last-error value, set by the failed OpenTraceW.
        let status = unsafe { GetLastError() };
        return Err(EtwError::from_status("OpenTraceW", status));
    }
    Ok(handle)
}

struct Context<F> {
    callback: F,
    qpc_frequency: u64,
    attached: Arc<Latch>,
    failed: bool,
    /// `None` when replaying a file, where a panic simply ends the replay early.
    on_failure: Option<OnFailure>,
}

/// Calls `on_failure` without letting a panic in it unwind into ETW.
fn report(on_failure: &OnFailure, failure: ConsumerFailure) {
    if catch_unwind(AssertUnwindSafe(|| on_failure(failure))).is_err() {
        tracing::error!("ETW consumer failure handler panicked");
    }
}

/// Moves the context pointer onto the consumer thread.
struct ContextPtr<F>(*mut Context<F>);

// SAFETY: the context is only ever accessed from the consumer thread (via ETW callbacks running on the
// thread that called ProcessTrace), and `F: Send`.
unsafe impl<F: Send> Send for ContextPtr<F> {}

unsafe extern "system" fn on_event<F: FnMut(&EventRecord<'_>)>(record: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record that lives for the duration of this call.
    let Some(record) = (unsafe { record.as_ref() }) else { return };
    // SAFETY: UserContext is the `Context<F>` registered with OpenTraceW. It outlives ProcessTrace, and
    // ETW invokes callbacks only on the ProcessTrace thread, so this is the sole live reference.
    let ctx = unsafe { &mut *record.UserContext.cast::<Context<F>>() };
    ctx.attached.open();
    if ctx.failed {
        return;
    }
    // SAFETY: the record is the one ETW delivered to this callback.
    let event = unsafe { EventRecord::from_raw(record, ctx.qpc_frequency) };
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| (ctx.callback)(&event))) {
        ctx.failed = true;
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic>");
        tracing::error!("ETW callback panicked; dropping further events: {message}");
        if let Some(on_failure) = &ctx.on_failure {
            report(on_failure, ConsumerFailure::Panicked(message.to_owned()));
        }
    }
}

unsafe extern "system" fn on_buffer<F>(logfile: *mut EVENT_TRACE_LOGFILEW) -> u32 {
    // SAFETY: ETW passes the logfile we registered; its Context is our `Context<F>` (see `on_event`).
    if let Some(logfile) = unsafe { logfile.as_ref() } {
        // SAFETY: as above; only the latch (internally synchronized) is touched.
        let ctx = unsafe { &*logfile.Context.cast::<Context<F>>() };
        ctx.attached.open();
    }
    1 // TRUE: keep processing
}

/// A one-shot gate: closed until `open`, after which `wait` returns immediately.
#[derive(Debug, Default)]
struct Latch {
    open: Mutex<bool>,
    changed: Condvar,
    /// Set once `open` has run, so the per-event call after that is one atomic load, not a lock.
    opened: AtomicBool,
}

impl Latch {
    fn open(&self) {
        if self.opened.load(Ordering::Acquire) {
            return;
        }
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if !*open {
            *open = true;
            self.changed.notify_all();
        }
        self.opened.store(true, Ordering::Release);
    }

    fn wait(&self, timeout: Duration) -> bool {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let (open, _) = self
            .changed
            .wait_timeout_while(open, timeout, |open| !*open)
            .unwrap_or_else(PoisonError::into_inner);
        *open
    }
}
