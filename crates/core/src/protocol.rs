//! The service → client wire protocol.
//!
//! A client connects, receives [`ServerMessage::Hello`], then a [`ServerMessage::Snapshot`] of the
//! service's state, then a stream of [`ServerMessage::Event`]s that apply on top of it (already
//! compacted by the service), with [`ServerMessage::Video`] reports among them. Frames are a
//! little-endian `u32` length followed by a postcard body.
//!
//! Postcard is positional: a field added to any type in a message would shift everything after it. New
//! information goes in a new variant at the end of [`ServerMessage`], so recordings of older streams
//! still decode, and [`PROTOCOL_VERSION`] goes up, so an older client meeting a newer service stops at
//! the greeting instead of failing on the first message it has no variant for.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::video::VideoDecoded;
use crate::{PresentationState, Stamped};

/// Bumped on any incompatible change to [`ServerMessage`] or the types inside it. 2: [`ServerMessage::Video`].
pub const PROTOCOL_VERSION: u16 = 2;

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
    /// A process decoded video lately. Not part of the state: the client keeps what it needs.
    Video(VideoDecoded),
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
    use crate::video::VideoDepth;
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
            ServerMessage::Video(VideoDecoded {
                time: MonoTime::from_ticks(7),
                pid: Pid(8176),
                depth: VideoDepth::PossiblyHdr,
            }),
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
    fn variants_keep_their_places_so_older_recordings_still_decode() {
        let tag = |m: &ServerMessage| postcard::to_stdvec(m).unwrap()[0];
        assert_eq!(tag(&ServerMessage::Hello { protocol: 1, service_version: String::new() }), 0);
        assert_eq!(tag(&ServerMessage::Snapshot(Box::default())), 1);
        let exit = Stamped::new(MonoTime::from_ticks(5), Observation::ProcessExited { pid: Pid(3) });
        assert_eq!(tag(&ServerMessage::Event(exit)), 2);
        assert_eq!(tag(&ServerMessage::Health(Health::default())), 3);
        let video = VideoDecoded { time: MonoTime::default(), pid: Pid(1), depth: VideoDepth::EightBit };
        assert_eq!(tag(&ServerMessage::Video(video)), 4);
        // A protocol 1 frame, as `inspect --record` saved them: a process exit at tick 5.
        let recorded = [2u8, 5, 8, 3];
        assert_eq!(postcard::from_bytes::<ServerMessage>(&recorded).unwrap(), ServerMessage::Event(exit));
    }

    #[test]
    fn oversized_frames_are_rejected_before_allocating() {
        let wire = u32::MAX.to_le_bytes();
        assert!(matches!(read_message(&mut wire.as_slice()), Err(ProtocolError::TooLarge(_))));
    }
}
