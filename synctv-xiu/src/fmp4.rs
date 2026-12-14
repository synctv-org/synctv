//! A fragmented MP4 writer in the CMAF layout: an initialization segment
//! (`ftyp` and `moov`) and media fragments (`moof` and `mdat`). The writer
//! keeps no state; the caller numbers the fragments and states when each
//! track plays from.

use bytes::Bytes;

const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x0002_0000;
/// Each sample of the run states its duration, its size, and its flags.
const TRUN_SAMPLE_DURATION: u32 = 0x0000_0100;
const TRUN_SAMPLE_SIZE: u32 = 0x0000_0200;
const TRUN_SAMPLE_FLAGS: u32 = 0x0000_0400;
const TRUN_DATA_OFFSET: u32 = 0x0000_0001;
/// A sample a decoder starts from depends on no other sample.
const SAMPLE_IS_SYNC: u32 = 0x0200_0000;
/// A sample in between depends on another one and is not one to start from.
const SAMPLE_IS_NOT_SYNC: u32 = 0x0101_0000;

/// The codec of a track, with what its sample entry states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackCodec {
    /// H.264 in the sample entry `avc1`, with its configuration record.
    H264 {
        width: u32,
        height: u32,
        avcc: Bytes,
    },
    /// H.265 in the sample entry `hvc1`, with its configuration record.
    H265 {
        width: u32,
        height: u32,
        hvcc: Bytes,
    },
    /// AV1 in the sample entry `av01`, with its configuration record.
    Av1 {
        width: u32,
        height: u32,
        av1c: Bytes,
    },
    /// AAC in the sample entry `mp4a`, with its audio specific config.
    Aac {
        sample_rate: u32,
        channels: u8,
        audio_specific_config: Bytes,
    },
    /// Opus in the sample entry `Opus`, on the clock of its decoder.
    Opus {
        channels: u8,
        /// The samples at the start of the stream that carry no sound.
        pre_skip: u16,
        input_sample_rate: u32,
    },
}

impl TrackCodec {
    /// The number of time units that pass in a second on a track of the codec.
    #[must_use]
    pub const fn timescale(&self) -> u32 {
        match self {
            Self::H264 { .. } | Self::H265 { .. } | Self::Av1 { .. } => 90_000,
            Self::Aac { sample_rate, .. } => *sample_rate,
            Self::Opus { .. } => 48_000,
        }
    }

