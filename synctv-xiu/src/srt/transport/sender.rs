// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::srt::errors::SrtError;
use crate::srt::handshake::NegotiatedSession;
use crate::srt::packet::{
    AckControlInfo, ControlPacket, ControlType, DataEncryption, DataPacket, LossRange, MsgNumber,
    PacketLocation, SeqNumber, SrtShakeFlags,
};

const MIN_DROP_THRESHOLD: Duration = Duration::from_millis(20);

#[derive(Clone, Debug)]
struct SentEntry {
    pkt: DataPacket,
    sent_at: Instant,
}

/// Sans-IO SRT Live Sender state machine:
/// - `<= 1316B` (`max_ts_payload_size`) live message slicing (`PacketLocation::ONLY`)
/// - Power-of-two circular retransmission ring (default `8192` packets)
/// - Immediate `NAK` retransmission (`retransmitted = 1`)
/// - `ACK` sliding window release + `ACKACK` echo
/// - Automatic `DropReq` generation when unacknowledged head exceeds `latency_ms * 1.25`
#[derive(Debug)]
pub struct LiveSender {
    peer_sockid: u32,
    capacity: usize,
    mask: usize,
    slots: Box<[Option<SentEntry>]>,
    max_payload_size: usize,
    drop_threshold: Duration,
    use_rexmit_flag: bool,

    next_seq: SeqNumber,
    oldest_unacked_seq: SeqNumber,
    next_msg_num: MsgNumber,

    retransmitted_pkts: u64,
    dropped_pkts: u64,
}

impl LiveSender {
    pub fn new(session: &NegotiatedSession) -> Self {
        let cap = (session.max_flow_window as usize)
            .clamp(64, 32_768)
            .next_power_of_two();
        let slots = (0..cap)
            .map(|_| None)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        // `latency_ms * 1.25` in microseconds (`1250 * latency_ms`), floored at 20ms.
        let drop_threshold = Duration::from_micros(u64::from(session.send_latency_ms) * 1_250)
            .max(MIN_DROP_THRESHOLD);
        let use_rexmit_flag = session.peer_flags.contains(SrtShakeFlags::REXMITFLG);

        Self {
            peer_sockid: session.peer_socket_id,
            capacity: cap,
            mask: cap - 1,
            slots,
            max_payload_size: session.max_ts_payload_size.max(188),
            drop_threshold,
            use_rexmit_flag,
            next_seq: session.init_send_seq,
            oldest_unacked_seq: session.init_send_seq,
            next_msg_num: MsgNumber::INITIAL,
            retransmitted_pkts: 0,
            dropped_pkts: 0,
        }
    }

    #[inline]
    pub const fn next_seq(&self) -> SeqNumber {
        self.next_seq
    }

    #[inline]
    pub const fn oldest_unacked_seq(&self) -> SeqNumber {
        self.oldest_unacked_seq
    }

    #[inline]
    pub fn in_flight(&self) -> usize {
        self.next_seq.offset_from(self.oldest_unacked_seq).max(0) as usize
    }

    #[inline]
    pub const fn retransmitted_packets(&self) -> u64 {
        self.retransmitted_pkts
    }

    #[inline]
    pub const fn dropped_packets(&self) -> u64 {
        self.dropped_pkts
    }

    #[inline]
    fn slot_index(&self, seq: SeqNumber) -> usize {
        (seq.as_raw() as usize) & self.mask
    }

    /// Splits `payload` into `<= max_payload_size` chunks, seals (encrypts) each DataPacket,
    /// stores it in the retransmission ring, and appends wire packets to `out_data`.
    pub fn send_payload(
        &mut self,
        now: Instant,
        ts_us: u32,
        payload: &Bytes,
        session: &NegotiatedSession,
        out_data: &mut Vec<Bytes>,
        out_ctrl: &mut Vec<ControlPacket>,
    ) -> Result<(), SrtError> {
        if payload.is_empty() {
            return Ok(());
        }

        self.evict_expired(now, ts_us, false, out_ctrl);

        let mut offset = 0usize;
        while offset < payload.len() {
            let end = (offset + self.max_payload_size).min(payload.len());
            let chunk = payload.slice(offset..end);
            offset = end;

            if self.in_flight() >= self.capacity {
                self.evict_expired(now, ts_us, true, out_ctrl);
            }

            let seq = self.next_seq.increment();
            let msg_num = self.next_msg_num.increment_nonzero();
            let mut pkt = DataPacket {
                seq_number: seq,
                message_loc: PacketLocation::ONLY,
                in_order: false,
                encryption: DataEncryption::None,
                retransmitted: false,
                message_number: msg_num,
                timestamp: ts_us,
                dest_sockid: self.peer_sockid,
                payload: chunk,
            };
            session.seal_data_packet(&mut pkt)?;
            let wire = pkt.to_bytes();

            let idx = self.slot_index(seq);
            self.slots[idx] = Some(SentEntry { pkt, sent_at: now });
            out_data.push(wire);
        }

        Ok(())
    }

    /// Slides the retransmission window up to `ack.ack_seq()`, returning an `ACKACK` packet
    /// when `ack` is a Full ACK carrying an `ack_number`.
    pub fn on_ack(&mut self, now_ts_us: u32, ack: &AckControlInfo) -> Option<ControlPacket> {
        let ack_seq = ack.ack_seq();
        if ack_seq.offset_from(self.oldest_unacked_seq) > 0
            && ack_seq.offset_from(self.next_seq) <= 0
        {
            while self.oldest_unacked_seq.offset_from(ack_seq) < 0 {
                let idx = self.slot_index(self.oldest_unacked_seq);
                self.slots[idx] = None;
                self.oldest_unacked_seq += 1;
            }
        }

        ack.ack_number().map(|ack_no| ControlPacket {
            timestamp: now_ts_us,
            dest_sockid: self.peer_sockid,
            control_type: ControlType::AckAck(ack_no),
        })
    }

