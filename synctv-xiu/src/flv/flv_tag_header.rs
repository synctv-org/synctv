use crate::bytesio::bytes_writer::BytesWriter;

use {
    super::{Marshal, Unmarshal, define, errors::FlvDemuxerError},
    crate::bytesio::{bytes_errors::BytesWriteError, bytes_reader::BytesReader},
    bytes::BytesMut,
};

#[derive(Clone, Debug)]
pub struct AudioTagHeader {
    /// FLV SoundFormat field.
    pub sound_format: u8,
    /// FLV SoundRate field.
    pub sound_rate: u8,
    /// FLV SoundSize field.
    pub sound_size: u8,
    /// FLV SoundType field.
    pub sound_type: u8,
    /// AACPacketType for AAC tags.
    pub aac_packet_type: u8,
}

impl AudioTagHeader {
    #[must_use]
    pub const fn default_header() -> Self {
        Self {
            sound_format: 0,
            sound_rate: 0,
            sound_size: 0,
            sound_type: 0,
            aac_packet_type: 0,
        }
    }
}

impl Default for AudioTagHeader {
    fn default() -> Self {
        Self::default_header()
    }
}

impl Unmarshal<&mut BytesReader, Result<Self, FlvDemuxerError>> for AudioTagHeader {
    fn unmarshal(reader: &mut BytesReader) -> Result<Self, FlvDemuxerError>
    where
        Self: Sized,
    {
        let mut tag_header = Self::default_header();

        let flags = reader.read_u8()?;
        tag_header.sound_format = flags >> 4;
        tag_header.sound_rate = (flags >> 2) & 0x03;
        tag_header.sound_size = (flags >> 1) & 0x01;
        tag_header.sound_type = flags & 0x01;

        if tag_header.sound_format == define::SoundFormat::AAC as u8 {
            tag_header.aac_packet_type = reader.read_u8()?;
        }

        Ok(tag_header)
    }
}

impl Marshal<Result<BytesMut, BytesWriteError>> for AudioTagHeader {
    fn marshal(&self) -> Result<BytesMut, BytesWriteError> {
        let mut writer = BytesWriter::default();

        let byte_1st =
            self.sound_format << 4 | self.sound_rate << 2 | self.sound_size << 1 | self.sound_type;
        writer.write_u8(byte_1st)?;

        if self.sound_format == define::SoundFormat::AAC as u8 {
            writer.write_u8(self.aac_packet_type)?;
        }

        Ok(writer.extract_current_bytes())
    }
}

#[derive(Clone, Debug)]
pub struct VideoTagHeader {
    /// FLV FrameType field.
    pub frame_type: u8,
    /// The codec: the FLV CodecID field of a legacy message, or what the
    /// FourCC of an enhanced one names, in the same numbering.
    pub codec_id: u8,
    /// AVCPacketType/HEVCPacketType for AVC and HEVC tags; the packet type of
    /// an enhanced message, which numbers a sequence start, coded frames,
    /// and a sequence end the same way.
    pub avc_packet_type: u8,
    /// Signed 24-bit composition time offset.
    pub composition_time: i32,
    /// Whether the message carries the extended header of Enhanced RTMP.
    pub enhanced: bool,
    /// The FourCC of an enhanced message; zero for a legacy one.
    pub four_cc: [u8; 4],
}

impl VideoTagHeader {
    #[must_use]
    pub const fn default_header() -> Self {
        Self {
            frame_type: 0,
            codec_id: 0,
            avc_packet_type: 0,
            composition_time: 0,
            enhanced: false,
            four_cc: [0; 4],
        }
    }

    /// The number of bytes the header takes in the message. The composition
    /// time offset is part of it for AVC and HEVC always in a legacy message,
    /// and for their coded frames in an enhanced one.
    #[must_use]
    pub const fn header_len(&self) -> usize {
        let with_offset = self.codec_id == define::AvcCodecId::H264 as u8
            || self.codec_id == define::AvcCodecId::HEVC as u8;
        if !self.enhanced {
            return if with_offset { 5 } else { 1 };
        }
        let coded_frames = self.avc_packet_type == define::enhanced_video::PACKET_TYPE_CODED_FRAMES;
        if with_offset && coded_frames { 8 } else { 5 }
    }

    /// Whether the message opens a sequence and carries its configuration.
    #[must_use]
    pub const fn is_sequence_start(&self) -> bool {
        self.avc_packet_type == define::avc_packet_type::AVC_SEQHDR
    }
}

impl Default for VideoTagHeader {
    fn default() -> Self {
        Self::default_header()
    }
}

/// Reads a signed 24-bit integer.
fn read_composition_time(reader: &mut BytesReader) -> Result<i32, FlvDemuxerError> {
    let mut time = 0;
    for _ in 0..3 {
        time = (time << 8) + i32::from(reader.read_u8()?);
    }
    if time & (1 << 23) != 0 {
        time |= 0xff_ff << 23;
    }
    Ok(time)
}

