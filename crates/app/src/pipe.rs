//! The local named pipe between the service (server, session 0) and the tray (client).
//!
//! One-way: the service streams [`ServerMessage`]s; the tray never sends anything. Hardening:
//!
//! - The DACL gives interactive users read access only, so they cannot create rogue instances of the
//!   pipe once the service owns the name; remote clients are rejected outright.
//! - The service creates the first instance with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so it fails loudly
//!   instead of joining a squatter's pipe.
//! - The client checks the server runs in session 0 (only services can) and connects at
//!   identification-only impersonation level, so a squatter learns nothing about the user.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Duration;

use autogamma_core::protocol::{PROTOCOL_VERSION, ProtocolError, ServerMessage, read_message, write_message};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_OUTBOUND, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerSessionId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::core::{HSTRING, PCWSTR};

use crate::pump::Hub;

pub const PIPE_NAME: &str = r"\\.\pipe\autogamma";

/// Protected DACL: SYSTEM and Administrators full control, interactive users read-only.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;IU)";
const OUT_BUFFER: u32 = 64 * 1024;
/// At most this many clients at once (trays of signed-in users, `inspect` windows). Each costs a thread
/// and a queue in a `LocalSystem` service, so an unprivileged process must not open them without bound.
const MAX_INSTANCES: u32 = 16;

