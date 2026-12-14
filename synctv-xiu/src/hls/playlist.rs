use std::collections::VecDeque;
use std::fmt::Write as _;

use chrono::{SecondsFormat, TimeZone as _, Utc};

/// Number of segments exposed by a live HLS playlist.
pub const HLS_PLAYLIST_WINDOW_SEGMENTS: usize = 6;
/// One additional segment lets a client request the oldest entry from the
/// playlist it fetched before the next refresh advances the window.
pub const HLS_PLAYLIST_RETENTION_RESERVE: usize = HLS_PLAYLIST_WINDOW_SEGMENTS + 1;
const DEFAULT_TARGET_DURATION_SECS: i64 = 10;

/// A part of a stream that a playlist refers to by name. H.264 and H.265 go
/// out in MPEG-TS segments. AV1 has no place in MPEG-TS, so its stream goes
/// out in fragmented MP4: an initialization segment that states the tracks,
/// then the fragments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlsPart {
    TsSegment,
    Fmp4Segment,
    Fmp4Init,
}

impl HlsPart {
    /// The extension the part is served under.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::TsSegment => "ts",
            Self::Fmp4Segment | Self::Fmp4Init => "mp4",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentInfo {
    pub sequence: u64,
    pub duration_ms: i64,
    pub started_at_ms: i64,
    /// The name the segment is stored and served under, without an extension.
    pub ts_name: String,
    /// For a segment in fragmented MP4, the initialization segment that
    /// states the tracks its fragments belong to.
    pub init_segment: Option<String>,
    pub discontinuity: bool,
}

impl SegmentInfo {
    /// The kind of part the segment is.
    #[must_use]
    pub const fn part(&self) -> HlsPart {
        match self.init_segment {
            Some(_) => HlsPart::Fmp4Segment,
            None => HlsPart::TsSegment,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HlsPlaylist {
    pub segments: VecDeque<SegmentInfo>,
    ended: bool,
}

impl HlsPlaylist {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_segment(&mut self, segment: SegmentInfo) {
        self.segments.push_back(segment);
        self.prune();
    }

    fn prune(&mut self) {
        while self.segments.len() > HLS_PLAYLIST_WINDOW_SEGMENTS {
            self.segments.pop_front();
        }
    }

    pub fn mark_ended(&mut self) {
        self.ended = true;
    }

    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.ended
    }

    /// The media playlist, with `part_url` naming where each part is served.
    #[must_use]
    pub fn generate_m3u8<F>(&self, mut part_url: F) -> String
    where
        F: FnMut(&str, HlsPart) -> String,
    {
        let fragmented = self
            .segments
            .iter()
            .any(|segment| segment.init_segment.is_some());
        let mut content = String::from("#EXTM3U\n");
        let _ = writeln!(content, "#EXT-X-VERSION:{}", if fragmented { 6 } else { 3 });

        let target_duration = self
            .segments
            .iter()
            .map(|segment| segment.duration_ms.max(0).saturating_add(999) / 1000)
            .max()
            .unwrap_or(DEFAULT_TARGET_DURATION_SECS);
        let _ = writeln!(content, "#EXT-X-TARGETDURATION:{target_duration}");
        let first_sequence = self.segments.front().map_or(0, |segment| segment.sequence);
        let _ = writeln!(content, "#EXT-X-MEDIA-SEQUENCE:{first_sequence}");

        // The initialization segment the playlist last stated, which reaches
        // from there to the next discontinuity.
        let mut mapped: Option<&str> = None;
        for segment in &self.segments {
            if segment.discontinuity {
                content.push_str("#EXT-X-DISCONTINUITY\n");
                mapped = None;
            }
            // The tracks change behind a discontinuity, and so may the
            // initialization segment that states them: a player reads the one
            // that applies again from there on.
            if segment.init_segment.as_deref() != mapped {
                mapped = segment.init_segment.as_deref();
                if let Some(init_segment) = mapped {
                    let _ = writeln!(
                        content,
                        "#EXT-X-MAP:URI=\"{}\"",
                        part_url(init_segment, HlsPart::Fmp4Init)
                    );
                }
            }
            if let Some(started_at) = Utc.timestamp_millis_opt(segment.started_at_ms).single() {
                let _ = writeln!(
                    content,
                    "#EXT-X-PROGRAM-DATE-TIME:{}",
                    started_at.to_rfc3339_opts(SecondsFormat::Millis, true)
                );
            }
            let duration =
                std::time::Duration::from_millis(segment.duration_ms.max(0).cast_unsigned())
                    .as_secs_f64();
            let _ = writeln!(content, "#EXTINF:{duration:.3},");
            content.push_str(&part_url(&segment.ts_name, segment.part()));
            content.push('\n');
        }

        if self.ended {
            content.push_str("#EXT-X-ENDLIST\n");
        }

        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(sequence: u64) -> SegmentInfo {
        SegmentInfo {
            sequence,
            duration_ms: 4_000,
            started_at_ms: 0,
            ts_name: format!("seg-{sequence}"),
            init_segment: None,
            discontinuity: false,
        }
    }

    fn fragment(sequence: u64, init: &str) -> SegmentInfo {
        SegmentInfo {
            init_segment: Some(init.to_string()),
            discontinuity: true,
            ..ts(sequence)
        }
    }

    #[test]
    fn a_fragmented_stream_maps_each_discontinuity_to_its_initialization_segment() {
        let mut playlist = HlsPlaylist::new();
        playlist.push_segment(fragment(0, "init-a"));
        playlist.push_segment(SegmentInfo {
            discontinuity: false,
            ..fragment(1, "init-a")
        });
        playlist.push_segment(fragment(2, "init-b"));
        playlist.push_segment(SegmentInfo {
            discontinuity: false,
            ..fragment(3, "init-b")
        });
        playlist.mark_ended();

        let m3u8 = playlist.generate_m3u8(|name, part| format!("/hls/{name}.{}", part.extension()));
        assert_eq!(
            m3u8,
            "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-TARGETDURATION:4\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"/hls/init-a.mp4\"\n\
             #EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00.000Z\n\
             #EXTINF:4.000,\n\
             /hls/seg-0.mp4\n\
             #EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00.000Z\n\
             #EXTINF:4.000,\n\
             /hls/seg-1.mp4\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"/hls/init-b.mp4\"\n\
             #EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00.000Z\n\
             #EXTINF:4.000,\n\
             /hls/seg-2.mp4\n\
             #EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00.000Z\n\
             #EXTINF:4.000,\n\
             /hls/seg-3.mp4\n\
             #EXT-X-ENDLIST\n"
        );
    }

    #[test]
    fn a_transport_stream_playlist_names_ts_segments() {
        let mut playlist = HlsPlaylist::new();
        playlist.push_segment(ts(7));

        let m3u8 = playlist.generate_m3u8(|name, part| format!("/hls/{name}.{}", part.extension()));
        assert!(m3u8.starts_with("#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert!(m3u8.ends_with("/hls/seg-7.ts\n"));
        assert!(!m3u8.contains("EXT-X-MAP"));
    }

    #[test]
    fn a_discontinuity_states_the_initialization_segment_again() {
        let mut playlist = HlsPlaylist::new();
        playlist.push_segment(SegmentInfo {
            discontinuity: false,
            ..fragment(0, "init-a")
        });
        playlist.push_segment(fragment(1, "init-a"));

        let m3u8 = playlist.generate_m3u8(|name, part| format!("/hls/{name}.{}", part.extension()));
        assert_eq!(m3u8.matches("#EXT-X-MAP").count(), 2);
        assert_eq!(m3u8.matches("#EXT-X-DISCONTINUITY").count(), 1);
        assert!(m3u8.contains(
            "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"/hls/init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME"
        ));
    }
}
