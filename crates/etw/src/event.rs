use autogamma_core::decode::{PointerSize, Provider, RawEvent};
use autogamma_core::{MonoTime, Pid};
use windows::Win32::System::Diagnostics::Etw::{
    EVENT_HEADER_FLAG_32_BIT_HEADER, EVENT_HEADER_FLAG_64_BIT_HEADER, EVENT_RECORD,
};

/// A borrowed, safe view of one delivered event. Valid only inside the consumer callback.
#[derive(Clone, Copy, Debug)]
pub struct EventRecord<'a> {
    provider: u128,
    id: u16,
    version: u8,
    task: u16,
    opcode: u8,
    pid: u32,
    tid: u32,
    flags: u16,
    time: MonoTime,
    data: &'a [u8],
}

impl<'a> EventRecord<'a> {
    /// # Safety
    /// `record` must be a record ETW delivered to the current callback: its `UserData` points to
    /// `UserDataLength` readable bytes for the lifetime `'a`.
    pub(crate) unsafe fn from_raw(record: &'a EVENT_RECORD, qpc_frequency: u64) -> Self {
        let header = &record.EventHeader;
        let len = usize::from(record.UserDataLength);
        let data = if len == 0 || record.UserData.is_null() {
            &[][..]
        } else {
            // SAFETY: guaranteed by the caller (ETW owns the buffer for the duration of the callback).
            unsafe { std::slice::from_raw_parts(record.UserData.cast::<u8>(), len) }
        };
        Self {
            provider: header.ProviderId.to_u128(),
            id: header.EventDescriptor.Id,
            version: header.EventDescriptor.Version,
            task: header.EventDescriptor.Task,
            opcode: header.EventDescriptor.Opcode,
            pid: header.ProcessId,
            tid: header.ThreadId,
            flags: header.Flags,
            // Raw QPC because the session uses ClientContext = 1 and the consumer
            // PROCESS_TRACE_MODE_RAW_TIMESTAMP.
            time: MonoTime::from_qpc(header.TimeStamp.unsigned_abs(), qpc_frequency),
            data,
        }
    }

    #[must_use]
    pub const fn provider_guid(&self) -> u128 {
        self.provider
    }

    #[must_use]
    pub const fn id(&self) -> u16 {
        self.id
    }

    #[must_use]
    pub const fn version(&self) -> u8 {
        self.version
    }

    /// Process that logged the event (event header, not a process query).
    #[must_use]
    pub const fn pid(&self) -> Pid {
        Pid(self.pid)
    }

    #[must_use]
    pub const fn tid(&self) -> u32 {
        self.tid
    }

    #[must_use]
    pub const fn time(&self) -> MonoTime {
        self.time
    }

    #[must_use]
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Pointer width of the logging process.
    #[must_use]
    pub fn pointer_size(&self) -> PointerSize {
        let flags = u32::from(self.flags);
        if flags & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 {
            PointerSize::Four
        } else if flags & EVENT_HEADER_FLAG_64_BIT_HEADER != 0 || cfg!(target_pointer_width = "64") {
            PointerSize::Eight
        } else {
            PointerSize::Four
        }
    }

    /// The decoder input, if the event comes from a provider the core crate understands.
    #[must_use]
    pub fn as_raw_event(&self) -> Option<RawEvent<'a>> {
        Some(RawEvent {
            provider: Provider::from_guid(self.provider)?,
            id: self.id,
            version: self.version,
            task: self.task,
            opcode: self.opcode,
            pid: self.pid(),
            tid: self.tid,
            pointer_size: self.pointer_size(),
            data: self.data,
        })
    }
}