    const fn is_audio(&self) -> bool {
        matches!(self, Self::Aac { .. } | Self::Opus { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: u32,
    pub codec: TrackCodec,
}

/// One picture or audio packet of a track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    /// How long the sample plays, in the units of the timescale of its track.
    pub duration: u32,
    /// Whether a decoder can start from the sample.
    pub is_sync: bool,
    pub data: Bytes,
}

/// The samples a track carries in a fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackFragment {
    pub track_id: u32,
    /// When the first sample plays from, in the units of the timescale of the track.
    pub decode_time: u64,
    pub samples: Vec<Sample>,
}

/// The initialization segment of a stream: what a decoder needs before its
/// first fragment.
#[must_use]
pub fn init_segment(tracks: &[Track]) -> Bytes {
    let mut out = Vec::with_capacity(1024);

    box_(&mut out, b"ftyp", |out| {
        out.extend_from_slice(b"mp42");
        out.extend_from_slice(&0u32.to_be_bytes());
        for brand in [b"isom", b"iso6", b"mp42", b"cmfc", b"hlsf"] {
            out.extend_from_slice(brand);
        }
    });

    let next_track_id = tracks
        .iter()
        .map(|track| track.id)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(1);
    box_(&mut out, b"moov", |out| {
        full_box(out, b"mvhd", 0, 0, |out| {
            out.extend_from_slice(&[0; 8]); // creation and modification time
            out.extend_from_slice(&1_000u32.to_be_bytes());
            out.extend_from_slice(&0u32.to_be_bytes()); // the duration, which the fragments add up to
            out.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate
            out.extend_from_slice(&0x0100u16.to_be_bytes()); // volume
            out.extend_from_slice(&[0; 10]);
            for value in UNITY_MATRIX {
                out.extend_from_slice(&value.to_be_bytes());
            }
            out.extend_from_slice(&[0; 24]);
            out.extend_from_slice(&next_track_id.to_be_bytes());
        });
        for track in tracks {
            track_box(out, track);
        }
        box_(out, b"mvex", |out| {
            for track in tracks {
                // Each fragment states the size and the duration of its samples.
                full_box(out, b"trex", 0, 0, |out| {
                    out.extend_from_slice(&track.id.to_be_bytes());
                    out.extend_from_slice(&1u32.to_be_bytes());
                    out.extend_from_slice(&[0; 12]);
                });
            }
        });
    });

    Bytes::from(out)
}

fn track_box(out: &mut Vec<u8>, track: &Track) {
    let is_audio = track.codec.is_audio();
    let (width, height) = match &track.codec {
        TrackCodec::H264 { width, height, .. }
        | TrackCodec::H265 { width, height, .. }
        | TrackCodec::Av1 { width, height, .. } => (*width, *height),
        TrackCodec::Aac { .. } | TrackCodec::Opus { .. } => (0, 0),
    };

    box_(out, b"trak", |out| {
        // The track is enabled, in the movie, and in the preview.
        full_box(out, b"tkhd", 0, 0x0000_0007, |out| {
            out.extend_from_slice(&[0; 8]); // creation and modification time
            out.extend_from_slice(&track.id.to_be_bytes());
            out.extend_from_slice(&[0; 8]); // reserved, and the duration
            out.extend_from_slice(&[0; 8]);
            out.extend_from_slice(&[0; 4]); // layer and alternate group
            out.extend_from_slice(&[u8::from(is_audio), 0]); // volume
            out.extend_from_slice(&[0; 2]);
            for value in UNITY_MATRIX {
                out.extend_from_slice(&value.to_be_bytes());
            }
            out.extend_from_slice(&(width.min(u32::from(u16::MAX)) << 16).to_be_bytes());
            out.extend_from_slice(&(height.min(u32::from(u16::MAX)) << 16).to_be_bytes());
        });

        box_(out, b"mdia", |out| {
            full_box(out, b"mdhd", 0, 0, |out| {
                out.extend_from_slice(&[0; 8]); // creation and modification time
                out.extend_from_slice(&track.codec.timescale().to_be_bytes());
                out.extend_from_slice(&0u32.to_be_bytes()); // the duration
                out.extend_from_slice(&0x55c4u16.to_be_bytes()); // the language "und"
                out.extend_from_slice(&[0; 2]);
            });
            full_box(out, b"hdlr", 0, 0, |out| {
                out.extend_from_slice(&[0; 4]);
                out.extend_from_slice(if is_audio {
                    b"soun\0\0\0\0\0\0\0\0\0\0\0\0SoundHandler\0"
                } else {
                    b"vide\0\0\0\0\0\0\0\0\0\0\0\0VideoHandler\0"
                });
            });

            box_(out, b"minf", |out| {
                if is_audio {
                    full_box(out, b"smhd", 0, 0, |out| out.extend_from_slice(&[0; 4]));
                } else {
                    full_box(out, b"vmhd", 0, 1, |out| out.extend_from_slice(&[0; 8]));
                }
                box_(out, b"dinf", |out| {
                    full_box(out, b"dref", 0, 0, |out| {
                        out.extend_from_slice(&1u32.to_be_bytes());
                        full_box(out, b"url ", 0, 1, |_| {});
                    });
                });
                box_(out, b"stbl", |out| {
                    full_box(out, b"stsd", 0, 0, |out| {
                        out.extend_from_slice(&1u32.to_be_bytes());
                        match &track.codec {
                            TrackCodec::H264 {
                                width,
                                height,
                                avcc,
                            } => {
                                visual_entry(out, b"avc1", *width, *height, b"avcC", avcc);
                            }
                            TrackCodec::H265 {
                                width,
                                height,
                                hvcc,
                            } => {
                                visual_entry(out, b"hvc1", *width, *height, b"hvcC", hvcc);
                            }
                            TrackCodec::Av1 {
                                width,
                                height,
                                av1c,
                            } => {
                                visual_entry(out, b"av01", *width, *height, b"av1C", av1c);
                            }
                            TrackCodec::Aac {
                                sample_rate,
                                channels,
                                audio_specific_config,
                            } => aac_entry(
                                out,
                                track.id,
                                *sample_rate,
                                *channels,
                                audio_specific_config,
                            ),
                            TrackCodec::Opus {
                                channels,
                                pre_skip,
                                input_sample_rate,
                            } => opus_entry(out, *channels, *pre_skip, *input_sample_rate),
                        }
                    });
                    // The fragments hold the samples, so the tables stay empty.
                    for table in [b"stts", b"stsc", b"stco"] {
                        full_box(out, table, 0, 0, |out| {
                            out.extend_from_slice(&0u32.to_be_bytes());
                        });
                    }
                    full_box(out, b"stsz", 0, 0, |out| out.extend_from_slice(&[0; 8]));
                });
            });
        });
    });
}

fn visual_entry(
    out: &mut Vec<u8>,
    entry: &[u8; 4],
    width: u32,
    height: u32,
    config: &[u8; 4],
    config_bytes: &[u8],
) {
    box_(out, entry, |out| {
        out.extend_from_slice(&[0; 6]);
        out.extend_from_slice(&1u16.to_be_bytes()); // data reference index
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(&u16::try_from(width).unwrap_or(u16::MAX).to_be_bytes());
        out.extend_from_slice(&u16::try_from(height).unwrap_or(u16::MAX).to_be_bytes());
        out.extend_from_slice(&0x0048_0000u32.to_be_bytes().repeat(2)); // 72 dots per inch
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // one frame per sample
        out.extend_from_slice(&[0; 32]); // compressor name
        out.extend_from_slice(&0x0018u16.to_be_bytes()); // 24 bits per pixel
        out.extend_from_slice(&u16::MAX.to_be_bytes());
        box_(out, config, |out| out.extend_from_slice(config_bytes));
        box_(out, b"pasp", |out| {
            out.extend_from_slice(&1u32.to_be_bytes().repeat(2));
        });
    });
}

fn audio_entry(
    out: &mut Vec<u8>,
    entry: &[u8; 4],
    channels: u8,
    sample_rate: u32,
    boxes: impl FnOnce(&mut Vec<u8>),
) {
    box_(out, entry, |out| {
        out.extend_from_slice(&[0; 6]);
        out.extend_from_slice(&1u16.to_be_bytes()); // data reference index
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&u16::from(channels.max(1)).to_be_bytes());
        out.extend_from_slice(&16u16.to_be_bytes()); // bits per sample
        out.extend_from_slice(&[0; 4]);
        // The rate in 16.16 fixed point, or none when it does not fit.
        let rate = u16::try_from(sample_rate).map_or(0, |rate| u32::from(rate) << 16);
        out.extend_from_slice(&rate.to_be_bytes());
        boxes(out);
    });
}

