//! AV1 bitstream helpers: the units of a temporal unit, the sequence header,
//! the `AV1CodecConfigurationRecord` (`av1C`) that carries it, and the RFC 6381
//! codec string.

use bytes::Bytes;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_METADATA: u8 = 5;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
pub const OBU_PADDING: u8 = 15;

const DEFAULT_RFC_6381_CODEC: &str = "av01.0.04M.08";

/// What the sequence header states about a sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceInfo {
    pub profile: u8,
    pub level: u8,
    pub tier: u8,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub chroma_subsampling_x: u8,
    pub chroma_subsampling_y: u8,
    pub chroma_sample_position: u8,
    pub initial_presentation_delay_present: bool,
    pub initial_presentation_delay_minus_one: u8,
    pub width: u32,
    pub height: u32,
}

impl SequenceInfo {
    /// The number of bits per color component.
    #[must_use]
    pub const fn bit_depth(&self) -> u8 {
        bit_depth(self.profile, self.high_bitdepth, self.twelve_bit)
    }
}

/// The bit depth a sequence header states: ten bits for a high bit depth
/// sequence, twelve for the same in profile 2 that asks for it.
const fn bit_depth(profile: u8, high_bitdepth: bool, twelve_bit: bool) -> u8 {
    if !high_bitdepth {
        8
    } else if profile == 2 && twelve_bit {
        12
    } else {
        10
    }
}

/// Reads a `leb128()` integer, at most eight bytes for a value that fits a
/// `u32`, and returns it with the number of bytes it took.
#[must_use]
pub fn read_uleb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0u64;
    for (index, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return u32::try_from(value)
                .ok()
                .map(|value| (value as usize, index + 1));
        }
    }
    None
}

/// Appends `value` to `out` in the `leb128()` form.
pub fn write_uleb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = u8::try_from(value & 0x7f).unwrap_or(0);
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// The first open bitstream unit (OBU) of `data`: its type, the length of its
/// header, where its payload starts, and how long the payload is.
#[must_use]
pub fn parse_obu(data: &[u8]) -> Option<(u8, usize, usize, usize)> {
    let &first = data.first()?;
    if first & 0x80 != 0 {
        return None;
    }
    let obu_type = (first >> 3) & 0x0f;
    let has_extension = first & 0x04 != 0;
    let has_size = first & 0x02 != 0;
    let header_len = 1 + usize::from(has_extension);
    if data.len() < header_len {
        return None;
    }
    if !has_size {
        return Some((obu_type, header_len, header_len, data.len() - header_len));
    }
    let (size, size_len) = read_uleb128(&data[header_len..])?;
    let payload_offset = header_len + size_len;
    let end = payload_offset.checked_add(size)?;
    if end > data.len() {
        return None;
    }
    Some((obu_type, header_len, payload_offset, size))
}

/// The OBUs of a temporal unit, each with a size field, without the temporal
/// delimiter and the padding units. OBUs that come without a size field end
/// the unit, as the one that follows cannot be found.
#[must_use]
pub fn split_obus(data: &[u8]) -> Vec<Bytes> {
    let mut units = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let Some((obu_type, _, payload_offset, payload_len)) = parse_obu(&data[offset..]) else {
            break;
        };
        let length = payload_offset + payload_len;
        let has_size = data[offset] & 0x02 != 0;
        if !matches!(obu_type, OBU_TEMPORAL_DELIMITER | OBU_PADDING) {
            let obu = &data[offset..offset + length];
            if let Some(unit) = obu_with_size_field(obu) {
                units.push(unit);
            }
        }
        offset += length;
        if !has_size {
            break;
        }
    }
    units
}

/// The OBU in the low-overhead form, with a size field before its payload.
#[must_use]
pub fn obu_with_size_field(obu: &[u8]) -> Option<Bytes> {
    let (_, header_len, payload_offset, payload_len) = parse_obu(obu)?;
    if obu[0] & 0x02 != 0 && payload_offset + payload_len == obu.len() {
        return Some(Bytes::copy_from_slice(obu));
    }
    let payload = &obu[payload_offset..payload_offset + payload_len];
    let mut unit = Vec::with_capacity(header_len + 5 + payload.len());
    unit.push((obu[0] | 0x02) & 0x7e);
    if header_len == 2 {
        unit.push(obu[1]);
    }
    write_uleb128(payload.len(), &mut unit);
    unit.extend_from_slice(payload);
    Some(Bytes::from(unit))
}

