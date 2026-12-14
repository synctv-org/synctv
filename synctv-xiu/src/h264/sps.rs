use {
    super::errors::{H264Error, H264ErrorValue, MAX_POC_CYCLE_ENTRIES},
    super::utils,
    crate::bytesio::bits_reader::BitsReader,
    crate::bytesio::bytes_reader::BytesReader,
    bytes::BytesMut,
    std::vec::Vec,
};

#[derive(Default, Debug)]
pub struct Sps {
    pub profile_idc: u8, // u(8)
    flag: u8,

    pub level_idc: u8,         // u(8)
    seq_parameter_set_id: u32, // ue(v)

    chroma_format_idc: u32, // ue(v)

    separate_colour_plane_flag: u8,           // u(1)
    bit_depth_luma_minus8: u32,               // ue(v)
    bit_depth_chroma_minus8: u32,             // ue(v)
    qpprime_y_zero_transform_bypass_flag: u8, // u(1)

    seq_scaling_matrix_present_flag: u8, // u(1)

    log2_max_frame_num_minus4: u32, // ue(v)
    pic_order_cnt_type: u32,        // ue(v)

    log2_max_pic_order_cnt_lsb_minus4: u32, // ue(v)

    delta_pic_order_always_zero_flag: u8,       // u(1)
    offset_for_non_ref_pic: i32,                // se(v)
    offset_for_top_to_bottom_field: i32,        // se(v)
    num_ref_frames_in_pic_order_cnt_cycle: u32, // ue(v)

    offset_for_ref_frame: Vec<i32>, // se(v)

    max_num_ref_frames: u32,                  // ue(v)
    gaps_in_frame_num_value_allowed_flag: u8, // u(1)

    pic_width_in_mbs_minus1: u32,        // ue(v)
    pic_height_in_map_units_minus1: u32, // ue(v)
    frame_mbs_only_flag: u8,             // u(1)

    mb_adaptive_frame_field_flag: u8, // u(1)

    direct_8x8_inference_flag: u8, // u(1)

    frame_cropping_flag: u8, // u(1)

    frame_crop_left_offset: u32,   // ue(v)
    frame_crop_right_offset: u32,  // ue(v)
    frame_crop_top_offset: u32,    // ue(v)
    frame_crop_bottom_offset: u32, // ue(v)

    vui_parameters_present_flag: u8, // u(1)
}

pub struct SpsParser {
    /// The sequence parameter set after its NAL unit header.
    reader: BytesReader,
    pub bits_reader: BitsReader,
    pub sps: Sps,
}

impl SpsParser {
    #[must_use]
    pub fn new(reader: BytesReader) -> Self {
        Self {
            reader,
            bits_reader: BitsReader::new(BytesReader::new(BytesMut::new())),
            sps: Sps::default(),
        }
    }