fn aac_entry(out: &mut Vec<u8>, track_id: u32, sample_rate: u32, channels: u8, config: &[u8]) {
    audio_entry(out, b"mp4a", channels, sample_rate, |out| {
        // The descriptors nest, so each one is written once the length of
        // what it holds is known.
        let mut decoder_config = vec![0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        if !config.is_empty() {
            descriptor(&mut decoder_config, 0x05, config.len(), |out| {
                out.extend_from_slice(config);
            });
        }
        let mut stream = u16::try_from(track_id)
            .unwrap_or(u16::MAX)
            .max(1)
            .to_be_bytes()
            .to_vec();
        stream.push(0);
        descriptor(&mut stream, 0x04, decoder_config.len(), |out| {
            out.extend_from_slice(&decoder_config);
        });
        stream.extend_from_slice(&[0x06, 0x01, 0x02]);
        full_box(out, b"esds", 0, 0, |out| {
            descriptor(out, 0x03, stream.len(), |out| {
                out.extend_from_slice(&stream);
            });
        });
    });
}

fn opus_entry(out: &mut Vec<u8>, channels: u8, pre_skip: u16, input_sample_rate: u32) {
    audio_entry(out, b"Opus", channels, 48_000, |out| {
        // The version, the channel count, the samples the decoder skips at
        // the start, the rate the encoder ran at, and the output gain.
        box_(out, b"dOps", |out| {
            out.push(0);
            out.push(channels.max(1));
            out.extend_from_slice(&pre_skip.to_le_bytes());
            out.extend_from_slice(&input_sample_rate.to_le_bytes());
            out.extend_from_slice(&0i16.to_le_bytes());
        });
    });
}

/// A descriptor: its tag, its length in seven bits per byte, and what it holds.
fn descriptor(out: &mut Vec<u8>, tag: u8, length: usize, content: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    let mut remaining = length;
    loop {
        let byte = u8::try_from(remaining & 0x7f).unwrap_or(0);
        remaining >>= 7;
        out.push(if remaining == 0 { byte } else { byte | 0x80 });
        if remaining == 0 {
            break;
        }
    }
    content(out);
}

/// A media fragment that holds the samples of each track, numbered by
/// `sequence_number`. A track without samples has no part in it.
#[must_use]
pub fn media_fragment(sequence_number: u32, tracks: &[TrackFragment]) -> Bytes {
    let active: Vec<&TrackFragment> = tracks
        .iter()
        .filter(|track| !track.samples.is_empty())
        .collect();
    let payload_size: usize = active
        .iter()
        .flat_map(|track| track.samples.iter())
        .map(|sample| sample.data.len())
        .sum();
    // The header of a track: tfhd, tfdt, and trun with its 12 bytes per sample.
    let track_header = |samples: &[Sample]| 8 + 16 + 20 + 20 + samples.len() * 12;
    let moof_size = 8
        + 16
        + active
            .iter()
            .map(|track| track_header(&track.samples))
            .sum::<usize>();

    let mut out = Vec::with_capacity(moof_size + 8 + payload_size);
    out.extend_from_slice(&box_size(moof_size).to_be_bytes());
    out.extend_from_slice(b"moof");
    full_box(&mut out, b"mfhd", 0, 0, |out| {
        out.extend_from_slice(&sequence_number.to_be_bytes());
    });

    // Where the data of each track starts, counted from the fragment itself,
    // as default-base-is-moof has the data offset start there.
    let mut data_offset = moof_size + 8;
    for track in &active {
        out.extend_from_slice(&box_size(track_header(&track.samples)).to_be_bytes());
        out.extend_from_slice(b"traf");
        full_box(&mut out, b"tfhd", 0, TFHD_DEFAULT_BASE_IS_MOOF, |out| {
            out.extend_from_slice(&track.track_id.to_be_bytes());
        });
        full_box(&mut out, b"tfdt", 1, 0, |out| {
            out.extend_from_slice(&track.decode_time.to_be_bytes());
        });
        full_box(
            &mut out,
            b"trun",
            1,
            TRUN_DATA_OFFSET | TRUN_SAMPLE_DURATION | TRUN_SAMPLE_SIZE | TRUN_SAMPLE_FLAGS,
            |out| {
                out.extend_from_slice(&box_size(track.samples.len()).to_be_bytes());
                out.extend_from_slice(&box_size(data_offset).to_be_bytes());
                for sample in &track.samples {
                    out.extend_from_slice(&sample.duration.to_be_bytes());
                    out.extend_from_slice(&box_size(sample.data.len()).to_be_bytes());
                    let flags = if sample.is_sync {
                        SAMPLE_IS_SYNC
                    } else {
                        SAMPLE_IS_NOT_SYNC
                    };
                    out.extend_from_slice(&flags.to_be_bytes());
                }
            },
        );
        data_offset += track
            .samples
            .iter()
            .map(|sample| sample.data.len())
            .sum::<usize>();
    }
    debug_assert_eq!(out.len(), moof_size);

    out.extend_from_slice(&box_size(8 + payload_size).to_be_bytes());
    out.extend_from_slice(b"mdat");
    for sample in active.iter().flat_map(|track| track.samples.iter()) {
        out.extend_from_slice(&sample.data);
    }
    debug_assert_eq!(out.len(), moof_size + 8 + payload_size);

    Bytes::from(out)
}

/// A size, as the 32 bits a box states it in.
fn box_size(size: usize) -> u32 {
    u32::try_from(size).unwrap_or(u32::MAX)
}

/// A box: its size, its type, and its content.
fn box_(out: &mut Vec<u8>, kind: &[u8; 4], content: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(kind);
    content(out);
    let size = out.len() - start;
    out[start..start + 4].copy_from_slice(&box_size(size).to_be_bytes());
}

/// A box that starts with its version and its flags.
fn full_box(
    out: &mut Vec<u8>,
    kind: &[u8; 4],
    version: u8,
    flags: u32,
    content: impl FnOnce(&mut Vec<u8>),
) {
    box_(out, kind, |out| {
        out.extend_from_slice(&((u32::from(version) << 24) | (flags & 0x00ff_ffff)).to_be_bytes());
        content(out);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boxes a container holds: the type and the content of each.
    fn boxes(data: &[u8]) -> Vec<(&[u8], &[u8])> {
        let mut out = Vec::new();
        let mut rest = data;
        while rest.len() >= 8 {
            let size = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            assert!(size >= 8 && size <= rest.len(), "box size {size}");
            out.push((&rest[4..8], &rest[8..size]));
            rest = &rest[size..];
        }
        out
    }

    fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        boxes(data)
            .into_iter()
            .find(|(found, _)| *found == kind)
            .map(|(_, content)| content)
    }

    /// The sample entry of the one track a `moov` holds at `index`.
    fn entry_of(moov: &[u8], index: usize) -> (&[u8], &[u8]) {
        let trak = boxes(moov)[index].1;
        let media = find(trak, b"mdia").expect("mdia");
        let info = find(media, b"minf").expect("minf");
        let table = find(info, b"stbl").expect("stbl");
        let stsd = find(table, b"stsd").expect("stsd");
        boxes(&stsd[8..]).remove(0)
    }

    fn media_of(moov: &[u8], index: usize) -> &[u8] {
        find(boxes(moov)[index].1, b"mdia").expect("mdia")
    }

    fn sample(data: &[u8], is_sync: bool) -> Sample {
        Sample {
            duration: 3600,
            is_sync,
            data: Bytes::copy_from_slice(data),
        }
    }

    #[test]
    fn the_initialization_segment_states_each_track() {
        let init = init_segment(&[
            Track {
                id: 1,
                codec: TrackCodec::Av1 {
                    width: 1920,
                    height: 1080,
                    av1c: Bytes::from_static(&[0x81, 0x08, 0x0c, 0x00]),
                },
            },
            Track {
                id: 2,
                codec: TrackCodec::Aac {
                    sample_rate: 48_000,
                    channels: 2,
                    audio_specific_config: Bytes::from_static(&[0x12, 0x10]),
                },
            },
        ]);

        let top = boxes(&init);
        assert_eq!(
            top.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [b"ftyp", b"moov"]
        );
        assert_eq!(&find(&init, b"ftyp").expect("ftyp")[..8], b"mp42\0\0\0\0");

        let moov = find(&init, b"moov").expect("moov");
        let moov_boxes = boxes(moov);
        assert_eq!(
            moov_boxes.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [b"mvhd", b"trak", b"trak", b"mvex"]
        );
        let trex = boxes(find(moov, b"mvex").expect("mvex"));
        assert_eq!(trex[0].1[4..8], 1u32.to_be_bytes());
        assert_eq!(trex[1].1[4..8], 2u32.to_be_bytes());

        let trak = boxes(moov)[1].1;
        let tkhd = find(trak, b"tkhd").expect("tkhd");
        assert_eq!(&tkhd[..4], &0x0000_0007u32.to_be_bytes());
        assert_eq!(&tkhd[12..16], &1u32.to_be_bytes());
        assert_eq!(&tkhd[36..38], &[0, 0]); // a video track is silent
        let mdhd = find(media_of(moov, 1), b"mdhd").expect("mdhd");
        assert_eq!(&mdhd[12..16], &90_000u32.to_be_bytes());
        let hdlr = find(media_of(moov, 1), b"hdlr").expect("hdlr");
        assert_eq!(&hdlr[8..12], b"vide");
        let (kind, entry) = entry_of(moov, 1);
        assert_eq!(kind, b"av01");
        // The fields of a visual entry take 78 bytes before its boxes.
        let entry_boxes = boxes(&entry[78..]);
        assert_eq!(entry_boxes[0].0, b"av1C");
        assert_eq!(entry_boxes[0].1, &[0x81, 0x08, 0x0c, 0x00]);
        assert_eq!(&entry[24..28], &[0x07, 0x80, 0x04, 0x38]); // 1920 by 1080
        assert_eq!(entry_boxes[1].0, b"pasp");

        let tkhd = find(boxes(moov)[2].1, b"tkhd").expect("tkhd");
        assert_eq!(&tkhd[36..38], &[0x01, 0x00]); // an audio track sounds
        let mdhd = find(media_of(moov, 2), b"mdhd").expect("mdhd");
        assert_eq!(&mdhd[12..16], &48_000u32.to_be_bytes());
        let (kind, entry) = entry_of(moov, 2);
        assert_eq!(kind, b"mp4a");
        assert_eq!(&entry[16..24], &[0, 2, 0, 16, 0, 0, 0, 0]); // stereo, 16 bits
        assert_eq!(&entry[24..28], &(48_000u32 << 16).to_be_bytes());
        let esds = find(&entry[28..], b"esds").expect("esds");
        // The ES_Descriptor (0x03) holds the id and the flags, the
        // DecoderConfigDescriptor (0x04) with the DecoderSpecificInfo (0x05),
        // and the SLConfigDescriptor (0x06).
        assert_eq!(
            &esds[4..],
            &[
                0x03, 0x19, 0, 2, 0, //
                0x04, 0x11, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
                0x05, 0x02, 0x12, 0x10, //
                0x06, 0x01, 0x02,
            ]
        );
    }

    #[test]
    fn an_opus_track_states_its_head() {
        let init = init_segment(&[Track {
            id: 1,
            codec: TrackCodec::Opus {
                channels: 1,
                pre_skip: 312,
                input_sample_rate: 24_000,
            },
        }]);
        let moov = find(&init, b"moov").expect("moov");
        let mdhd = find(media_of(moov, 1), b"mdhd").expect("mdhd");
        assert_eq!(&mdhd[12..16], &48_000u32.to_be_bytes());
        let (kind, entry) = entry_of(moov, 1);
        assert_eq!(kind, b"Opus");
        let d_ops = boxes(&entry[28..]).remove(0);
        assert_eq!(d_ops.0, b"dOps");
        assert_eq!(d_ops.1, [0, 1, 0x38, 0x01, 0xc0, 0x5d, 0x00, 0x00, 0, 0]);
    }

    #[test]
    fn a_fragment_points_at_the_data_of_each_track() {
        let fragment = media_fragment(
            7,
            &[
                TrackFragment {
                    track_id: 1,
                    decode_time: 9_000_000,
                    samples: vec![sample(&[0xaa; 300], true), sample(&[0xbb; 200], false)],
                },
                TrackFragment {
                    track_id: 2,
                    decode_time: 4_800_000,
                    samples: vec![sample(&[0xcc; 40], true)],
                },
                TrackFragment {
                    track_id: 3,
                    decode_time: 0,
                    samples: Vec::new(),
                },
            ],
        );

        let top = boxes(&fragment);
        assert_eq!(
            top.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [b"moof", b"mdat"]
        );
        let (moof, mdat) = (top[0].1, top[1].1);
        let expected: Vec<u8> = [&[0xaa; 300][..], &[0xbb; 200], &[0xcc; 40]].concat();
        assert_eq!(mdat, &expected[..]);

        let moof_boxes = boxes(moof);
        assert_eq!(
            moof_boxes.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [b"mfhd", b"traf", b"traf"]
        );
        assert_eq!(&moof_boxes[0].1[4..8], &7u32.to_be_bytes());

        let first = boxes(moof_boxes[1].1);
        assert_eq!(
            first.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [b"tfhd", b"tfdt", b"trun"]
        );
        assert_eq!(&first[0].1[..4], &TFHD_DEFAULT_BASE_IS_MOOF.to_be_bytes());
        assert_eq!(&first[0].1[4..8], &1u32.to_be_bytes());
        assert_eq!(&first[1].1[..4], &0x0100_0000u32.to_be_bytes()); // version 1: 64 bits
        assert_eq!(&first[1].1[4..], &9_000_000u64.to_be_bytes());
        let trun = first[2].1;
        assert_eq!(&trun[..4], &0x0100_0701u32.to_be_bytes());
        assert_eq!(&trun[4..8], &2u32.to_be_bytes());
        // The data of the track starts at the payload of the mdat: after the
        // moof box and the header of the mdat.
        let data_offset = moof.len() + 8 + 8;
        assert_eq!(&trun[8..12], &(data_offset as u32).to_be_bytes());
        // Each sample states its duration, its size, and its flags.
        assert_eq!(
            &trun[12..24],
            &[
                3600u32.to_be_bytes(),
                300u32.to_be_bytes(),
                SAMPLE_IS_SYNC.to_be_bytes()
            ]
            .concat()[..]
        );
        assert_eq!(
            &trun[24..36],
            &[
                3600u32.to_be_bytes(),
                200u32.to_be_bytes(),
                SAMPLE_IS_NOT_SYNC.to_be_bytes()
            ]
            .concat()[..]
        );

        let second = boxes(moof_boxes[2].1);
        let trun = &second[2].1;
        assert_eq!(&trun[8..12], &((data_offset + 500) as u32).to_be_bytes());
    }
}