/// Serves hub subscriptions to pipe clients until dropped.
#[derive(Debug)]
pub struct PipeServer {
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl PipeServer {
    pub fn start(hub: Arc<Hub>, service_version: &'static str) -> io::Result<Self> {
        let first = create_instance(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("pipe-accept".into())
                .spawn(move || accept_loop(first, &hub, service_version, &stop))?
        };
        tracing::info!(pipe = PIPE_NAME, "pipe server listening");
        Ok(Self { stop, accept: Some(accept) })
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking ConnectNamedPipe with a throwaway connection of our own.
        let woke = open_client().is_ok();
        if let Some(accept) = self.accept.take()
            && woke
        {
            let _ = accept.join();
        }
    }
}

fn accept_loop(first: OwnedHandle, hub: &Arc<Hub>, version: &'static str, stop: &AtomicBool) {
    let mut next = Some(first);
    let mut full = false;
    while !stop.load(Ordering::SeqCst) {
        let pipe = match next.take().map_or_else(|| create_instance(false), Ok) {
            Ok(pipe) => {
                full = false;
                pipe
            }
            // Every instance is taken: wait for a client to leave.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0.cast_signed()) => {
                if !full {
                    tracing::warn!("{MAX_INSTANCES} clients connected; not accepting more until one leaves");
                    full = true;
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            Err(e) => {
                tracing::error!("creating pipe instance: {e}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let handle = HANDLE(pipe.as_raw_handle());
        // SAFETY: `handle` is a pipe instance we own; synchronous mode, so no OVERLAPPED.
        match unsafe { ConnectNamedPipe(handle, None) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            Err(e) => {
                tracing::warn!("accepting pipe client: {e}");
                continue;
            }
        }
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let rx = hub.subscribe();
        let spawned = std::thread::Builder::new()
            .name("pipe-client".into())
            .spawn(move || serve(File::from(pipe), &rx, version));
        if let Err(e) = spawned {
            tracing::error!("spawning pipe client thread: {e}");
        }
    }
}

fn serve(pipe: File, rx: &Receiver<ServerMessage>, version: &str) {
    let mut out = BufWriter::with_capacity(OUT_BUFFER as usize, pipe);
    let hello = ServerMessage::Hello { protocol: PROTOCOL_VERSION, service_version: version.to_owned() };
    let result = (|| -> Result<(), ProtocolError> {
        write_message(&mut out, &hello)?;
        // Ends when the hub drops this subscriber (backlog overflow, shutdown) or the client leaves.
        while let Ok(message) = rx.recv() {
            write_message(&mut out, &message)?;
            for message in rx.try_iter() {
                write_message(&mut out, &message)?;
            }
            out.flush()?;
        }
        Ok(())
    })();
    match result {
        Ok(()) | Err(ProtocolError::Closed) => tracing::debug!("pipe client finished"),
        Err(ProtocolError::Io(e)) if is_disconnect(&e) => tracing::debug!("pipe client disconnected"),
        Err(e) => tracing::warn!("pipe client ended: {e}"),
    }
}

fn is_disconnect(e: &io::Error) -> bool {
    // ERROR_BROKEN_PIPE (109), ERROR_NO_DATA (232): the client closed its end.
    matches!(e.raw_os_error(), Some(109 | 232)) || e.kind() == io::ErrorKind::BrokenPipe
}

fn create_instance(first: bool) -> io::Result<OwnedHandle> {
    let descriptor = SecurityDescriptor::from_sddl(PIPE_SDDL)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: crate::win::size_u32::<SECURITY_ATTRIBUTES>(),
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    let mut open_mode = PIPE_ACCESS_OUTBOUND;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: the name is a valid string, `attributes` and its descriptor outlive the call.
    let handle = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(PIPE_NAME),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            MAX_INSTANCES,
            OUT_BUFFER,
            0,
            0,
            Some(&raw const attributes),
        )
    };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh handle we exclusively own.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// A self-relative security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid SDDL string; `descriptor` receives a LocalAlloc'd buffer we free on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &raw mut descriptor,
                None,
            )
        }?;
        Ok(Self(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW with LocalAlloc.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("the autogamma service is not running")]
    NotRunning,
    #[error("the pipe is served by a process in session {0}, not by the autogamma service; refusing it")]
    Impostor(u32),
    #[error("the service speaks protocol {theirs}, this app {ours}; reinstall to update both")]
    VersionMismatch { ours: u16, theirs: u16 },
    #[error("the service did not introduce itself")]
    NoHello,
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A verified connection to the service.
#[derive(Debug)]
pub struct Link {
    reader: BufReader<File>,
    pub service_version: String,
}

impl Link {
    /// Connects, checks the server really is the service, and reads its greeting.
    pub fn connect() -> Result<Self, LinkError> {
        let pipe = open_client()?;
        let mut session = u32::MAX;
        // SAFETY: `pipe` is a valid pipe handle; `session` is a valid out pointer.
        unsafe { GetNamedPipeServerSessionId(HANDLE(pipe.as_raw_handle()), &raw mut session) }
            .map_err(io::Error::from)?;
        if session != 0 {
            return Err(LinkError::Impostor(session));
        }
        let mut reader = BufReader::with_capacity(OUT_BUFFER as usize, File::from(pipe));
        match read_message(&mut reader)? {
            ServerMessage::Hello { protocol, service_version } if protocol == PROTOCOL_VERSION => {
                Ok(Self { reader, service_version })
            }
            ServerMessage::Hello { protocol, .. } => {
                Err(LinkError::VersionMismatch { ours: PROTOCOL_VERSION, theirs: protocol })
            }
            _ => Err(LinkError::NoHello),
        }
    }

    /// The next message; blocks. `Err(Closed)` when the service goes away.
    pub fn receive(&mut self) -> Result<ServerMessage, ProtocolError> {
        read_message(&mut self.reader)
    }
}

fn open_client() -> Result<OwnedHandle, LinkError> {
    let name = HSTRING::from(PIPE_NAME);
    for _ in 0..5 {
        // SAFETY: valid name; read-only, no sharing, identification-level impersonation only.
        let opened = unsafe {
            CreateFileW(
                &name,
                GENERIC_READ.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0),
                None,
            )
        };
        match opened {
            // SAFETY: a fresh handle we exclusively own.
            Ok(handle) => return Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) }),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Err(LinkError::NotRunning),
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                // Every instance is mid-handshake; the service creates the next one right away.
                // SAFETY: valid name.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), 2_000) };
            }
            Err(e) => return Err(io::Error::from(e).into()),
        }
    }
    Err(io::Error::from(io::ErrorKind::TimedOut).into())
}