/// The OBU without its size field, the form the RTP payload format carries
/// each OBU in.
#[must_use]
pub fn obu_without_size_field(obu: &[u8]) -> Option<Bytes> {
    let (_, header_len, payload_offset, payload_len) = parse_obu(obu)?;
    if obu[0] & 0x02 == 0
        && payload_offset == header_len
        && payload_offset + payload_len == obu.len()
    {
        return Some(Bytes::copy_from_slice(obu));
    }
    let payload = &obu[payload_offset..payload_offset + payload_len];
    let mut unit = Vec::with_capacity(header_len + payload.len());
    unit.push(obu[0] & !0x83);
    if header_len == 2 {
        unit.push(obu[1]);
    }
    unit.extend_from_slice(payload);
    Some(Bytes::from(unit))
}

/// The sample an ISO base media file carries for a temporal unit: its OBUs
/// with a size field, without the temporal delimiter, the redundant frame
/// header, and the padding units.
#[must_use]
pub fn isobmff_sample(data: &[u8]) -> Option<Bytes> {
    let units: Vec<Bytes> = split_obus(data)
        .into_iter()
        .filter(|unit| {
            parse_obu(unit).is_some_and(|(obu_type, ..)| {
                !matches!(
                    obu_type,
                    OBU_TEMPORAL_DELIMITER | OBU_REDUNDANT_FRAME_HEADER | OBU_PADDING
                )
            })
        })
        .collect();
    let mut sample = Vec::new();
    for unit in &units {
        sample.extend_from_slice(unit);
    }
    (!sample.is_empty()).then_some(Bytes::from(sample))
}

/// Reads the bits of an OBU payload, most significant bit first.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.bit / 8)?;
        let value = u32::from((byte >> (7 - self.bit % 8)) & 1);
        self.bit += 1;
        Some(value)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        (0..count).try_fold(0u32, |value, _| Some(value << 1 | self.read_bit()?))
    }

    /// Up to eight bits, as a byte.
    fn read_byte(&mut self, count: usize) -> Option<u8> {
        u8::try_from(self.read_bits(count)?).ok()
    }

    fn skip_bits(&mut self, count: usize) -> Option<()> {
        self.read_bits(count).map(|_| ())
    }
}

/// An unsigned integer in the exponential form `ns(1)`-`ns(0)`-`value`.
fn read_uvlc(reader: &mut BitReader<'_>) -> Option<u32> {
    let mut leading_zeroes = 0u8;
    while reader.read_bit()? == 0 {
        leading_zeroes += 1;
        if leading_zeroes >= 32 {
            return Some(u32::MAX);
        }
    }
    if leading_zeroes == 0 {
        return Some(0);
    }
    let value = reader.read_bits(usize::from(leading_zeroes))?;
    Some(((1u32 << leading_zeroes) - 1).saturating_add(value))
}

/// The sequence header OBU, whole or as its payload alone.
#[must_use]
pub fn parse_sequence_header(obu: &[u8]) -> Option<SequenceInfo> {
    let payload = match parse_obu(obu) {
        Some((OBU_SEQUENCE_HEADER, _, payload_offset, payload_len)) => {
            &obu[payload_offset..payload_offset + payload_len]
        }
        _ => obu,
    };
    parse_sequence_header_payload(payload)
}

