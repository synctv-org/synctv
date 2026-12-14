//! The extended tag headers of Enhanced RTMP (v1 and v2), as a publisher
//! sends them.

use {
    super::errors::{SessionError, SessionErrorValue},
    crate::flv::define::{
        SoundFormat,
        enhanced_video::{
            FRAME_TYPE_COMMAND, FRAME_TYPE_MASK, IS_EX_HEADER, PACKET_TYPE_MASK,
            PACKET_TYPE_METADATA, PACKET_TYPE_MODEX, PACKET_TYPE_MULTITRACK,
        },
    },
};

/// What the extended header of a message states once its extension headers
/// are left out and its default track is taken out.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VideoHeader {
    pub frame_type: u8,
    pub packet_type: u8,
    pub four_cc: [u8; 4],
    /// Where the body of the message starts.
    pub body: usize,
}

pub(crate) fn invalid(reason: impl Into<String>) -> SessionError {
    SessionError {
        value: SessionErrorValue::InvalidEnhancedVideoData(reason.into()),
    }
}

pub(crate) fn invalid_audio(reason: impl Into<String>) -> SessionError {
    SessionError {
        value: SessionErrorValue::InvalidEnhancedAudioData(reason.into()),
    }
}

/// The header of an audio message in the Enhanced RTMP form: the sound format
/// 9, the packet type in the low four bits of its byte, then the FourCC.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AudioHeader {
    pub packet_type: u8,
    pub four_cc: [u8; 4],
}

/// The length of the header of an audio message in the Enhanced RTMP form.
pub(crate) const AUDIO_HEADER_LEN: usize = 5;

/// Reads the header of an audio message in the Enhanced RTMP form, the one
/// Enhanced RTMP publishers send Opus and AAC in. `None` for a message in the
/// classic form.
pub(crate) fn audio_header(message: &[u8]) -> Result<Option<AudioHeader>, SessionError> {
    let Some((flags, rest)) = message.split_first() else {
        return Err(invalid_audio("empty audio message"));
    };
    if flags >> 4 != SoundFormat::EXTENDED as u8 {
        return Ok(None);
    }
    let Some(&four_cc) = rest.first_chunk::<4>() else {
        return Err(invalid_audio(
            "the extended audio header is shorter than the FourCC",
        ));
    };
    Ok(Some(AudioHeader {
        packet_type: flags & PACKET_TYPE_MASK,
        four_cc,
    }))
}

/// Whether the flags of a video message carry the extended header.
#[must_use]
pub(crate) const fn is_enhanced(flags: u8) -> bool {
    flags & IS_EX_HEADER != 0
}

/// Reads the extended header of an enhanced video message. The ModEx
/// extensions are stepped over: the nanosecond offset they carry is below the
/// resolution of the hub's timestamps. A multitrack message is reduced to its
/// default track, the one with the track id 0. The result is `None` for a
/// message that carries nothing for the hub: a command, or tracks without the
/// default one.
pub(crate) fn video_header(message: &[u8]) -> Result<Option<VideoHeader>, SessionError> {
    let (frame_type, packet_type, rest) = after_modex(message)?;

    // A command frame carries a command where its body would be.
    if frame_type == FRAME_TYPE_COMMAND && packet_type != PACKET_TYPE_METADATA {
        return Ok(None);
    }
    if packet_type != PACKET_TYPE_MULTITRACK {
        let (four_cc, after) = split_four_cc(rest, "extended header is shorter than the FourCC")?;
        return Ok(Some(VideoHeader {
            frame_type,
            packet_type,
            four_cc,
            body: message.len() - after.len(),
        }));
    }
    multitrack_header(message, frame_type, rest)
}

/// The frame type, the packet type, and what follows the header of a message
/// once its ModEx extensions are stepped over.
fn after_modex(message: &[u8]) -> Result<(u8, u8, &[u8]), SessionError> {
    let (&flags, mut rest) = message
        .split_first()
        .ok_or_else(|| invalid("empty video message"))?;
    let frame_type = (flags & FRAME_TYPE_MASK) >> 4;
    let mut packet_type = flags & PACKET_TYPE_MASK;

    // Each extension states its length, its data, and the packet type of the
    // message it modifies.
    while packet_type == PACKET_TYPE_MODEX {
        let truncated = || invalid("ModEx header is truncated");
        let (&size_byte, after_size) = rest.split_first().ok_or_else(truncated)?;
        let (size, after_size) = if size_byte == u8::MAX {
            let size = after_size.first_chunk::<2>().ok_or_else(truncated)?;
            (usize::from(u16::from_be_bytes(*size)) + 1, &after_size[2..])
        } else {
            (usize::from(size_byte) + 1, after_size)
        };
        let after_data = after_size
            .get(size..)
            .ok_or_else(|| invalid("ModEx data is truncated"))?;
        let (&next, after_next) = after_data.split_first().ok_or_else(truncated)?;
        packet_type = next & PACKET_TYPE_MASK;
        rest = after_next;
    }

    Ok((frame_type, packet_type, rest))
}

