// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::cmp::Ordering;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::{Add, AddAssign, Sub};

use bitflags::bitflags;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use rand::RngExt;

use crate::srt::crypto::KeySize;
use crate::srt::errors::SrtError;

pub const SRT_HEADER_SIZE: usize = 16;
pub const SRT_MAGIC_CODE: u16 = 0x4A17;
pub const SRT_VERSION_CURRENT: u32 = 0x0001_0500; // SRT v1.5.0
pub const MAX_STREAM_ID_LEN: usize = 512;

/// 31-bit modular packet sequence number (`0 .. 2^31`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct SeqNumber(u32);

impl SeqNumber {
    pub const BITS: u32 = 31;
    pub const MODULO: u32 = 1 << Self::BITS; // 0x8000_0000
    pub const MASK: u32 = Self::MODULO - 1; // 0x7FFF_FFFF
    pub const HALF: u32 = 1 << (Self::BITS - 1); // 0x4000_0000

    #[inline]
    pub fn new(val: u32) -> Result<Self, SrtError> {
        if val > Self::MASK {
            return Err(SrtError::OutOfRange {
                field: "SeqNumber",
                value: val,
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn new_truncate(val: u32) -> Self {
        Self(val & Self::MASK)
    }

    #[inline]
    pub fn random() -> Self {
        Self::new_truncate(rand::rng().random::<u32>())
    }

    #[inline]
    pub const fn as_raw(self) -> u32 {
        self.0
    }

    #[inline]
    #[must_use]
    pub fn increment(&mut self) -> Self {
        let cur = *self;
        *self += 1;
        cur
    }

    /// Signed modular distance `self - base` in `[-(2^30), 2^30)`.
    /// Positive means `self` comes after `base`; negative means `self` precedes `base`.
    #[inline]
    pub const fn offset_from(self, base: Self) -> i32 {
        let diff = self.0.wrapping_sub(base.0) & Self::MASK;
        if diff < Self::HALF {
            diff as i32
        } else {
            ((diff as i64) - (Self::MODULO as i64)) as i32
        }
    }
}

impl Add<u32> for SeqNumber {
    type Output = Self;

    #[inline]
    fn add(self, rhs: u32) -> Self {
        Self::new_truncate(self.0.wrapping_add(rhs))
    }
}

impl AddAssign<u32> for SeqNumber {
    #[inline]
    fn add_assign(&mut self, rhs: u32) {
        *self = *self + rhs;
    }
}

impl Sub<u32> for SeqNumber {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: u32) -> Self {
        Self::new_truncate(self.0.wrapping_sub(rhs))
    }
}

impl Ord for SeqNumber {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.offset_from(*other).cmp(&0)
    }
}

impl PartialOrd for SeqNumber {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SeqNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 26-bit modular message number in SRT Data Packets.
/// (UDTv4's 29-bit field has its top 3 bits carved out by SRT for 2-bit `KK` and 1-bit `R`.)
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct MsgNumber(u32);

impl MsgNumber {
    pub const BITS: u32 = 26;
    pub const MODULO: u32 = 1 << Self::BITS; // 0x0400_0000
    pub const MASK: u32 = Self::MODULO - 1; // 0x03FF_FFFF
    pub const HALF: u32 = 1 << (Self::BITS - 1); // 0x0200_0000
    pub const INITIAL: Self = Self(1);

    #[inline]
    pub fn new(val: u32) -> Result<Self, SrtError> {
        if val > Self::MASK {
            return Err(SrtError::OutOfRange {
                field: "MsgNumber",
                value: val,
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn new_truncate(val: u32) -> Self {
        Self(val & Self::MASK)
    }

    #[inline]
    pub const fn as_raw(self) -> u32 {
        self.0
    }

    #[inline]
    #[must_use]
    pub fn increment(&mut self) -> Self {
        let cur = *self;
        *self += 1;
        cur
    }

    /// Advances message number wrapping `0x03FF_FFFF -> 1` (skipping `0`, matching `libsrt` live mode).
    #[inline]
    #[must_use]
    pub fn increment_nonzero(&mut self) -> Self {
        let cur = *self;
        let next = (self.0 + 1) & Self::MASK;
        self.0 = if next == 0 { 1 } else { next };
        cur
    }

    #[inline]
    pub const fn offset_from(self, base: Self) -> i32 {
        let diff = self.0.wrapping_sub(base.0) & Self::MASK;
        if diff < Self::HALF {
            diff as i32
        } else {
            ((diff as i64) - (Self::MODULO as i64)) as i32
        }
    }
}

impl Add<u32> for MsgNumber {
    type Output = Self;

    #[inline]
    fn add(self, rhs: u32) -> Self {
        Self::new_truncate(self.0.wrapping_add(rhs))
    }
}

impl AddAssign<u32> for MsgNumber {
    #[inline]
    fn add_assign(&mut self, rhs: u32) {
        *self = *self + rhs;
    }
}

impl Sub<u32> for MsgNumber {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: u32) -> Self {
        Self::new_truncate(self.0.wrapping_sub(rhs))
    }
}

impl Ord for MsgNumber {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.offset_from(*other).cmp(&0)
    }
}

impl PartialOrd for MsgNumber {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for MsgNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

bitflags! {
    /// Position of a Data Packet within a message (`FF` bits 7..6 of header byte 4).
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct PacketLocation: u8 {
        const MIDDLE = 0b0000_0000;
        const LAST   = 0b0100_0000;
        const FIRST  = 0b1000_0000;
        const ONLY   = Self::FIRST.bits() | Self::LAST.bits();
    }
}

/// Key slot (`KK` bits 4..3 of header byte 4) indicating which SEK encrypts the Data Packet payload.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum DataEncryption {
    #[default]
    None = 0b0000_0000,
    Even = 0b0000_1000,
    Odd = 0b0001_0000,
}

impl DataEncryption {
    #[inline]
    pub fn from_header_byte(byte: u8) -> Result<Self, SrtError> {
        match byte & 0b0001_1000 {
            0b0000_0000 => Ok(Self::None),
            0b0000_1000 => Ok(Self::Even),
            0b0001_0000 => Ok(Self::Odd),
            bits => Err(SrtError::InvalidDataEncryption(bits)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataPacket {
    pub seq_number: SeqNumber,
    pub message_loc: PacketLocation,
    pub in_order: bool,
    pub encryption: DataEncryption,
    pub retransmitted: bool,
    pub message_number: MsgNumber,
    pub timestamp: u32,
    pub dest_sockid: u32,
    pub payload: Bytes,
}

impl DataPacket {
    pub fn parse(raw: &Bytes) -> Result<Self, SrtError> {
        if raw.len() < SRT_HEADER_SIZE {
            return Err(SrtError::PacketTooShort {
                expected: SRT_HEADER_SIZE,
                actual: raw.len(),
            });
        }
        let mut hdr = &raw[..SRT_HEADER_SIZE];
        let w0 = hdr.get_u32();
        if (w0 & 0x8000_0000) != 0 {
            return Err(SrtError::MalformedPacket(
                "expected MSB=0 for SRT data packet",
            ));
        }
        let seq_number = SeqNumber::new_truncate(w0);

        let w1 = hdr.get_u32();
        let flags_byte = (w1 >> 24) as u8;
        let message_loc = PacketLocation::from_bits_truncate(flags_byte & 0b1100_0000);
        let in_order = (flags_byte & 0b0010_0000) != 0;
        let encryption = DataEncryption::from_header_byte(flags_byte)?;
        let retransmitted = (flags_byte & 0b0000_0100) != 0;
        let message_number = MsgNumber::new_truncate(w1);

        let timestamp = hdr.get_u32();
        let dest_sockid = hdr.get_u32();

        Ok(Self {
            seq_number,
            message_loc,
            in_order,
            encryption,
            retransmitted,
            message_number,
            timestamp,
            dest_sockid,
            payload: raw.slice(SRT_HEADER_SIZE..),
        })
    }

    pub fn encode(&self, out: &mut BytesMut) {
        out.reserve(SRT_HEADER_SIZE + self.payload.len());
        out.put_u32(self.seq_number.as_raw());
        let flags_byte = self.message_loc.bits()
            | (u8::from(self.in_order) << 5)
            | (self.encryption as u8)
            | (u8::from(self.retransmitted) << 2);
        let w1 = (u32::from(flags_byte) << 24) | self.message_number.as_raw();
        out.put_u32(w1);
        out.put_u32(self.timestamp);
        out.put_u32(self.dest_sockid);
        out.extend_from_slice(&self.payload);
    }

    pub fn to_bytes(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(SRT_HEADER_SIZE + self.payload.len());
        self.encode(&mut buf);
        buf.freeze()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SrtPacket {
    Data(DataPacket),
    Control(ControlPacket),
}

impl SrtPacket {
    #[inline]
    pub fn parse(raw: &Bytes) -> Result<Self, SrtError> {
        Self::parse_with_addr_family(raw, None)
    }

    pub fn parse_with_addr_family(raw: &Bytes, is_ipv6: Option<bool>) -> Result<Self, SrtError> {
        if raw.len() < SRT_HEADER_SIZE {
            return Err(SrtError::PacketTooShort {
                expected: SRT_HEADER_SIZE,
                actual: raw.len(),
            });
        }
        if (raw[0] & 0x80) == 0 {
            Ok(Self::Data(DataPacket::parse(raw)?))
        } else {
            Ok(Self::Control(ControlPacket::parse_slice(raw, is_ipv6)?))
        }
    }

    /// Fast-path peek of `dest_sockid` (bytes `12..16`) for zero-parse O(1) UDP socket demuxing.
    #[inline]
    pub fn peek_dest_sockid(raw: &[u8]) -> Result<u32, SrtError> {
        if raw.len() < SRT_HEADER_SIZE {
            return Err(SrtError::PacketTooShort {
                expected: SRT_HEADER_SIZE,
                actual: raw.len(),
            });
        }
        Ok(u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]))
    }

    #[inline]
    pub fn timestamp(&self) -> u32 {
        match self {
            Self::Data(d) => d.timestamp,
            Self::Control(c) => c.timestamp,
        }
    }

    #[inline]
    pub fn dest_sockid(&self) -> u32 {
        match self {
            Self::Data(d) => d.dest_sockid,
            Self::Control(c) => c.dest_sockid,
        }
    }

    pub fn encode(&self, out: &mut BytesMut) {
        match self {
            Self::Data(d) => d.encode(out),
            Self::Control(c) => c.encode(out),
        }
    }

    pub fn to_bytes(&self) -> Bytes {
        match self {
            Self::Data(d) => d.to_bytes(),
            Self::Control(c) => c.to_bytes(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlPacket {
    pub timestamp: u32,
    pub dest_sockid: u32,
    pub control_type: ControlType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlType {
    Handshake(Box<HandshakeControlInfo>),
    KeepAlive,
    Ack(AckControlInfo),
    Nak(Vec<LossRange>),
    CongestionWarning,
    Shutdown,
    AckAck(u32),
    DropReq {
        msg_id: u32,
        first_seq: SeqNumber,
        last_seq: SeqNumber,
    },
    PeerError(u32),
    Srt(SrtControlPacket),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub struct AckStats {
    pub rtt_us: u32,
    pub rtt_var_us: u32,
    pub available_buffer_pkts: u32,
    pub pkt_recv_rate: Option<u32>,
    pub link_capacity: Option<u32>,
    pub byte_recv_rate: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AckControlInfo {
    Lite {
        ack_seq: SeqNumber,
    },
    Small {
        ack_seq: SeqNumber,
        stats: AckStats,
    },
    Full {
        ack_number: u32,
        ack_seq: SeqNumber,
        stats: Option<AckStats>,
    },
}

impl AckControlInfo {
    #[inline]
    pub fn ack_seq(&self) -> SeqNumber {
        match *self {
            Self::Lite { ack_seq } | Self::Small { ack_seq, .. } | Self::Full { ack_seq, .. } => {
                ack_seq
            }
        }
    }

    #[inline]
    pub fn ack_number(&self) -> Option<u32> {
        match *self {
            Self::Full { ack_number, .. } => Some(ack_number),
            Self::Lite { .. } | Self::Small { .. } => None,
        }
    }

    #[inline]
    pub fn stats(&self) -> Option<&AckStats> {
        match self {
            Self::Small { stats, .. } => Some(stats),
            Self::Full { stats, .. } => stats.as_ref(),
            Self::Lite { .. } => None,
        }
    }
}

/// Inclusive sequence range `[first, last]` in a NAK loss report.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LossRange {
    pub first: SeqNumber,
    pub last: SeqNumber,
}

impl LossRange {
    #[inline]
    pub const fn single(seq: SeqNumber) -> Self {
        Self {
            first: seq,
            last: seq,
        }
    }

    #[inline]
    pub const fn new(first: SeqNumber, last: SeqNumber) -> Self {
        Self { first, last }
    }

    /// Number of lost sequence numbers represented by this range.
    #[inline]
    pub fn count(self) -> Result<u32, SrtError> {
        let diff = self.last.offset_from(self.first);
        if diff < 0 {
            return Err(SrtError::MalformedPacket(
                "inverted sequence range in NAK loss list",
            ));
        }
        Ok((diff as u32) + 1)
    }
}

/// Compresses a sorted slice of lost sequence numbers into compact NAK `LossRange` entries.
pub fn compress_loss_seqs(seqs: &[SeqNumber]) -> Vec<LossRange> {
    let mut ranges = Vec::new();
    let mut iter = seqs.iter().copied();
    let Some(mut start) = iter.next() else {
        return ranges;
    };
    let mut end = start;

    for seq in iter {
        if seq == end {
            continue;
        }
        if seq == end + 1 {
            end = seq;
        } else {
            ranges.push(LossRange::new(start, end));
            start = seq;
            end = seq;
        }
    }
    ranges.push(LossRange::new(start, end));
    ranges
}

/// Expands NAK `LossRange` entries into individual sequence numbers, bounded by `max_items`
/// to prevent amplification/OOM from crafted ranges.
pub fn decompress_loss_ranges(
    ranges: &[LossRange],
    max_items: usize,
) -> Result<Vec<SeqNumber>, SrtError> {
    let mut out = Vec::new();
    for range in ranges {
        let count = range.count()? as usize;
        if out.len().saturating_add(count) > max_items {
            return Err(SrtError::MalformedPacket(
                "NAK loss range exceeds maximum allowed packet count",
            ));
        }
        out.reserve(count);
        let mut cur = range.first;
        for _ in 0..count {
            out.push(cur);
            cur += 1;
        }
    }
    Ok(out)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SocketType {
    Stream = 1,
    Datagram = 2,
}

impl SocketType {
    pub fn from_u16(val: u16) -> Result<Self, SrtError> {
        match val {
            1 => Ok(Self::Stream),
            2 => Ok(Self::Datagram),
            other => Err(SrtError::InvalidSocketType(other)),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ShakeType {
    Induction,
    Waveahand,
    Conclusion,
    Agreement,
    Rejection(RejectReason),
}

impl ShakeType {
    pub fn from_i32(val: i32) -> Result<Self, SrtError> {
        match val {
            1 => Ok(Self::Induction),
            0 => Ok(Self::Waveahand),
            -1 => Ok(Self::Conclusion),
            -2 => Ok(Self::Agreement),
            v if v >= 1000 => Ok(Self::Rejection(RejectReason::from_code(v))),
            other => Err(SrtError::InvalidShakeType(other)),
        }
    }

    pub fn to_i32(self) -> i32 {
        match self {
            Self::Induction => 1,
            Self::Waveahand => 0,
            Self::Conclusion => -1,
            Self::Agreement => -2,
            Self::Rejection(r) => r.code(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CoreRejectReason {
    System = 1001,
    Peer = 1002,
    Resource = 1003,
    Rogue = 1004,
    Backlog = 1005,
    Ipe = 1006,
    Close = 1007,
    Version = 1008,
    RdvCookie = 1009,
    BadSecret = 1010,
    Unsecure = 1011,
    MessageApi = 1012,
    Congestion = 1013,
    Filter = 1014,
    Group = 1015,
    Timeout = 1016,
}

impl CoreRejectReason {
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            1001 => Some(Self::System),
            1002 => Some(Self::Peer),
            1003 => Some(Self::Resource),
            1004 => Some(Self::Rogue),
            1005 => Some(Self::Backlog),
            1006 => Some(Self::Ipe),
            1007 => Some(Self::Close),
            1008 => Some(Self::Version),
            1009 => Some(Self::RdvCookie),
            1010 => Some(Self::BadSecret),
            1011 => Some(Self::Unsecure),
            1012 => Some(Self::MessageApi),
            1013 => Some(Self::Congestion),
            1014 => Some(Self::Filter),
            1015 => Some(Self::Group),
            1016 => Some(Self::Timeout),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ServerRejectReason {
    Fallback = 2000,
    KeyNotSup = 2001,
    Filepath = 2002,
    HostNotFound = 2003,
    BadRequest = 2400,
    Unauthorized = 2401,
    Overload = 2402,
    Forbidden = 2403,
    NotFound = 2404,
    BadMode = 2405,
    Unacceptable = 2406,
    Conflict = 2409,
    NotSupMedia = 2415,
    Locked = 2423,
    FailedDepend = 2424,
    InternalServerError = 2500,
    Unimplemented = 2501,
    Gateway = 2502,
    Down = 2503,
    Version = 2505,
    NoRoom = 2507,
}

impl ServerRejectReason {
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            2000 => Some(Self::Fallback),
            2001 => Some(Self::KeyNotSup),
            2002 => Some(Self::Filepath),
            2003 => Some(Self::HostNotFound),
            2400 => Some(Self::BadRequest),
            2401 => Some(Self::Unauthorized),
            2402 => Some(Self::Overload),
            2403 => Some(Self::Forbidden),
            2404 => Some(Self::NotFound),
            2405 => Some(Self::BadMode),
            2406 => Some(Self::Unacceptable),
            2409 => Some(Self::Conflict),
            2415 => Some(Self::NotSupMedia),
            2423 => Some(Self::Locked),
            2424 => Some(Self::FailedDepend),
            2500 => Some(Self::InternalServerError),
            2501 => Some(Self::Unimplemented),
            2502 => Some(Self::Gateway),
            2503 => Some(Self::Down),
            2505 => Some(Self::Version),
            2507 => Some(Self::NoRoom),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RejectReason {
    Core(CoreRejectReason),
    Server(ServerRejectReason),
    Other(i32),
}

impl RejectReason {
    pub fn from_code(code: i32) -> Self {
        if let Some(c) = CoreRejectReason::from_code(code) {
            Self::Core(c)
        } else if let Some(s) = ServerRejectReason::from_code(code) {
            Self::Server(s)
        } else {
            Self::Other(code)
        }
    }

    pub const fn code(self) -> i32 {
        match self {
            Self::Core(c) => c as i32,
            Self::Server(s) => s as i32,
            Self::Other(v) => v,
        }
    }
}

impl From<CoreRejectReason> for RejectReason {
    fn from(v: CoreRejectReason) -> Self {
        Self::Core(v)
    }
}

impl From<ServerRejectReason> for RejectReason {
    fn from(v: ServerRejectReason) -> Self {
        Self::Server(v)
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(c) => write!(f, "{c:?}({})", *c as i32),
            Self::Server(s) => write!(f, "{s:?}({})", *s as i32),
            Self::Other(v) => write!(f, "Reject({v})"),
        }
    }
}

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
    pub struct HsExtFlags: u16 {
        const HS     = 0x0001;
        const KM     = 0x0002;
        const CONFIG = 0x0004;
    }
}

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct SrtShakeFlags: u32 {
        const TSBPDSND      = 0x0000_0001;
        const TSBPDRCV      = 0x0000_0002;
        const HAICRYPT      = 0x0000_0004;
        const TLPKTDROP     = 0x0000_0008;
        const NAKREPORT     = 0x0000_0010;
        const REXMITFLG     = 0x0000_0020;
        const STREAM        = 0x0000_0040;
        const PACKET_FILTER = 0x0000_0080;
        const SECDIST       = 0x0000_0100;

        /// Standard Live SRT capability flags advertised by xiu (`0x3F`).
        const LIVE_DEFAULT  = Self::TSBPDSND.bits()
            | Self::TSBPDRCV.bits()
            | Self::HAICRYPT.bits()
            | Self::TLPKTDROP.bits()
            | Self::NAKREPORT.bits()
            | Self::REXMITFLG.bits();
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SrtHsExtension {
    pub srt_version: u32,
    pub flags: SrtShakeFlags,
    /// Sender of this message's local TSBPD receive latency (upper 16 bits of word 2).
    pub recv_tsbpd_delay_ms: u16,
    /// Sender of this message's local TSBPD send latency (lower 16 bits of word 2).
    pub send_tsbpd_delay_ms: u16,
}

impl SrtHsExtension {
    pub fn parse(buf: &mut &[u8]) -> Result<Self, SrtError> {
        if buf.len() < 12 {
            return Err(SrtError::PacketTooShort {
                expected: 12,
                actual: buf.len(),
            });
        }
        let srt_version = buf.get_u32();
        let flags = SrtShakeFlags::from_bits_retain(buf.get_u32());
        let recv_tsbpd_delay_ms = buf.get_u16();
        let send_tsbpd_delay_ms = buf.get_u16();
        Ok(Self {
            srt_version,
            flags,
            recv_tsbpd_delay_ms,
            send_tsbpd_delay_ms,
        })
    }

    pub fn encode(&self, out: &mut BytesMut) {
        out.put_u32(self.srt_version);
        out.put_u32(self.flags.bits());
        out.put_u16(self.recv_tsbpd_delay_ms);
        out.put_u16(self.send_tsbpd_delay_ms);
    }
}

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct KmKeyFlags: u8 {
        const EVEN = 0b01;
        const ODD  = 0b10;
    }
}

/// HaiCrypt Keying Material Message (`KMREQ` / successful `KMRSP`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyingMaterialMessage {
    pub key_flags: KmKeyFlags,
    pub keki: u32,
    pub cipher: u8,
    pub auth: u8,
    pub key_size: KeySize,
    pub salt: [u8; 16],
    pub wrapped_keys: Vec<u8>,
}

impl KeyingMaterialMessage {
    /// 15-bit `"HAI"` signature: `((b'H' - 0x40) << 10) | ((b'A' - 0x40) << 5) | (b'I' - 0x40) = 0x2029`.
    pub const HAI_SIGN: u16 = 0x2029;
    pub const PT_KMMSG: u8 = 2;
    pub const CIPHER_AES_CTR: u8 = 2;
    pub const AUTH_NONE: u8 = 0;
    pub const SE_LIVE_SRT: u8 = 2;

    pub fn parse(buf: &mut &[u8]) -> Result<Self, SrtError> {
        if buf.len() < 16 {
            return Err(SrtError::PacketTooShort {
                expected: 16,
                actual: buf.len(),
            });
        }
        let vers_pt = buf.get_u8();
        let s_bit = vers_pt >> 7;
        let version = (vers_pt >> 4) & 0x07;
        let pt = vers_pt & 0x0F;
        if s_bit != 0 || version != 1 || pt != Self::PT_KMMSG {
            return Err(SrtError::MalformedPacket(
                "invalid KMmsg version or packet type",
            ));
        }

        let sign = buf.get_u16();
        if sign != Self::HAI_SIGN {
            return Err(SrtError::MalformedPacket("invalid KMmsg HAI signature"));
        }

        let kf_raw = buf.get_u8() & 0b0000_0011;
        let key_flags = KmKeyFlags::from_bits_truncate(kf_raw);
        let key_count = key_flags.bits().count_ones() as usize;
        if key_count == 0 {
            return Err(SrtError::MalformedPacket(
                "KMmsg contains neither EVEN nor ODD key flag",
            ));
        }

        let keki = buf.get_u32();
        let cipher = buf.get_u8();
        let auth = buf.get_u8();
        let se = buf.get_u8();
        let _resv1 = buf.get_u8();
        if se != Self::SE_LIVE_SRT {
            return Err(SrtError::MalformedPacket(
                "KMmsg stream encapsulation is not SRT (2)",
            ));
        }

        let _resv2 = buf.get_u16();
        let salt_len = usize::from(buf.get_u8()) * 4;
        let key_len = usize::from(buf.get_u8()) * 4;
        if salt_len != 16 {
            return Err(SrtError::InvalidSaltLength(salt_len));
        }
        let key_size = KeySize::from_bytes(key_len)?;
        let wrapped_len = key_count * key_len + 8;

        if buf.len() < salt_len + wrapped_len {
            return Err(SrtError::PacketTooShort {
                expected: 16 + salt_len + wrapped_len,
                actual: 16 + buf.len(),
            });
        }

        let mut salt = [0u8; 16];
        buf.copy_to_slice(&mut salt);
        let mut wrapped_keys = vec![0u8; wrapped_len];
        buf.copy_to_slice(&mut wrapped_keys);

        Ok(Self {
            key_flags,
            keki,
            cipher,
            auth,
            key_size,
            salt,
            wrapped_keys,
        })
    }

    pub fn size_words(&self) -> u16 {
        ((16 + self.salt.len() + self.wrapped_keys.len()) / 4) as u16
    }

    pub fn encode(&self, out: &mut BytesMut) {
        out.reserve(16 + self.salt.len() + self.wrapped_keys.len());
        out.put_u8((1 << 4) | Self::PT_KMMSG);
        out.put_u16(Self::HAI_SIGN);
        out.put_u8(self.key_flags.bits());
        out.put_u32(self.keki);
        out.put_u8(self.cipher);
        out.put_u8(self.auth);
        out.put_u8(Self::SE_LIVE_SRT);
        out.put_u8(0); // resv1
        out.put_u16(0); // resv2
        out.put_u8((self.salt.len() / 4) as u8);
        out.put_u8((self.key_size.as_usize() / 4) as u8);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.wrapped_keys);
    }
}

/// `SRT_CMD_KMRSP` payload: either echoed/independent `KeyingMaterialMessage` on success,
/// or a single 32-bit `SRT_KM_STATE` error word (`3=NOSECRET`, `4=BADSECRET`, etc.).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KmResponse {
    Material(KeyingMaterialMessage),
    Error(u32),
}

impl KmResponse {
    pub fn parse(buf: &mut &[u8]) -> Result<Self, SrtError> {
        if buf.len() == 4 {
            Ok(Self::Error(buf.get_u32()))
        } else {
            Ok(Self::Material(KeyingMaterialMessage::parse(buf)?))
        }
    }

    pub fn size_words(&self) -> u16 {
        match self {
            Self::Material(km) => km.size_words(),
            Self::Error(_) => 1,
        }
    }

    pub fn encode(&self, out: &mut BytesMut) {
        match self {
            Self::Material(km) => km.encode(out),
            Self::Error(state) => out.put_u32(*state),
        }
    }
}

/// SRT-specific extension message carried inside HSv5 Handshake or `0x7FFF` `UMSG_EXT` Control Packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SrtControlPacket {
    Reject,
    HandshakeRequest(SrtHsExtension),
    HandshakeResponse(SrtHsExtension),
    KeyRefreshRequest(KeyingMaterialMessage),
    KeyRefreshResponse(KmResponse),
    StreamId(String),
    Congestion(String),
}

impl SrtControlPacket {
    pub const CMD_REJECT: u16 = 0;
    pub const CMD_HSREQ: u16 = 1;
    pub const CMD_HSRSP: u16 = 2;
    pub const CMD_KMREQ: u16 = 3;
    pub const CMD_KMRSP: u16 = 4;
    pub const CMD_SID: u16 = 5;
    pub const CMD_CONGESTION: u16 = 6;

    pub fn type_id(&self) -> u16 {
        match self {
            Self::Reject => Self::CMD_REJECT,
            Self::HandshakeRequest(_) => Self::CMD_HSREQ,
            Self::HandshakeResponse(_) => Self::CMD_HSRSP,
            Self::KeyRefreshRequest(_) => Self::CMD_KMREQ,
            Self::KeyRefreshResponse(_) => Self::CMD_KMRSP,
            Self::StreamId(_) => Self::CMD_SID,
            Self::Congestion(_) => Self::CMD_CONGESTION,
        }
    }

    pub fn size_words(&self) -> u16 {
        match self {
            Self::Reject => 0,
            Self::HandshakeRequest(_) | Self::HandshakeResponse(_) => 3,
            Self::KeyRefreshRequest(km) => km.size_words(),
            Self::KeyRefreshResponse(rsp) => rsp.size_words(),
            Self::StreamId(s) | Self::Congestion(s) => s.len().div_ceil(4) as u16,
        }
    }

    pub fn parse(cmd_type: u16, buf: &mut &[u8]) -> Result<Self, SrtError> {
        match cmd_type {
            Self::CMD_REJECT => Ok(Self::Reject),
            Self::CMD_HSREQ => Ok(Self::HandshakeRequest(SrtHsExtension::parse(buf)?)),
            Self::CMD_HSRSP => Ok(Self::HandshakeResponse(SrtHsExtension::parse(buf)?)),
            Self::CMD_KMREQ => Ok(Self::KeyRefreshRequest(KeyingMaterialMessage::parse(buf)?)),
            Self::CMD_KMRSP => Ok(Self::KeyRefreshResponse(KmResponse::parse(buf)?)),
            Self::CMD_SID => {
                let sid = decode_sid_le_words(buf)?;
                if sid.len() > MAX_STREAM_ID_LEN {
                    return Err(SrtError::StreamIdTooLong(sid.len()));
                }
                Ok(Self::StreamId(sid))
            }
            Self::CMD_CONGESTION => Ok(Self::Congestion(decode_sid_le_words(buf)?)),
            other => Err(SrtError::UnsupportedExtension(other)),
        }
    }

    pub fn encode(&self, out: &mut BytesMut) {
        match self {
            Self::Reject => {}
            Self::HandshakeRequest(hs) | Self::HandshakeResponse(hs) => hs.encode(out),
            Self::KeyRefreshRequest(km) => km.encode(out),
            Self::KeyRefreshResponse(rsp) => rsp.encode(out),
            Self::StreamId(s) | Self::Congestion(s) => encode_sid_le_words(s, out),
        }
    }
}

/// Encodes an SRT string extension (`SRT_CMD_SID` / `SRT_CMD_CONGESTION`) using SRT's
/// 32-bit Little-Endian word byte-swap layout (zero-padded to 4-byte boundary before reversal).
/// For example, `"abcd"` becomes `[b'd', b'c', b'b', b'a']`, and `"abc"` becomes `[0, b'c', b'b', b'a']`.
pub fn encode_sid_le_words(s: &str, out: &mut BytesMut) {
    let bytes = s.as_bytes();
    out.reserve(bytes.len().div_ceil(4) * 4);
    let (chunks, rem) = bytes.as_chunks::<4>();
    for chunk in chunks {
        out.extend_from_slice(&[chunk[3], chunk[2], chunk[1], chunk[0]]);
    }
    match *rem {
        [] => {}
        [a] => out.extend_from_slice(&[0, 0, 0, a]),
        [a, b] => out.extend_from_slice(&[0, 0, b, a]),
        [a, b, c] => out.extend_from_slice(&[0, c, b, a]),
        _ => unreachable!(),
    }
}

/// Decodes an SRT 32-bit Little-Endian word byte-swapped string extension (`SRT_CMD_SID`).
pub fn decode_sid_le_words(buf: &mut &[u8]) -> Result<String, SrtError> {
    if !buf.len().is_multiple_of(4) {
        return Err(SrtError::MalformedPacket(
            "SRT string extension byte length is not a multiple of 4",
        ));
    }
    let mut raw = Vec::with_capacity(buf.len());
    while buf.len() >= 4 {
        let b0 = buf[0];
        let b1 = buf[1];
        let b2 = buf[2];
        let b3 = buf[3];
        buf.advance(4);
        raw.extend_from_slice(&[b3, b2, b1, b0]);
    }
    while raw.last() == Some(&0) {
        raw.pop();
    }
    String::from_utf8(raw).map_err(|_| SrtError::InvalidStreamIdUtf8)
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HsV5Info {
    /// Advertised or negotiated PBKEYLEN in bytes (`None` = `0`, `Some(Aes128|Aes192|Aes256)`).
    pub crypto_size: Option<KeySize>,
    pub ext_hs: Option<SrtControlPacket>,
    pub ext_km: Option<SrtControlPacket>,
    pub sid: Option<String>,
    pub congestion: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandshakeVsInfo {
    V4(SocketType),
    V5(HsV5Info),
}

impl HandshakeVsInfo {
    #[inline]
    pub const fn version(&self) -> i32 {
        match self {
            Self::V4(_) => 4,
            Self::V5(_) => 5,
        }
    }

    pub fn encode_type_word(&self, shake_type: ShakeType) -> u32 {
        match self {
            Self::V4(sock_ty) => *sock_ty as u32,
            Self::V5(hs) => {
                let enc_bits = hs.crypto_size.map_or(0, |k| (k.as_usize() as u32) >> 3);
                let lower = if shake_type == ShakeType::Induction {
                    u32::from(SRT_MAGIC_CODE)
                } else {
                    let mut flags = HsExtFlags::empty();
                    if hs.ext_hs.is_some() {
                        flags |= HsExtFlags::HS;
                    }
                    if hs.ext_km.is_some() {
                        flags |= HsExtFlags::KM;
                    }
                    if hs.sid.is_some() || hs.congestion.is_some() {
                        flags |= HsExtFlags::CONFIG;
                    }
                    u32::from(flags.bits())
                };
                (enc_bits << 16) | lower
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandshakeControlInfo {
    pub init_seq_num: SeqNumber,
    pub max_packet_size: u32,
    pub max_flow_window: u32,
    pub shake_type: ShakeType,
    pub socket_id: u32,
    pub syn_cookie: i32,
    pub peer_addr: IpAddr,
    pub info: HandshakeVsInfo,
}

impl HandshakeControlInfo {
    const BASE_CIF_SIZE: usize = 8 * 4 + 16; // 48 bytes

    pub fn parse(buf: &mut &[u8], is_ipv6: Option<bool>) -> Result<Self, SrtError> {
        if buf.len() < Self::BASE_CIF_SIZE {
            return Err(SrtError::PacketTooShort {
                expected: Self::BASE_CIF_SIZE,
                actual: buf.len(),
            });
        }
        let udt_version = buf.get_i32();
        if udt_version != 4 && udt_version != 5 {
            return Err(SrtError::UnsupportedUdtVersion(udt_version));
        }

        let upper_enc = buf.get_u16();
        let lower_type_or_flags = buf.get_u16();
        let init_seq_num = SeqNumber::new_truncate(buf.get_u32());
        let max_packet_size = buf.get_u32();
        let max_flow_window = buf.get_u32();
        let shake_type = ShakeType::from_i32(buf.get_i32())?;
        let socket_id = buf.get_u32();
        let syn_cookie = buf.get_i32();

        let mut ip_raw = [0u8; 16];
        buf.copy_to_slice(&mut ip_raw);
        let use_ipv6 = is_ipv6.unwrap_or(ip_raw[4..16] != [0u8; 12]);
        let peer_addr = if use_ipv6 {
            IpAddr::V6(Ipv6Addr::from(ip_raw))
        } else {
            let v4 = u32::from_le_bytes([ip_raw[0], ip_raw[1], ip_raw[2], ip_raw[3]]);
            IpAddr::V4(Ipv4Addr::from(v4))
        };

        let info = if udt_version == 4 {
            HandshakeVsInfo::V4(SocketType::from_u16(lower_type_or_flags)?)
        } else {
            let crypto_bytes = usize::from(upper_enc) << 3;
            let crypto_size = if crypto_bytes == 0 {
                None
            } else {
                KeySize::from_bytes(crypto_bytes).ok()
            };

            if shake_type == ShakeType::Induction {
                if lower_type_or_flags != SRT_MAGIC_CODE {
                    return Err(SrtError::MalformedPacket(
                        "HSv5 Induction packet missing SRT_MAGIC_CODE (0x4A17)",
                    ));
                }
                HandshakeVsInfo::V5(HsV5Info {
                    crypto_size,
                    ..HsV5Info::default()
                })
            } else {
                let mut ext_hs = None;
                let mut ext_km = None;
                let mut sid = None;
                let mut congestion = None;

                while buf.len() >= 4 {
                    let ext_type = buf.get_u16();
                    let ext_words = buf.get_u16();
                    let ext_len = usize::from(ext_words) * 4;
                    if buf.len() < ext_len {
                        return Err(SrtError::PacketTooShort {
                            expected: ext_len,
                            actual: buf.len(),
                        });
                    }
                    let mut ext_slice = &buf[..ext_len];
                    buf.advance(ext_len);

                    match ext_type {
                        SrtControlPacket::CMD_HSREQ | SrtControlPacket::CMD_HSRSP => {
                            ext_hs = Some(SrtControlPacket::parse(ext_type, &mut ext_slice)?);
                        }
                        SrtControlPacket::CMD_KMREQ | SrtControlPacket::CMD_KMRSP => {
                            ext_km = Some(SrtControlPacket::parse(ext_type, &mut ext_slice)?);
                        }
                        SrtControlPacket::CMD_SID => {
                            if let SrtControlPacket::StreamId(s) =
                                SrtControlPacket::parse(ext_type, &mut ext_slice)?
                            {
                                sid = Some(s);
                            }
                        }
                        SrtControlPacket::CMD_CONGESTION => {
                            if let SrtControlPacket::Congestion(c) =
                                SrtControlPacket::parse(ext_type, &mut ext_slice)?
                            {
                                congestion = Some(c);
                            }
                        }
                        other => {
                            tracing::debug!(
                                "ignoring optional SRT handshake extension type={other} len={ext_len}"
                            );
                        }
                    }
                }
                if !buf.is_empty() {
                    return Err(SrtError::MalformedPacket(
                        "trailing non-word-aligned bytes in HSv5 extensions",
                    ));
                }

                HandshakeVsInfo::V5(HsV5Info {
                    crypto_size,
                    ext_hs,
                    ext_km,
                    sid,
                    congestion,
                })
            }
        };

        Ok(Self {
            init_seq_num,
            max_packet_size,
            max_flow_window,
            shake_type,
            socket_id,
            syn_cookie,
            peer_addr,
            info,
        })
    }

    pub fn encode(&self, out: &mut BytesMut) {
        out.reserve(Self::BASE_CIF_SIZE + 64);
        out.put_i32(self.info.version());
        out.put_u32(self.info.encode_type_word(self.shake_type));
        out.put_u32(self.init_seq_num.as_raw());
        out.put_u32(self.max_packet_size);
        out.put_u32(self.max_flow_window);
        out.put_i32(self.shake_type.to_i32());
        out.put_u32(self.socket_id);
        out.put_i32(self.syn_cookie);

        match self.peer_addr {
            IpAddr::V4(v4) => {
                out.put_u32_le(u32::from(v4));
                out.put_bytes(0, 12);
            }
            IpAddr::V6(v6) => {
                out.extend_from_slice(&v6.octets());
            }
        }

        if let HandshakeVsInfo::V5(hs) = &self.info
            && self.shake_type != ShakeType::Induction
        {
            if let Some(ext) = &hs.ext_hs {
                write_tlv_ext(ext, out);
            }
            if let Some(ext) = &hs.ext_km {
                write_tlv_ext(ext, out);
            }
            if let Some(sid) = &hs.sid {
                write_tlv_ext(&SrtControlPacket::StreamId(sid.clone()), out);
            }
            if let Some(cong) = &hs.congestion {
                write_tlv_ext(&SrtControlPacket::Congestion(cong.clone()), out);
            }
        }
    }
}

#[inline]
fn write_tlv_ext(ext: &SrtControlPacket, out: &mut BytesMut) {
    out.put_u16(ext.type_id());
    out.put_u16(ext.size_words());
    ext.encode(out);
}

impl ControlPacket {
    const TYPE_HANDSHAKE: u16 = 0x0000;
    const TYPE_KEEPALIVE: u16 = 0x0001;
    const TYPE_ACK: u16 = 0x0002;
    const TYPE_NAK: u16 = 0x0003;
    const TYPE_CONGESTION: u16 = 0x0004;
    const TYPE_SHUTDOWN: u16 = 0x0005;
    const TYPE_ACKACK: u16 = 0x0006;
    const TYPE_DROPREQ: u16 = 0x0007;
    const TYPE_PEERERROR: u16 = 0x0008;
    const TYPE_SRT_EXT: u16 = 0x7FFF;

    pub fn parse_slice(raw: &[u8], is_ipv6: Option<bool>) -> Result<Self, SrtError> {
        if raw.len() < SRT_HEADER_SIZE {
            return Err(SrtError::PacketTooShort {
                expected: SRT_HEADER_SIZE,
                actual: raw.len(),
            });
        }
        let mut buf = raw;
        let type_word = buf.get_u16();
        if (type_word & 0x8000) == 0 {
            return Err(SrtError::MalformedPacket(
                "expected MSB=1 for SRT control packet",
            ));
        }
        let ctrl_type_id = type_word & 0x7FFF;
        let reserved = buf.get_u16();
        let additional_info = buf.get_u32();
        let timestamp = buf.get_u32();
        let dest_sockid = buf.get_u32();

        let control_type = match ctrl_type_id {
            Self::TYPE_HANDSHAKE => {
                ControlType::Handshake(Box::new(HandshakeControlInfo::parse(&mut buf, is_ipv6)?))
            }
            Self::TYPE_KEEPALIVE => ControlType::KeepAlive,
            Self::TYPE_ACK => {
                if buf.len() < 4 {
                    return Err(SrtError::PacketTooShort {
                        expected: SRT_HEADER_SIZE + 4,
                        actual: raw.len(),
                    });
                }
                let ack_seq = SeqNumber::new_truncate(buf.get_u32());
                let stats = if buf.len() >= 12 {
                    let rtt_us = buf.get_u32();
                    let rtt_var_us = buf.get_u32();
                    let available_buffer_pkts = buf.get_u32();
                    let pkt_recv_rate = (buf.len() >= 4).then(|| buf.get_u32());
                    let link_capacity = (buf.len() >= 4).then(|| buf.get_u32());
                    let byte_recv_rate = (buf.len() >= 4).then(|| buf.get_u32());
                    Some(AckStats {
                        rtt_us,
                        rtt_var_us,
                        available_buffer_pkts,
                        pkt_recv_rate,
                        link_capacity,
                        byte_recv_rate,
                    })
                } else {
                    None
                };

                let ack = if additional_info != 0 {
                    AckControlInfo::Full {
                        ack_number: additional_info,
                        ack_seq,
                        stats,
                    }
                } else if let Some(stats) = stats {
                    AckControlInfo::Small { ack_seq, stats }
                } else {
                    AckControlInfo::Lite { ack_seq }
                };
                ControlType::Ack(ack)
            }
            Self::TYPE_NAK => {
                if !buf.len().is_multiple_of(4) {
                    return Err(SrtError::MalformedPacket(
                        "NAK CIF length is not a multiple of 4 bytes",
                    ));
                }
                let mut ranges = Vec::with_capacity(buf.len() / 4);
                while buf.len() >= 4 {
                    let w0 = buf.get_u32();
                    if (w0 & 0x8000_0000) != 0 {
                        if buf.len() < 4 {
                            return Err(SrtError::MalformedPacket(
                                "unterminated loss range in NAK packet",
                            ));
                        }
                        let w1 = buf.get_u32();
                        if (w1 & 0x8000_0000) != 0 {
                            return Err(SrtError::MalformedPacket(
                                "NAK range end word must have MSB=0",
                            ));
                        }
                        let first = SeqNumber::new_truncate(w0);
                        let last = SeqNumber::new_truncate(w1);
                        let r = LossRange::new(first, last);
                        r.count()?;
                        ranges.push(r);
                    } else {
                        ranges.push(LossRange::single(SeqNumber::new_truncate(w0)));
                    }
                }
                ControlType::Nak(ranges)
            }
            Self::TYPE_CONGESTION => ControlType::CongestionWarning,
            Self::TYPE_SHUTDOWN => ControlType::Shutdown,
            Self::TYPE_ACKACK => ControlType::AckAck(additional_info),
            Self::TYPE_DROPREQ => {
                if buf.len() < 8 {
                    return Err(SrtError::PacketTooShort {
                        expected: SRT_HEADER_SIZE + 8,
                        actual: raw.len(),
                    });
                }
                let first_seq = SeqNumber::new_truncate(buf.get_u32());
                let last_seq = SeqNumber::new_truncate(buf.get_u32());
                ControlType::DropReq {
                    msg_id: additional_info,
                    first_seq,
                    last_seq,
                }
            }
            Self::TYPE_PEERERROR => ControlType::PeerError(additional_info),
            Self::TYPE_SRT_EXT => ControlType::Srt(SrtControlPacket::parse(reserved, &mut buf)?),
            other => return Err(SrtError::UnsupportedControlType(other)),
        };

        Ok(Self {
            timestamp,
            dest_sockid,
            control_type,
        })
    }

    pub fn encode(&self, out: &mut BytesMut) {
        let (ctrl_type_id, reserved, add_info) = match &self.control_type {
            ControlType::Handshake(_) => (Self::TYPE_HANDSHAKE, 0, 0),
            ControlType::KeepAlive => (Self::TYPE_KEEPALIVE, 0, 0),
            ControlType::Ack(ack) => (Self::TYPE_ACK, 0, ack.ack_number().unwrap_or(0)),
            ControlType::Nak(_) => (Self::TYPE_NAK, 0, 0),
            ControlType::CongestionWarning => (Self::TYPE_CONGESTION, 0, 0),
            ControlType::Shutdown => (Self::TYPE_SHUTDOWN, 0, 0),
            ControlType::AckAck(ack_no) => (Self::TYPE_ACKACK, 0, *ack_no),
            ControlType::DropReq { msg_id, .. } => (Self::TYPE_DROPREQ, 0, *msg_id),
            ControlType::PeerError(code) => (Self::TYPE_PEERERROR, 0, *code),
            ControlType::Srt(ext) => (Self::TYPE_SRT_EXT, ext.type_id(), 0),
        };

        out.reserve(SRT_HEADER_SIZE + 32);
        out.put_u16(0x8000 | ctrl_type_id);
        out.put_u16(reserved);
        out.put_u32(add_info);
        out.put_u32(self.timestamp);
        out.put_u32(self.dest_sockid);

        match &self.control_type {
            ControlType::Handshake(hs) => hs.encode(out),
            ControlType::Ack(ack) => {
                out.put_u32(ack.ack_seq().as_raw());
                if let Some(stats) = ack.stats() {
                    out.put_u32(stats.rtt_us);
                    out.put_u32(stats.rtt_var_us);
                    out.put_u32(stats.available_buffer_pkts);
                    if let Some(prr) = stats.pkt_recv_rate {
                        out.put_u32(prr);
                        if let Some(lc) = stats.link_capacity {
                            out.put_u32(lc);
                            if let Some(brr) = stats.byte_recv_rate {
                                out.put_u32(brr);
                            }
                        }
                    }
                }
            }
            ControlType::Nak(ranges) => {
                for r in ranges {
                    encode_loss_range(*r, out);
                }
            }
            ControlType::DropReq {
                first_seq,
                last_seq,
                ..
            } => {
                out.put_u32(first_seq.as_raw());
                out.put_u32(last_seq.as_raw());
            }
            ControlType::KeepAlive
            | ControlType::CongestionWarning
            | ControlType::Shutdown
            | ControlType::AckAck(_)
            | ControlType::PeerError(_) => {
                // `libsrt` and Wireshark expect a 4-byte unused CIF word for these control packets.
                out.put_u32(0);
            }
            ControlType::Srt(ext) => ext.encode(out),
        }
    }

    pub fn to_bytes(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(64);
        self.encode(&mut buf);
        buf.freeze()
    }
}

fn encode_loss_range(range: LossRange, out: &mut BytesMut) {
    if range.first == range.last {
        out.put_u32(range.first.as_raw());
    } else if range.first.as_raw() < range.last.as_raw() {
        out.put_u32(0x8000_0000 | range.first.as_raw());
        out.put_u32(range.last.as_raw());
    } else {
        // Range wraps across `0x7FFF_FFFF -> 0`: split into two non-wrapping wire segments
        // for strict `libsrt` receiver compatibility.
        let max_seq = SeqNumber::new_truncate(SeqNumber::MASK);
        let zero_seq = SeqNumber::new_truncate(0);
        encode_loss_range(LossRange::new(range.first, max_seq), out);
        encode_loss_range(LossRange::new(zero_seq, range.last), out);
    }
}