fn parse_sequence_header_payload(payload: &[u8]) -> Option<SequenceInfo> {
    let mut reader = BitReader::new(payload);
    let profile = reader.read_byte(3)?;
    if profile > 2 {
        return None;
    }
    let _still_picture = reader.read_bit()?;
    let reduced_still_picture_header = reader.read_bit()? == 1;

    let mut level = 0;
    let mut tier = 0;
    let mut initial_presentation_delay_present = false;
    let mut initial_presentation_delay_minus_one = 0;

    if reduced_still_picture_header {
        level = reader.read_byte(5)?;
    } else {
        let timing_info_present = reader.read_bit()? == 1;
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length = 0;

        if timing_info_present {
            reader.skip_bits(64)?; // num_units_in_display_tick and time_scale
            if reader.read_bit()? == 1 {
                read_uvlc(&mut reader)?; // num_ticks_per_picture_minus_1
            }
            decoder_model_info_present = reader.read_bit()? == 1;
            if decoder_model_info_present {
                buffer_delay_length = reader.read_bits(5)? as usize + 1;
                reader.skip_bits(32 + 5 + 5)?; // num_units_in_decoding_tick and the two lengths
            }
        }

        let initial_display_delay_present = reader.read_bit()? == 1;
        let operating_points = reader.read_bits(5)? + 1;

        for operating_point in 0..operating_points {
            reader.skip_bits(12)?; // operating_point_idc
            let point_level = reader.read_byte(5)?;
            let point_tier = if point_level > 7 {
                u8::try_from(reader.read_bit()?).ok()?
            } else {
                0
            };
            if decoder_model_info_present && reader.read_bit()? == 1 {
                reader.skip_bits(buffer_delay_length * 2 + 1)?;
            }
            if initial_display_delay_present && reader.read_bit()? == 1 {
                let delay = reader.read_byte(4)?;
                if operating_point == 0 {
                    initial_presentation_delay_present = true;
                    initial_presentation_delay_minus_one = delay;
                }
            }
            if operating_point == 0 {
                level = point_level;
                tier = point_tier;
            }
        }
    }

    let width_bits = reader.read_bits(4)? as usize + 1;
    let height_bits = reader.read_bits(4)? as usize + 1;
    let width = reader.read_bits(width_bits)? + 1;
    let height = reader.read_bits(height_bits)? + 1;

    // A sequence that ends before its color config reads as 8-bit 4:2:0.
    let color = parse_color_config(&mut reader, profile, reduced_still_picture_header).unwrap_or((
        false,
        false,
        false,
        u8::from(profile != 1),
        u8::from(profile != 1),
        0,
    ));

    Some(SequenceInfo {
        profile,
        level,
        tier,
        high_bitdepth: color.0,
        twelve_bit: color.1,
        monochrome: color.2,
        chroma_subsampling_x: color.3,
        chroma_subsampling_y: color.4,
        chroma_sample_position: color.5,
        initial_presentation_delay_present,
        initial_presentation_delay_minus_one,
        width,
        height,
    })
}

type ColorConfig = (bool, bool, bool, u8, u8, u8);