/// The FourCC that starts `data`, and what follows it.
fn split_four_cc<'a>(data: &'a [u8], reason: &str) -> Result<([u8; 4], &'a [u8]), SessionError> {
    let four_cc = data.first_chunk::<4>().ok_or_else(|| invalid(reason))?;
    Ok((*four_cc, &data[4..]))
}

/// The data of a track, and the data of the tracks that follow it.
type TrackAndRest<'a> = (&'a [u8], &'a [u8]);

/// The data of the first track of `data`, and the tracks that follow it. Each
/// track is its id, the length of its data in three bytes, and the data.
fn first_track(data: &[u8]) -> Result<Option<TrackAndRest<'_>>, SessionError> {
    let Some(&[_, size @ ..]) = data.first_chunk::<4>() else {
        return Ok(None);
    };
    let size = usize::from(size[0]) << 16 | usize::from(size[1]) << 8 | usize::from(size[2]);
    let track = data
        .get(4..4 + size)
        .ok_or_else(|| invalid("multitrack track is truncated"))?;
    Ok(Some((track, &data[4 + size..])))
}

/// The data of the track with the id 0 among the tracks of `data`.
fn default_track(mut data: &[u8]) -> Result<Option<&[u8]>, SessionError> {
    loop {
        let Some((track, rest)) = first_track(data)? else {
            return Ok(None);
        };
        if data[0] == 0 {
            return Ok(Some(track));
        }
        data = rest;
    }
}

