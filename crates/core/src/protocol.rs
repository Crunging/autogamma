//! The service → client wire protocol.
//!
//! A client connects, receives [`ServerMessage::Hello`], then a [`ServerMessage::Snapshot`] of the
//! service's state, then a stream of [`ServerMessage::Event`]s that apply on top of it (already
//! compacted by the service). Frames are a little-endian `u32` length followed by a postcard body.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{PresentationState, Stamped};

/// Bumped on any incompatible change to [`ServerMessage`] or the types inside it.
pub const PROTOCOL_VERSION: u16 = 1;

/// Snapshots are the largest messages; a few thousand objects is a few hundred KiB.
pub const MAX_FRAME_LEN: usize = 16 << 20;

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ServerMessage {
    Hello {
        protocol: u16,
        service_version: String,
    },
    /// Boxed so the per-event messages queued for each client stay small; serde encodes a box as its
    /// contents, so the wire format is unchanged.
    Snapshot(Box<PresentationState>),
    Event(Stamped),
    Health(Health),
}

/// Service-side counters, sent periodically.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Health {
    pub events: u64,
    pub decode_errors: u64,
    pub events_lost: u64,
    pub buffers_lost: u64,
    pub forwarded: u64,
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("connection closed")]
    Closed,
    #[error("frame of {0} bytes exceeds the {MAX_FRAME_LEN} byte limit")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Malformed(#[from] postcard::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn write_message(w: &mut impl Write, msg: &ServerMessage) -> Result<(), ProtocolError> {
    let body = postcard::to_stdvec(msg)?;
    if body.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::TooLarge(body.len()));
    }
    let len = u32::try_from(body.len()).map_err(|_| ProtocolError::TooLarge(body.len()))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame)?;
    Ok(())
}

pub fn read_message(r: &mut impl Read) -> Result<ServerMessage, ProtocolError> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Err(e) if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe) => {
            return Err(ProtocolError::Closed);
        }
        other => other?,
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(postcard::from_bytes(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MonoTime, Observation, Pid};

    #[test]
    fn frames_round_trip_back_to_back() {
        let msgs = [
            ServerMessage::Hello { protocol: PROTOCOL_VERSION, service_version: "0.1.0".into() },
            ServerMessage::Snapshot(Box::default()),
            ServerMessage::Event(Stamped::new(
                MonoTime::from_ticks(5),
                Observation::ProcessExited { pid: Pid(3) },
            )),
            ServerMessage::Health(Health { events: 10, ..Health::default() }),
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            write_message(&mut wire, m).unwrap();
        }
        let mut r = wire.as_slice();
        for m in &msgs {
            assert_eq!(&read_message(&mut r).unwrap(), m);
        }
        assert!(matches!(read_message(&mut r), Err(ProtocolError::Closed)));
    }

    #[test]
    fn oversized_frames_are_rejected_before_allocating() {
        let wire = u32::MAX.to_le_bytes();
        assert!(matches!(read_message(&mut wire.as_slice()), Err(ProtocolError::TooLarge(_))));
    }
}