/// The color config of a sequence header, after the flags that follow its
/// frame size: high bit depth, twelve bit, monochrome, and the chroma
/// subsampling and sample position.
fn parse_color_config(
    reader: &mut BitReader<'_>,
    profile: u8,
    reduced_still_picture_header: bool,
) -> Option<ColorConfig> {
    let frame_id_numbers_present = !reduced_still_picture_header && reader.read_bit()? == 1;
    if frame_id_numbers_present {
        reader.skip_bits(7)?;
    }
    reader.skip_bits(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter

    if !reduced_still_picture_header {
        reader.skip_bits(4)?; // interintra, masked compound, warped motion, dual filter
        let enable_order_hint = reader.read_bit()? == 1;
        if enable_order_hint {
            reader.skip_bits(2)?; // jnt_comp, ref_frame_mvs
        }
        let force_screen_content_tools = if reader.read_bit()? == 1 {
            2
        } else {
            reader.read_bit()?
        };
        if force_screen_content_tools > 0 {
            reader.read_bit()?; // seq_force_integer_mv
        }
        if enable_order_hint {
            reader.skip_bits(3)?; // order_hint_bits_minus_1
        }
    }
    reader.skip_bits(3)?; // enable_superres, enable_cdef, enable_restoration

    let high_bitdepth = reader.read_bit()? == 1;
    let twelve_bit = profile == 2 && high_bitdepth && reader.read_bit()? == 1;
    let monochrome = profile != 1 && reader.read_bit()? == 1;

    let (primaries, transfer, matrix) = if reader.read_bit()? == 1 {
        (
            reader.read_byte(8)?,
            reader.read_byte(8)?,
            reader.read_byte(8)?,
        )
    } else {
        (2, 2, 2)
    };

    if monochrome {
        return Some((high_bitdepth, twelve_bit, true, 1, 1, 0));
    }
    if primaries == 1 && transfer == 13 && matrix == 0 {
        return Some((high_bitdepth, twelve_bit, false, 0, 0, 0));
    }

    reader.read_bit()?; // color_range
    let depth = bit_depth(profile, high_bitdepth, twelve_bit);
    let (subsampling_x, subsampling_y) = match profile {
        0 => (1, 1),
        1 => (0, 0),
        _ => {
            if depth == 12 {
                let x = u8::try_from(reader.read_bit()?).ok()?;
                let y = if x == 1 {
                    u8::try_from(reader.read_bit()?).ok()?
                } else {
                    0
                };
                (x, y)
            } else {
                (1, 0)
            }
        }
    };
    let sample_position = if subsampling_x == 1 && subsampling_y == 1 {
        reader.read_byte(2)?
    } else {
        0
    };
    Some((
        high_bitdepth,
        twelve_bit,
        false,
        subsampling_x,
        subsampling_y,
        sample_position,
    ))
}

/// Whether the OBUs of a temporal unit show a key frame.
#[must_use]
pub fn is_keyframe(units: &[Bytes]) -> bool {
    let mut reduced_still_picture = false;
    for unit in units {
        let Some((obu_type, _, payload_offset, payload_len)) = parse_obu(unit) else {
            continue;
        };
        let payload = &unit[payload_offset..payload_offset + payload_len];
        match obu_type {
            OBU_SEQUENCE_HEADER => {
                reduced_still_picture = payload.first().is_some_and(|&byte| byte & 0x08 != 0);
            }
            OBU_FRAME | OBU_FRAME_HEADER => {
                if reduced_still_picture {
                    return true;
                }
                return payload.first().is_some_and(|&byte| byte >> 5 == 0); // not shown already, a key frame
            }
            _ => {}
        }
    }
    false
}

/// The `AV1CodecConfigurationRecord`: its sequence header OBU and the size of
/// the frames the sequence codes. An `av1C` starts with the marker and version
/// `0x81`.
#[must_use]
pub fn parse_av1c(av1c: &[u8]) -> Option<(Bytes, u32, u32)> {
    if av1c.len() < 4 || av1c[0] != 0x81 {
        return None;
    }
    let mut sequence_header = Bytes::new();
    let mut size = (0, 0);
    for unit in split_obus(&av1c[4..]) {
        if parse_obu(&unit).is_some_and(|(obu_type, ..)| obu_type == OBU_SEQUENCE_HEADER) {
            size = parse_sequence_header(&unit).map_or(size, |info| (info.width, info.height));
            sequence_header = unit;
            break;
        }
    }
    Some((sequence_header, size.0, size.1))
}

/// The `AV1CodecConfigurationRecord` for a sequence header OBU, with the OBU
/// in the form the record carries and the size of its frames.
#[must_use]
pub fn build_av1c(sequence_header: &[u8]) -> Option<(Bytes, Bytes, u32, u32)> {
    let unit = obu_with_size_field(sequence_header)?;
    let info = parse_sequence_header(&unit)?;
    let mut av1c = Vec::with_capacity(4 + unit.len());
    av1c.push(0x81);
    av1c.push((info.profile & 0x07) << 5 | (info.level & 0x1f));
    av1c.push(
        (info.tier & 1) << 7
            | u8::from(info.high_bitdepth) << 6
            | u8::from(info.twelve_bit) << 5
            | u8::from(info.monochrome) << 4
            | (info.chroma_subsampling_x & 1) << 3
            | (info.chroma_subsampling_y & 1) << 2
            | (info.chroma_sample_position & 0x03),
    );
    av1c.push(if info.initial_presentation_delay_present {
        0x10 | (info.initial_presentation_delay_minus_one & 0x0f)
    } else {
        0
    });
    av1c.extend_from_slice(&unit);
    Some((Bytes::from(av1c), unit, info.width, info.height))
}

/// The RFC 6381 codec string of an `AV1CodecConfigurationRecord`, `av01.P.LLT.DD`.
#[must_use]
pub fn rfc6381_codec(av1c: &[u8]) -> String {
    if av1c.len() < 4 || av1c[0] & 0x80 == 0 {
        return DEFAULT_RFC_6381_CODEC.to_owned();
    }
    let profile = av1c[1] >> 5 & 0x07;
    let level = av1c[1] & 0x1f;
    let tier = if av1c[2] >> 7 & 1 == 0 { 'M' } else { 'H' };
    let bit_depth = bit_depth(profile, av1c[2] >> 6 & 1 != 0, av1c[2] >> 5 & 1 != 0);
    format!("av01.{profile}.{level:02}{tier}.{bit_depth:02}")
}

/// AV1 bitstreams for the tests of the modules that carry them.
#[cfg(test)]
pub(crate) mod fixtures {
    use bytes::Bytes;

    use super::{OBU_FRAME, OBU_SEQUENCE_HEADER, write_uleb128};

    /// A Main profile, level 4.0, 1920x1080, 8-bit 4:2:0 sequence header OBU
    /// with a size field.
    pub(crate) fn sequence_header_obu() -> Bytes {
        let payload = [
            0x00, 0x00, 0x00, 0x42, 0xab, 0xbf, 0xc3, 0x77, 0x06, 0x80, 0x40,
        ];
        let mut obu = vec![
            (OBU_SEQUENCE_HEADER << 3) | 0x02,
            u8::try_from(payload.len()).expect("eleven bytes"),
        ];
        obu.extend_from_slice(&payload);
        Bytes::from(obu)
    }

    /// A frame OBU with a size field, of `size` payload bytes. Its header opens
    /// with the frame type: a key frame, or an inter frame.
    pub(crate) fn frame_obu(key: bool, size: usize) -> Bytes {
        let mut payload = vec![0_u8; size];
        payload[0] = if key { 0x00 } else { 0x20 };
        let mut obu = vec![(OBU_FRAME << 3) | 0x02];
        write_uleb128(payload.len(), &mut obu);
        obu.extend_from_slice(&payload);
        Bytes::from(obu)
    }

    /// A temporal unit as a WebRTC publisher sends it: the temporal delimiter,
    /// then the OBUs, each with a size field.
    pub(crate) fn temporal_unit(obus: &[Bytes]) -> Bytes {
        let mut unit = vec![0x12, 0x00];
        for obu in obus {
            unit.extend_from_slice(obu);
        }
        Bytes::from(unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Main profile, level 4.0, 1920x1080, 8-bit 4:2:0 sequence header with
    /// a size field.
    fn sequence_header() -> Bytes {
        let payload = [
            0x00, 0x00, 0x00, 0x42, 0xab, 0xbf, 0xc3, 0x77, 0x06, 0x80, 0x40,
        ];
        let mut obu = vec![(OBU_SEQUENCE_HEADER << 3) | 0x02, payload.len() as u8];
        obu.extend_from_slice(&payload);
        Bytes::from(obu)
    }

    #[test]
    fn leb128_round_trips_and_refuses_what_does_not_fit() {
        for value in [0, 1, 127, 128, 16_384, 1_048_575, u32::MAX as usize] {
            let mut encoded = Vec::new();
            write_uleb128(value, &mut encoded);
            assert_eq!(read_uleb128(&encoded), Some((value, encoded.len())));
        }
        assert_eq!(read_uleb128(&[0x80; 9]), None);
        assert_eq!(read_uleb128(&[0xff; 8]), None);
    }

    #[test]
    fn sequence_header_goes_in_and_out_of_its_record() {
        let obu = sequence_header();
        let info = parse_sequence_header(&obu).expect("a valid 1080p sequence header");
        assert_eq!(info.profile, 0);
        assert_eq!(info.level, 8);
        assert_eq!(info.tier, 0);
        assert_eq!(info.bit_depth(), 8);
        assert_eq!((info.width, info.height), (1920, 1080));

        let (av1c, unit, width, height) = build_av1c(&obu).expect("the sequence header builds");
        assert_eq!((width, height), (1920, 1080));
        assert_eq!(unit, obu);
        assert_eq!(&av1c[..4], &[0x81, 0x08, 0x0c, 0x00]);
        assert_eq!(rfc6381_codec(&av1c), "av01.0.08M.08");

        let (parsed, width, height) = parse_av1c(&av1c).expect("the record parses");
        assert_eq!(parsed, obu);
        assert_eq!((width, height), (1920, 1080));
        assert_eq!(rfc6381_codec(&[0x81, 0x28, 0xc0, 0x00]), "av01.1.08H.10");
        assert_eq!(parse_av1c(&[0x01, 0x00, 0x00, 0x00]), None);
    }

    #[test]
    fn units_split_reform_and_reveal_their_frame_type() {
        let delimiter = [OBU_TEMPORAL_DELIMITER << 3 | 0x02, 0x00];
        let key_frame = [OBU_FRAME << 3 | 0x02, 0x03, 0x10, 0xaa, 0xbb];
        let inter_frame = [OBU_FRAME << 3 | 0x02, 0x02, 0x30, 0xcc];
        let mut unit = Vec::new();
        unit.extend_from_slice(&delimiter);
        unit.extend_from_slice(&sequence_header());
        unit.extend_from_slice(&key_frame);

        let units = split_obus(&unit);
        assert_eq!(units.len(), 2);
        assert!(is_keyframe(&units));

        let stripped = obu_without_size_field(&units[1]).expect("a key frame OBU");
        assert_eq!(&stripped[..], &[OBU_FRAME << 3, 0x10, 0xaa, 0xbb]);
        assert_eq!(obu_with_size_field(&stripped), Some(units[1].clone()));

        let inter = split_obus(&inter_frame);
        assert!(!is_keyframe(&inter));

        let sample = isobmff_sample(&unit).expect("a sample");
        assert_eq!(sample.len(), sequence_header().len() + key_frame.len());
        assert_eq!(isobmff_sample(&delimiter), None);
    }
}