/// The header of a multitrack message for its default track. The layout of
/// the tracks and their packet type come before the first of them.
fn multitrack_header(
    message: &[u8],
    frame_type: u8,
    rest: &[u8],
) -> Result<Option<VideoHeader>, SessionError> {
    const TRUNCATED: &str = "multitrack header is truncated";
    let (&layout, tracks) = rest.split_first().ok_or_else(|| invalid(TRUNCATED))?;
    let packet_type = layout & PACKET_TYPE_MASK;
    if matches!(packet_type, PACKET_TYPE_MULTITRACK | PACKET_TYPE_MODEX) {
        return Err(invalid("multitrack header states no packet type"));
    }
    let header = |four_cc, track: &[u8]| VideoHeader {
        frame_type,
        packet_type,
        four_cc,
        body: message.len() - track.len(),
    };

    match layout >> 4 {
        // One track: the FourCC, its id, and the track.
        0 => {
            let (four_cc, tracks) = split_four_cc(tracks, TRUNCATED)?;
            let (&track_id, track) = tracks.split_first().ok_or_else(|| invalid(TRUNCATED))?;
            Ok((track_id == 0).then(|| header(four_cc, track)))
        }
        // Many tracks of one codec: the FourCC once, then the tracks.
        1 => {
            let (four_cc, tracks) = split_four_cc(tracks, TRUNCATED)?;
            Ok(default_track(tracks)?.map(|track| header(four_cc, track)))
        }
        // Many tracks that each name their codec.
        2 => {
            let mut tracks = tracks;
            while !tracks.is_empty() {
                let (four_cc, rest) = split_four_cc(tracks, TRUNCATED)?;
                let Some((track, rest)) = first_track(rest)? else {
                    return Ok(None);
                };
                if tracks[4] == 0 {
                    return Ok(Some(header(four_cc, track)));
                }
                tracks = rest;
            }
            Ok(None)
        }
        _ => Err(invalid("multitrack header states an unknown layout")),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::rtmp::session::errors::SessionErrorValue};

    const MODEX: u8 = PACKET_TYPE_MODEX;

    fn header(message: &[u8]) -> Option<VideoHeader> {
        video_header(message).expect("a well-formed message")
    }

    /// The reason a message does not read.
    fn error(message: &[u8]) -> String {
        let Err(SessionError {
            value: SessionErrorValue::InvalidEnhancedVideoData(reason),
        }) = video_header(message)
        else {
            panic!("the message reads: {message:02x?}");
        };
        reason
    }

    fn av1(frame_type: u8, packet_type: u8) -> VideoHeader {
        VideoHeader {
            frame_type,
            packet_type,
            four_cc: *b"av01",
            body: 5,
        }
    }

    #[test]
    fn plain_messages_name_their_codec_and_packet_type() {
        assert_eq!(
            header(&[0x90, b'a', b'v', b'0', b'1', 0x81]),
            Some(av1(1, 0))
        );
        assert_eq!(header(&[0x93, b'a', b'v', b'0', b'1']), Some(av1(1, 3)));
        assert_eq!(
            header(&[0xa1, b'h', b'e', b'v', b'1']),
            Some(VideoHeader {
                frame_type: 2,
                packet_type: 1,
                four_cc: *b"hev1",
                body: 5,
            })
        );
        assert!(is_enhanced(0x90));
        assert!(!is_enhanced(0x17));
    }

    #[test]
    fn modex_extensions_are_stepped_over() {
        // A nanosecond offset of 20 ms, in an extension of three bytes.
        let mut message = vec![0x80 | 1 << 4 | MODEX, 0x02, 0x01, 0x38, 0x80, 0x01];
        message.extend_from_slice(b"av01");
        message.push(0x32);
        assert_eq!(
            header(&message),
            Some(VideoHeader {
                body: 10,
                ..av1(1, 1)
            })
        );

        // The length of the data goes to two bytes when the first is 255.
        let mut message = vec![0x80 | 1 << 4 | MODEX, u8::MAX, 0x00, 0x05];
        message.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x03]);
        message.extend_from_slice(b"av01");
        assert_eq!(
            header(&message),
            Some(VideoHeader {
                body: 15,
                ..av1(1, 3)
            })
        );

        // Two extensions in a row.
        let message = [
            0x80 | 2 << 4 | MODEX,
            0x00,
            0x00,
            0x80 | 0x07,
            0x00,
            0x00,
            0x02,
        ];
        let (frame_type, packet_type, _) = after_modex(&message).expect("the extensions read");
        assert_eq!((frame_type, packet_type), (2, 2));
    }

    #[test]
    fn multitrack_messages_reduce_to_their_default_track() {
        // One track.
        let message = [0x96, 0x01, b'a', b'v', b'0', b'1', 0x00, 0x12, 0x34];
        assert_eq!(
            header(&message),
            Some(VideoHeader {
                body: 7,
                ..av1(1, 1)
            })
        );
        // ... and nothing without it.
        assert_eq!(header(&[0x96, 0x01, b'a', b'v', b'0', b'1', 0x02]), None);

        // Many tracks of one codec, the default one second.
        let message = [
            0x96, 0x13, b'a', b'v', b'0', b'1', //
            0x02, 0x00, 0x00, 0x02, 0xaa, 0xbb, //
            0x00, 0x00, 0x00, 0x03, 0x11, 0x22, 0x33, //
        ];
        assert_eq!(
            header(&message),
            Some(VideoHeader {
                body: 16,
                ..av1(1, 3)
            })
        );

        // Many tracks that each name their codec; the default one is H.264.
        let message = [
            0x96, 0x20, b'a', b'v', b'0', b'1', 0x01, 0x00, 0x00, 0x01, 0xaa, //
            b'a', b'v', b'c', b'1', 0x00, 0x00, 0x00, 0x02, 0xbb, 0xcc, //
        ];
        assert_eq!(
            header(&message),
            Some(VideoHeader {
                packet_type: 0,
                four_cc: *b"avc1",
                body: 19,
                ..av1(1, 0)
            })
        );
        assert_eq!(
            error(&message[..message.len() - 2]),
            "multitrack track is truncated"
        );
    }

    #[test]
    fn commands_and_malformed_headers() {
        // A command frame carries a command in the place of a body.
        assert_eq!(header(&[0xd0, b'a', b'v', b'0', b'1', 0x00]), None);

        assert_eq!(error(&[]), "empty video message");
        assert_eq!(
            error(&[0x90, b'a', b'v']),
            "extended header is shorter than the FourCC"
        );
        assert_eq!(error(&[0x97]), "ModEx header is truncated");
        assert_eq!(error(&[0x97, 0x02, 0x00]), "ModEx data is truncated");
        assert_eq!(error(&[0x96]), "multitrack header is truncated");
        assert_eq!(error(&[0x96, 0x01]), "multitrack header is truncated");
        assert_eq!(
            error(&[0x96, 0x06]),
            "multitrack header states no packet type"
        );
        assert_eq!(
            error(&[0x96, 0x30, b'a', b'v', b'0', b'1']),
            "multitrack header states an unknown layout"
        );
    }
}