    pub fn parse(&mut self) -> Result<(u32, u32), H264Error> {
        // The syntax elements are coded in the RBSP. The NAL unit carries it with
        // emulation-prevention bytes, which are not part of the bit stream and
        // have to go before anything is read.
        let rbsp = unescape_rbsp(&self.reader.get_remaining_bytes());
        self.bits_reader = BitsReader::new(BytesReader::new(BytesMut::from(&rbsp[..])));

        self.sps.profile_idc = self.bits_reader.read_byte()?;
        tracing::info!("profile_idc: {}", self.sps.profile_idc);
        self.sps.flag = self.bits_reader.read_byte()?;
        self.sps.level_idc = self.bits_reader.read_byte()?;
        tracing::info!("level_idc: {}", self.sps.level_idc);
        self.sps.seq_parameter_set_id = utils::read_uev(&mut self.bits_reader)?;

        // Only these profiles carry the chroma format, bit depth and scaling
        // matrix syntax (7.3.2.1.1). Every other profile uses 4:2:0.
        let has_chroma_syntax = matches!(
            self.sps.profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 134 | 135 | 138 | 139
        );
        if has_chroma_syntax {
            self.sps.chroma_format_idc = utils::read_uev(&mut self.bits_reader)?;
            // Validate chroma_format_idc: valid values are 0, 1, 2, 3
            if self.sps.chroma_format_idc > 3 {
                return Err(H264Error {
                    value: H264ErrorValue::InvalidChromaFormatIdc(self.sps.chroma_format_idc),
                });
            }
            if self.sps.chroma_format_idc == 3 {
                self.sps.separate_colour_plane_flag = self.bits_reader.read_bit()?;
            }
            self.sps.bit_depth_luma_minus8 = utils::read_uev(&mut self.bits_reader)?;
            self.sps.bit_depth_chroma_minus8 = utils::read_uev(&mut self.bits_reader)?;

            self.sps.qpprime_y_zero_transform_bypass_flag = self.bits_reader.read_bit()?;
            self.sps.seq_scaling_matrix_present_flag = self.bits_reader.read_bit()?;

            if self.sps.seq_scaling_matrix_present_flag > 0 {
                // 12 lists for 4:4:4, 8 for every other chroma format.
                let list_count = if self.sps.chroma_format_idc == 3 {
                    12
                } else {
                    8
                };

                for index in 0..list_count {
                    if self.bits_reader.read_bit()? > 0 {
                        skip_scaling_list(&mut self.bits_reader, if index < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }

        self.sps.log2_max_frame_num_minus4 = utils::read_uev(&mut self.bits_reader)?;
        self.sps.pic_order_cnt_type = utils::read_uev(&mut self.bits_reader)?;

        match self.sps.pic_order_cnt_type {
            0 => {
                self.sps.log2_max_pic_order_cnt_lsb_minus4 =
                    utils::read_uev(&mut self.bits_reader)?;
            }
            1 => {
                self.sps.delta_pic_order_always_zero_flag = self.bits_reader.read_bit()?;
                self.sps.offset_for_non_ref_pic = utils::read_sev(&mut self.bits_reader)?;
                self.sps.offset_for_top_to_bottom_field = utils::read_sev(&mut self.bits_reader)?;
                self.sps.num_ref_frames_in_pic_order_cnt_cycle =
                    utils::read_uev(&mut self.bits_reader)?;

                // The count is publisher-controlled input; bound it before any
                // derived allocation. Each loop iteration consumes at least one
                // bit and the BitsReader errors on exhaustion, so the pushes
                // grow amortized without an eager reserve.
                if self.sps.num_ref_frames_in_pic_order_cnt_cycle > MAX_POC_CYCLE_ENTRIES {
                    return Err(H264Error {
                        value: H264ErrorValue::InvalidPocCycleCount(
                            self.sps.num_ref_frames_in_pic_order_cnt_cycle,
                        ),
                    });
                }
                let count = self.sps.num_ref_frames_in_pic_order_cnt_cycle as usize;
                self.sps.offset_for_ref_frame.clear();
                for _ in 0..count {
                    self.sps
                        .offset_for_ref_frame
                        .push(utils::read_sev(&mut self.bits_reader)?);
                }
            }
            _ => {}
        }

        self.sps.max_num_ref_frames = utils::read_uev(&mut self.bits_reader)?;
        self.sps.gaps_in_frame_num_value_allowed_flag = self.bits_reader.read_bit()?;

        self.sps.pic_width_in_mbs_minus1 = utils::read_uev(&mut self.bits_reader)?;
        self.sps.pic_height_in_map_units_minus1 = utils::read_uev(&mut self.bits_reader)?;

        self.sps.frame_mbs_only_flag = self.bits_reader.read_bit()?;

        if self.sps.frame_mbs_only_flag == 0 {
            self.sps.mb_adaptive_frame_field_flag = self.bits_reader.read_bit()?;
        }
        self.sps.direct_8x8_inference_flag = self.bits_reader.read_bit()?;
        self.sps.frame_cropping_flag = self.bits_reader.read_bit()?;

        if self.sps.frame_cropping_flag > 0 {
            self.sps.frame_crop_left_offset = utils::read_uev(&mut self.bits_reader)?;
            self.sps.frame_crop_right_offset = utils::read_uev(&mut self.bits_reader)?;
            self.sps.frame_crop_top_offset = utils::read_uev(&mut self.bits_reader)?;
            self.sps.frame_crop_bottom_offset = utils::read_uev(&mut self.bits_reader)?;
        }

        self.sps.vui_parameters_present_flag = self.bits_reader.read_bit()?;

        // Frame cropping (7.4.2.1.1): offsets count in chroma samples, and a
        // full frame is two fields unless frame_mbs_only_flag is set.
        let frame_coding = 2 - u32::from(self.sps.frame_mbs_only_flag);
        let chroma_format_idc = if has_chroma_syntax {
            self.sps.chroma_format_idc
        } else {
            1
        };
        let chroma_array_type = if self.sps.separate_colour_plane_flag == 0 {
            chroma_format_idc
        } else {
            0
        };
        let (sub_width_c, sub_height_c) = match chroma_array_type {
            1 => (2, 2), // 4:2:0
            2 => (2, 1), // 4:2:2
            _ => (1, 1), // monochrome and 4:4:4
        };
        let crop_unit_x = if chroma_array_type == 0 {
            1
        } else {
            sub_width_c
        };
        let crop_unit_y = (if chroma_array_type == 0 {
            1
        } else {
            sub_height_c
        }) * frame_coding;

        let cropped = |dimension: u32, offset: u32, crop_unit: u32| {
            dimension.checked_sub(offset.checked_mul(crop_unit)?)
        };
        let invalid_dimensions = || H264Error {
            value: H264ErrorValue::InvalidDimensions(
                self.sps.pic_width_in_mbs_minus1,
                self.sps.pic_height_in_map_units_minus1,
            ),
        };
        let width = self
            .sps
            .pic_width_in_mbs_minus1
            .checked_add(1)
            .and_then(|macroblocks| macroblocks.checked_mul(16))
            .and_then(|width| cropped(width, self.sps.frame_crop_left_offset, crop_unit_x))
            .and_then(|width| cropped(width, self.sps.frame_crop_right_offset, crop_unit_x))
            .ok_or_else(invalid_dimensions)?;
        let height = self
            .sps
            .pic_height_in_map_units_minus1
            .checked_add(1)
            .and_then(|units| units.checked_mul(frame_coding))
            .and_then(|units| units.checked_mul(16))
            .and_then(|height| cropped(height, self.sps.frame_crop_top_offset, crop_unit_y))
            .and_then(|height| cropped(height, self.sps.frame_crop_bottom_offset, crop_unit_y))
            .ok_or_else(invalid_dimensions)?;

        tracing::trace!("parsed sps data: {:?}", self.sps);
        Ok((width, height))
    }
}

/// Removes the emulation-prevention bytes (`00 00 03`) from a NAL unit payload.
pub(crate) fn unescape_rbsp(payload: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(payload.len());
    let mut zeros = 0usize;
    for &byte in payload {
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    rbsp
}

// scaling_list(sizeOfScalingList) in 7.3.2.1.1.1. Only the bits are consumed;
// the scale values are of no use here.
fn skip_scaling_list(bit_reader: &mut BitsReader, size: usize) -> Result<(), H264Error> {
    let mut last_scale: i64 = 8;
    let mut next_scale: i64 = 8;
    for _ in 0..size {
        if next_scale != 0 {
            let delta_scale = utils::read_sev(bit_reader)?;
            next_scale = (last_scale + i64::from(delta_scale) + 256).rem_euclid(256);
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{H264Error, H264ErrorValue, MAX_POC_CYCLE_ENTRIES, SpsParser};
    use bytes::BytesMut;

    /// Minimal bit-level SPS builder for parser policy tests (MSB-first).
    struct SpsBits {
        bits: Vec<bool>,
    }

    impl SpsBits {
        fn new() -> Self {
            let mut bits = Self { bits: Vec::new() };
            bits.bits.extend([false; 0]);
            bits
        }

        fn bit(mut self, bit: bool) -> Self {
            self.bits.push(bit);
            self
        }

        fn byte(mut self, value: u8) -> Self {
            for shift in (0..8).rev() {
                self.bits.push((value >> shift) & 1 == 1);
            }
            self
        }

        fn chain(mut self, next: SpsBits) -> Self {
            self.bits.extend(next.bits);
            self
        }

        fn ue(self, value: u32) -> Self {
            // ue(v): for n = v+1 and k = floor(log2(n)), emit k zeros, a 1,
            // then k info bits holding n - 2^k.
            let n = u64::from(value) + 1;
            let k = (n.bit_width() - 1) as usize;
            let mut bits = self;
            for _ in 0..k {
                bits = bits.bit(false);
            }
            bits = bits.bit(true);
            let remainder = n - (1u64 << k);
            for i in (0..k).rev() {
                bits = bits.bit((remainder >> i) & 1 == 1);
            }
            bits
        }

        fn bytes(self) -> BytesMut {
            let mut out = Vec::new();
            let mut byte = 0u8;
            let mut filled = 0;
            for bit in self.bits {
                byte = (byte << 1) | u8::from(bit);
                filled += 1;
                if filled == 8 {
                    out.push(byte);
                    byte = 0;
                    filled = 0;
                }
            }
            if filled > 0 {
                out.push(byte << (8 - filled));
            }
            BytesMut::from(&out[..])
        }
    }

    fn baseline_header() -> SpsBits {
        // profile_idc=66 (baseline: no high-profile extension), flag=0, level_idc=30
        let bits = SpsBits::new();
        let bits = bits
            .bit(false)
            .bit(true)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(true)
            .bit(false)
            .bit(false) // 66
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false) // 0
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(true)
            .bit(true)
            .bit(true)
            .bit(true)
            .bit(false); // 30
        bits
    }

    fn parse(bits: SpsBits) -> Result<(u32, u32), H264Error> {
        SpsParser::new(crate::bytesio::bytes_reader::BytesReader::new(bits.bytes())).parse()
    }

    #[test]
    fn rejects_poc_cycle_count_above_bound() {
        // seq_parameter_set_id=0, log2_max_frame_num_minus4=0, pic_order_cnt_type=1,
        // delta flag=0, offsets=0, count=256 (bound is 255)
        let bits = baseline_header()
            .ue(0)
            .ue(0)
            .ue(1)
            .bit(false)
            .ue(0)
            .ue(0)
            .ue(MAX_POC_CYCLE_ENTRIES + 1);
        match parse(bits) {
            Err(H264Error {
                value: H264ErrorValue::InvalidPocCycleCount(256),
            }) => {}
            other => panic!("expected InvalidPocCycleCount(256), got {other:?}"),
        }
    }

    #[test]
    fn rejects_u32_max_poc_cycle_count_without_giant_allocation() {
        // count = u32::MAX encodes as 32 leading zeros + '1' + 32 zero info
        // bits (n = 2^32, code_num = 2^32 - 1).
        let bits = baseline_header().ue(0).ue(0).ue(1).bit(false).ue(0).ue(0);
        let mut bits = bits;
        for _ in 0..32 {
            bits = bits.bit(false);
        }
        bits = bits.bit(true);
        for _ in 0..32 {
            bits = bits.bit(false);
        }
        match parse(bits) {
            Err(H264Error {
                value: H264ErrorValue::InvalidPocCycleCount(u32::MAX),
            }) => {}
            other => panic!("expected InvalidPocCycleCount(u32::MAX), got {other:?}"),
        }
    }

    #[test]
    fn parses_small_poc_cycle_count() {
        // count=1 with one se(v)=0 entry, then minimal tail fields; expects 16x16.
        let bits = baseline_header()
            .ue(0)
            .ue(0)
            .ue(1)
            .bit(false)
            .ue(0)
            .ue(0)
            .ue(1)
            .ue(0) // offset_for_ref_frame[0] = se(0) == ue(0)
            .ue(0) // max_num_ref_frames
            .bit(false) // gaps_in_frame_num_value_allowed_flag
            .ue(0) // pic_width_in_mbs_minus1
            .ue(0) // pic_height_in_map_units_minus1
            .bit(true) // frame_mbs_only_flag
            .bit(true) // direct_8x8_inference_flag
            .bit(false) // frame_cropping_flag
            .bit(false); // vui_parameters_present_flag
        assert_eq!(parse(bits).expect("small count must parse"), (16, 16));
    }

    /// A profile with the chroma syntax, up to `seq_scaling_matrix_present_flag`.
    fn chroma_header(profile_idc: u8, chroma_format_idc: u32, separate_planes: bool) -> SpsBits {
        let bits = SpsBits::new()
            .byte(profile_idc)
            .byte(0)
            .byte(40)
            .ue(0)
            .ue(chroma_format_idc);
        let bits = if chroma_format_idc == 3 {
            bits.bit(separate_planes)
        } else {
            bits
        };
        bits.ue(0).ue(0).bit(false)
    }

    /// Everything after `seq_scaling_matrix_present_flag`.
    fn picture_tail(
        width_mbs_minus1: u32,
        height_map_units_minus1: u32,
        frame_mbs_only: bool,
        crop: [u32; 4],
    ) -> SpsBits {
        // log2_max_frame_num_minus4, pic_order_cnt_type = 0,
        // log2_max_pic_order_cnt_lsb_minus4 and max_num_ref_frames, all zero.
        let mut bits = SpsBits::new()
            .ue(0)
            .ue(0)
            .ue(0)
            .ue(0)
            .bit(false)
            .ue(width_mbs_minus1)
            .ue(height_map_units_minus1)
            .bit(frame_mbs_only);
        if !frame_mbs_only {
            bits = bits.bit(false); // mb_adaptive_frame_field_flag
        }
        bits = bits.bit(true).bit(crop != [0; 4]);
        if crop != [0; 4] {
            for offset in crop {
                bits = bits.ue(offset);
            }
        }
        bits.bit(false)
    }

    #[test]
    fn skips_the_scaling_lists_of_a_high_profile_sequence() {
        // 4:2:0 has 8 lists; the first one (16 entries) is present.
        let mut bits = chroma_header(100, 1, false).bit(true);
        bits = bits.bit(true);
        for _ in 0..16 {
            bits = bits.ue(0);
        }
        for _ in 0..7 {
            bits = bits.bit(false);
        }
        let bits = bits.chain(picture_tail(79, 44, true, [0; 4]));
        assert_eq!(parse(bits).expect("scaling lists are skipped"), (1280, 720));

        // 4:4:4 has 12 lists; list 7 (64 entries) is present.
        let mut bits = chroma_header(100, 3, false).bit(true);
        for _ in 0..7 {
            bits = bits.bit(false);
        }
        bits = bits.bit(true);
        for _ in 0..64 {
            bits = bits.ue(0);
        }
        for _ in 0..4 {
            bits = bits.bit(false);
        }
        let bits = bits.chain(picture_tail(79, 44, true, [0; 4]));
        assert_eq!(parse(bits).expect("scaling lists are skipped"), (1280, 720));
    }

    #[test]
    fn reads_a_sequence_with_emulation_prevention_bytes() {
        // constraint flags and level_idc are both zero, so the encoder has to
        // insert an emulation-prevention byte in front of the next byte.
        let bits = SpsBits::new().byte(66).byte(0).byte(0).ue(0);
        let plain = bits.chain(picture_tail(0, 0, true, [0; 4])).bytes();
        assert_eq!(&plain[..], &[0x42, 0x00, 0x00, 0xFB, 0xC0]);

        let mut escaped = plain.to_vec();
        escaped.insert(3, 0x03);
        let parse_bytes = |bytes: &[u8]| {
            SpsParser::new(crate::bytesio::bytes_reader::BytesReader::new(
                BytesMut::from(bytes),
            ))
            .parse()
        };

        assert_eq!(
            parse_bytes(&escaped).expect("emulation bytes are removed"),
            (16, 16)
        );
        assert_eq!(
            parse_bytes(&plain).expect("no emulation byte to remove"),
            (16, 16)
        );
    }

    #[test]
    fn crops_with_the_units_of_the_chroma_format_and_frame_coding() {
        // 4:4:4 crops one sample per offset unit.
        let bits =
            chroma_header(244, 3, false)
                .bit(false)
                .chain(picture_tail(0, 0, true, [0, 2, 0, 0]));
        assert_eq!(parse(bits).expect("4:4:4 crop"), (14, 16));

        // Separate colour planes have no chroma array to crop in.
        let bits =
            chroma_header(244, 3, true)
                .bit(false)
                .chain(picture_tail(0, 0, true, [1, 0, 0, 1]));
        assert_eq!(parse(bits).expect("monochrome crop"), (15, 15));

        // Frame coded 4:2:0: a field is half a frame, so offsets count 4 lines.
        let bits =
            chroma_header(100, 1, false)
                .bit(false)
                .chain(picture_tail(0, 1, false, [0, 1, 0, 1]));
        assert_eq!(parse(bits).expect("frame coded crop"), (14, 60));

        // 4:2:2 crops two samples wide and one line high.
        let bits =
            chroma_header(122, 2, false)
                .bit(false)
                .chain(picture_tail(0, 0, true, [0, 1, 0, 1]));
        assert_eq!(parse(bits).expect("4:2:2 crop"), (14, 15));
    }

    #[test]
    fn reads_the_multiview_and_fidelity_range_profiles() {
        for profile_idc in [118, 128, 134, 135, 138, 139] {
            let bits = chroma_header(profile_idc, 1, false)
                .bit(false)
                .chain(picture_tail(79, 44, true, [0; 4]));
            assert_eq!(
                parse(bits).expect("profile carries the chroma syntax"),
                (1280, 720)
            );
        }
    }

    #[test]
    fn rejects_a_width_that_overflows() {
        // pic_width_in_mbs_minus1 = u32::MAX: 32 leading zeros, then 32 zero bits.
        let mut bits = chroma_header(100, 1, false)
            .bit(false)
            .ue(0)
            .ue(0)
            .ue(0)
            .ue(0)
            .bit(false);
        for _ in 0..32 {
            bits = bits.bit(false);
        }
        bits = bits.bit(true);
        for _ in 0..32 {
            bits = bits.bit(false);
        }
        let bits = bits.ue(0).bit(true).bit(true).bit(false).bit(false);
        match parse(bits) {
            Err(H264Error {
                value: H264ErrorValue::InvalidDimensions(u32::MAX, 0),
            }) => {}
            other => panic!("expected InvalidDimensions, got {other:?}"),
        }
    }
}