    /// Retransmits packets requested in `NAK` `LossRange` entries (`retransmitted = 1`).
    /// If the peer requests packets older than `oldest_unacked_seq`, emits a `DropReq` so the peer
    /// advances its cursor cleanly.
    pub fn on_nak(
        &mut self,
        now_ts_us: u32,
        ranges: &[LossRange],
        out_data: &mut Vec<Bytes>,
        out_ctrl: &mut Vec<ControlPacket>,
    ) {
        let mut earliest_dropped: Option<SeqNumber> = None;
        let mut budget = self.capacity;

        for range in ranges {
            if range.last.offset_from(range.first) < 0 {
                continue;
            }
            if range.first.offset_from(self.oldest_unacked_seq) < 0 {
                earliest_dropped = Some(match earliest_dropped {
                    Some(cur) if cur.offset_from(range.first) <= 0 => cur,
                    _ => range.first,
                });
            }

            if self.oldest_unacked_seq == self.next_seq {
                continue;
            }

            let start = if range.first.offset_from(self.oldest_unacked_seq) < 0 {
                self.oldest_unacked_seq
            } else {
                range.first
            };
            let max_valid = self.next_seq - 1;
            let end = if range.last.offset_from(max_valid) > 0 {
                max_valid
            } else {
                range.last
            };

            let count = end.offset_from(start);
            if count < 0 {
                continue;
            }

            let n = ((count as usize) + 1).min(budget);
            let mut seq = start;
            for _ in 0..n {
                let idx = self.slot_index(seq);
                if let Some(entry) = &self.slots[idx]
                    && entry.pkt.seq_number == seq
                {
                    let mut rexmit_pkt = entry.pkt.clone();
                    rexmit_pkt.retransmitted = self.use_rexmit_flag;
                    out_data.push(rexmit_pkt.to_bytes());
                    self.retransmitted_pkts = self.retransmitted_pkts.saturating_add(1);
                    budget -= 1;
                }
                seq += 1;
                if budget == 0 {
                    break;
                }
            }
            if budget == 0 {
                break;
            }
        }

        if let Some(first_dropped) = earliest_dropped {
            let last_dropped = self.oldest_unacked_seq - 1;
            if last_dropped.offset_from(first_dropped) >= 0 {
                out_ctrl.push(ControlPacket {
                    timestamp: now_ts_us,
                    dest_sockid: self.peer_sockid,
                    control_type: ControlType::DropReq {
                        msg_id: 0,
                        first_seq: first_dropped,
                        last_seq: last_dropped,
                    },
                });
            }
        }
    }

    /// Periodic timer check for head-of-window packets exceeding `latency_ms * 1.25`.
    pub fn poll_timers(&mut self, now: Instant, now_ts_us: u32, out_ctrl: &mut Vec<ControlPacket>) {
        self.evict_expired(now, now_ts_us, false, out_ctrl);
    }

    /// Returns the next `Instant` at which the oldest unacknowledged packet will expire.
    pub fn next_wakeup(&self) -> Option<Instant> {
        let mut probe = self.oldest_unacked_seq;
        while probe.offset_from(self.next_seq) < 0 {
            if let Some(entry) = &self.slots[self.slot_index(probe)]
                && entry.pkt.seq_number == probe
            {
                return Some(entry.sent_at + self.drop_threshold);
            }
            probe += 1;
        }
        None
    }

    fn evict_expired(
        &mut self,
        now: Instant,
        now_ts_us: u32,
        force_at_least_one: bool,
        out_ctrl: &mut Vec<ControlPacket>,
    ) {
        if self.oldest_unacked_seq == self.next_seq {
            return;
        }

        let mut drop_first: Option<SeqNumber> = None;
        let mut drop_last = self.oldest_unacked_seq;
        let mut single_msg_id = 0u32;

        while self.oldest_unacked_seq.offset_from(self.next_seq) < 0 {
            let idx = self.slot_index(self.oldest_unacked_seq);
            let should_drop = match &self.slots[idx] {
                None => true,
                Some(entry) if entry.pkt.seq_number != self.oldest_unacked_seq => true,
                Some(entry) => {
                    let expired =
                        now.saturating_duration_since(entry.sent_at) >= self.drop_threshold;
                    expired || (force_at_least_one && drop_first.is_none())
                }
            };

            if !should_drop {
                break;
            }

            if let Some(entry) = self.slots[idx].take() {
                if drop_first.is_none() {
                    drop_first = Some(self.oldest_unacked_seq);
                    single_msg_id = entry.pkt.message_number.as_raw();
                } else {
                    single_msg_id = 0;
                }
                drop_last = self.oldest_unacked_seq;
                self.dropped_pkts = self.dropped_pkts.saturating_add(1);
            }
            self.oldest_unacked_seq += 1;
        }

        if let Some(first_seq) = drop_first {
            out_ctrl.push(ControlPacket {
                timestamp: now_ts_us,
                dest_sockid: self.peer_sockid,
                control_type: ControlType::DropReq {
                    msg_id: single_msg_id,
                    first_seq,
                    last_seq: drop_last,
                },
            });
        }
    }
}