impl Unmarshal<&mut BytesReader, Result<Self, FlvDemuxerError>> for VideoTagHeader {
    fn unmarshal(reader: &mut BytesReader) -> Result<Self, FlvDemuxerError>
    where
        Self: Sized,
    {
        let mut tag_header = Self::default_header();

        let flags = reader.read_u8()?;
        tag_header.frame_type = flags >> 4;
        tag_header.codec_id = flags & 0x0f;

        if flags & define::enhanced_video::IS_EX_HEADER != 0 {
            tag_header.enhanced = true;
            tag_header.frame_type = (flags & define::enhanced_video::FRAME_TYPE_MASK) >> 4;
            tag_header.avc_packet_type = flags & define::enhanced_video::PACKET_TYPE_MASK;
            tag_header.four_cc.copy_from_slice(&reader.read_bytes(4)?);
            tag_header.codec_id = define::enhanced_video::codec_of(tag_header.four_cc) as u8;
            if tag_header.header_len() == 8 {
                tag_header.composition_time = read_composition_time(reader)?;
            }
            return Ok(tag_header);
        }

        if tag_header.header_len() == 5 {
            tag_header.avc_packet_type = reader.read_u8()?;
            tag_header.composition_time = read_composition_time(reader)?;
        }

        Ok(tag_header)
    }
}

impl Marshal<Result<BytesMut, BytesWriteError>> for VideoTagHeader {
    fn marshal(&self) -> Result<BytesMut, BytesWriteError> {
        let mut writer = BytesWriter::default();

        if self.enhanced {
            let flags = define::enhanced_video::IS_EX_HEADER
                | (self.frame_type << 4) & define::enhanced_video::FRAME_TYPE_MASK
                | self.avc_packet_type & define::enhanced_video::PACKET_TYPE_MASK;
            writer.write_u8(flags)?;
            writer.write(&self.four_cc)?;
        } else {
            writer.write_u8(self.frame_type << 4 | self.codec_id)?;
            if self.header_len() == 5 {
                writer.write_u8(self.avc_packet_type)?;
            }
        }

        if self.header_len() == 8 || (!self.enhanced && self.header_len() == 5) {
            let cts = self.composition_time;
            let cts_bytes = cts.to_be_bytes();
            writer.write_u8(cts_bytes[1])?;
            writer.write_u8(cts_bytes[2])?;
            writer.write_u8(cts_bytes[3])?;
        }

        Ok(writer.extract_current_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flv::define::{AvcCodecId, avc_packet_type};

    fn unmarshal(data: &[u8]) -> VideoTagHeader {
        VideoTagHeader::unmarshal(&mut BytesReader::new(BytesMut::from(data)))
            .expect("a video tag header")
    }

    #[test]
    fn legacy_headers_read_as_before() {
        let header = unmarshal(&[0x17, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(header.frame_type, 1);
        assert_eq!(header.codec_id, AvcCodecId::H264 as u8);
        assert!(header.is_sequence_start());
        assert_eq!(header.header_len(), 5);
        assert!(!header.enhanced);

        let header = unmarshal(&[0x2c, 0x01, 0xff, 0xff, 0xfe, 0x26]);
        assert_eq!(header.frame_type, 2);
        assert_eq!(header.codec_id, AvcCodecId::HEVC as u8);
        assert_eq!(header.avc_packet_type, avc_packet_type::AVC_NALU);
        assert_eq!(header.composition_time, -2);
        assert_eq!(header.header_len(), 5);

        let header = unmarshal(&[0x22]);
        assert_eq!(header.frame_type, 2);
        assert_eq!(header.codec_id, 2);
        assert_eq!(header.header_len(), 1);
    }

    #[test]
    fn enhanced_headers_name_their_codec_and_packet_type() {
        let start = unmarshal(&[0x90, b'a', b'v', b'0', b'1', 0x81]);
        assert!(start.enhanced);
        assert_eq!(start.four_cc, *b"av01");
        assert_eq!(start.frame_type, 1);
        assert_eq!(start.codec_id, AvcCodecId::AV1 as u8);
        assert!(start.is_sequence_start());
        assert_eq!(start.composition_time, 0);
        assert_eq!(start.header_len(), 5);

        // AV1 coded frames carry no composition time, in either packet type.
        for flags in [0x91, 0x93] {
            let frames = unmarshal(&[flags, b'a', b'v', b'0', b'1', 0x12, 0x00]);
            assert_eq!(frames.avc_packet_type, flags & 0x0f);
            assert_eq!(frames.header_len(), 5);
            assert_eq!(frames.composition_time, 0);
        }

        // H.265 coded frames carry one, right after the FourCC.
        let frames = unmarshal(&[0x91, b'h', b'v', b'c', b'1', 0xff, 0xff, 0xfe, 0x26]);
        assert_eq!(frames.codec_id, AvcCodecId::HEVC as u8);
        assert_eq!(frames.header_len(), 8);
        assert_eq!(frames.composition_time, -2);

        let unknown = unmarshal(&[0x92, b'v', b'p', b'0', b'9']);
        assert_eq!(unknown.codec_id, AvcCodecId::UNKNOWN as u8);
        assert_eq!(unknown.header_len(), 5);

        // A header that ends before its FourCC does not read.
        assert!(
            VideoTagHeader::unmarshal(&mut BytesReader::new(BytesMut::from(
                &[0x90, b'a', b'v'][..],
            )))
            .is_err()
        );
    }

    #[test]
    fn headers_marshal_back_to_their_bytes() {
        let cases: [&[u8]; 4] = [
            &[0x17, 0x00, 0x00, 0x00, 0x00],
            &[0x2c, 0x01, 0xff, 0xff, 0xfe],
            &[0x90, b'a', b'v', b'0', b'1'],
            &[0xa1, b'h', b'e', b'v', b'1', 0x00, 0x00, 0x2a],
        ];
        for data in cases {
            let header = unmarshal(data);
            assert_eq!(&header.marshal().expect("the header marshals")[..], data);
        }
    }
}
