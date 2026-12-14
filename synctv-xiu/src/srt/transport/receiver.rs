// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::time::{Duration, Instant};

use crate::srt::timestamp::RtpTimestampExtender;
use bytes::Bytes;

use crate::srt::handshake::NegotiatedSession;
use crate::srt::packet::{
    AckControlInfo, AckStats, ControlPacket, ControlType, DataPacket, LossRange, SeqNumber,
    SrtShakeFlags, compress_loss_seqs,
};

const FULL_ACK_INTERVAL: Duration = Duration::from_millis(10);
const FULL_ACK_PACKET_COUNT: u32 = 64;
const MIN_NAK_INTERVAL_US: u32 = 20_000;
const INITIAL_RTT_US: u32 = 100_000;
const INITIAL_RTT_VAR_US: u32 = 50_000;
const CLOCK_RESYNC_THRESHOLD_US: i64 = 5_000_000;
const MAX_NAK_SEQS_PER_PACKET: usize = 256;
const ACK_HISTORY_LEN: usize = 64;

#[derive(Clone, Debug)]
enum RxSlot {
    Empty {
        nak_seq: Option<SeqNumber>,
        last_nak_at: Option<Instant>,
    },
    Occupied {
        seq: SeqNumber,
        timestamp: u32,
        delivery_time: Instant,
        payload: Bytes,
    },
}

impl Default for RxSlot {
    fn default() -> Self {
        Self::Empty {
            nak_seq: None,
            last_nak_at: None,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct SentAckEntry {
    ack_number: u32,
    ack_seq: SeqNumber,
    sent_at: Instant,
}

#[derive(Debug)]
struct RateEstimator {
    window_start: Option<Instant>,
    window_pkts: u32,
    window_bytes: u64,
    pkt_recv_rate: u32,
    byte_recv_rate: u32,
    probe_seq0_at: Option<(SeqNumber, Instant)>,
    link_capacity: u32,
}

impl Default for RateEstimator {
    fn default() -> Self {
        Self {
            window_start: None,
            window_pkts: 0,
            window_bytes: 0,
            pkt_recv_rate: 1_000,
            byte_recv_rate: 1_316_000,
            probe_seq0_at: None,
            link_capacity: 10_000,
        }
    }
}

impl RateEstimator {
    fn on_packet(&mut self, now: Instant, seq: SeqNumber, wire_bytes: usize) {
        let start = *self.window_start.get_or_insert(now);
        self.window_pkts = self.window_pkts.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(wire_bytes as u64);

        let elapsed_us = now.saturating_duration_since(start).as_micros() as u64;
        if elapsed_us >= 10_000 && self.window_pkts >= 2 {
            let prr = ((u64::from(self.window_pkts) * 1_000_000) / elapsed_us).max(1) as u32;
            let brr = ((self.window_bytes * 1_000_000) / elapsed_us).max(1) as u32;
            self.pkt_recv_rate = (self.pkt_recv_rate * 3 + prr) / 4;
            self.byte_recv_rate = (self.byte_recv_rate * 3 + brr) / 4;
            self.window_start = Some(now);
            self.window_pkts = 0;
            self.window_bytes = 0;
        }

        if seq.as_raw() % 16 == 0 {
            self.probe_seq0_at = Some((seq, now));
        } else if seq.as_raw() % 16 == 1
            && let Some((prev_seq, t0)) = self.probe_seq0_at.take()
            && seq == prev_seq + 1
        {
            let dt_us = now.saturating_duration_since(t0).as_micros() as u64;
            if (1..=100_000).contains(&dt_us) {
                let cap = (1_000_000 / dt_us).clamp(100, 1_000_000) as u32;
                self.link_capacity = (self.link_capacity * 7 + cap) / 8;
            }
        }
    }
}

/// Sans-IO SRT Live Receiver state machine:
/// - Out-of-order circular reorder buffer
/// - Immediate gap `NAK` + periodic `max(20ms, RTT/2)` `NAK` reports
/// - `10ms` / 64-packet Full `ACK` + `ACKACK` EWMA RTT estimation
/// - TSBPD microsecond timestamp delivery & `TLPKTDROP` too-late packet skipping
#[derive(Debug)]
pub struct LiveReceiver {
    peer_sockid: u32,
    capacity: usize,
    mask: usize,
    slots: Box<[RxSlot]>,
    latency_us: u64,
    tlpktdrop: bool,
    periodic_nak: bool,

    cursor_seq: SeqNumber,
    contig_seq: SeqNumber,
    highest_seq: Option<SeqNumber>,

    ts_extender: RtpTimestampExtender,
    clock_anchor: Option<(Instant, i64)>,
    drift_us: i64,

    rtt_us: u32,
    rtt_var_us: u32,
    has_rtt_sample: bool,

    next_ack_number: u32,
    last_acked_seq: SeqNumber,
    highest_ack2_seq: SeqNumber,
    last_full_ack_at: Instant,
    pkts_since_ack: u32,
    need_reack: bool,
    ack_history: [Option<SentAckEntry>; ACK_HISTORY_LEN],
    rates: RateEstimator,

    dropped_pkts: u64,
    recovered_pkts: u64,
}

impl LiveReceiver {
    pub fn new(now: Instant, session: &NegotiatedSession) -> Self {
        let cap = (session.max_flow_window as usize)
            .clamp(64, 32_768)
            .next_power_of_two();
        let slots = (0..cap)
            .map(|_| RxSlot::default())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let init_seq = session.init_recv_seq;
        let tlpktdrop = session.peer_flags.contains(SrtShakeFlags::TLPKTDROP)
            || session.peer_flags.contains(SrtShakeFlags::TSBPDSND);
        let periodic_nak = session.peer_flags.contains(SrtShakeFlags::NAKREPORT);

        Self {
            peer_sockid: session.peer_socket_id,
            capacity: cap,
            mask: cap - 1,
            slots,
            latency_us: u64::from(session.recv_latency_ms) * 1_000,
            tlpktdrop,
            periodic_nak,
            cursor_seq: init_seq,
            contig_seq: init_seq,
            highest_seq: None,
            ts_extender: RtpTimestampExtender::default(),
            clock_anchor: None,
            drift_us: 0,
            rtt_us: INITIAL_RTT_US,
            rtt_var_us: INITIAL_RTT_VAR_US,
            has_rtt_sample: false,
            next_ack_number: 1,
            last_acked_seq: init_seq,
            highest_ack2_seq: init_seq,
            last_full_ack_at: now,
            pkts_since_ack: 0,
            need_reack: false,
            ack_history: [None; ACK_HISTORY_LEN],
            rates: RateEstimator::default(),
            dropped_pkts: 0,
            recovered_pkts: 0,
        }
    }

    #[inline]
    pub const fn rtt_us(&self) -> u32 {
        self.rtt_us
    }

    #[inline]
    pub const fn rtt_var_us(&self) -> u32 {
        self.rtt_var_us
    }

    #[inline]
    pub const fn dropped_packets(&self) -> u64 {
        self.dropped_pkts
    }

    #[inline]
    pub const fn recovered_packets(&self) -> u64 {
        self.recovered_pkts
    }

    #[inline]
    pub const fn contig_seq(&self) -> SeqNumber {
        self.contig_seq
    }

    #[inline]
    fn slot_index(&self, seq: SeqNumber) -> usize {
        (seq.as_raw() as usize) & self.mask
    }

    #[inline]
    fn nak_interval(&self) -> Duration {
        let half_rtt = (self.rtt_us / 2).max(MIN_NAK_INTERVAL_US);
        Duration::from_micros(u64::from(half_rtt))
    }

    /// Processes an incoming decrypted `DataPacket`, queuing any immediate `NAK` or `ACK` control
    /// packets into `out_ctrl` and ready TSBPD payloads into `out_data`.
    pub fn on_data_packet(
        &mut self,
        now: Instant,
        now_ts_us: u32,
        pkt: DataPacket,
        out_ctrl: &mut Vec<ControlPacket>,
        out_data: &mut Vec<(u32, Bytes)>,
    ) {
        self.rates
            .on_packet(now, pkt.seq_number, pkt.payload.len() + 16);

        let mut offset = pkt.seq_number.offset_from(self.cursor_seq);
        if offset < 0 {
            // Duplicate or post-drop late arrival: schedule an ACK so sender learns our cursor.
            self.need_reack = true;
            return;
        }

        if (offset as usize) >= self.capacity {
            if self.tlpktdrop && (offset as usize) < self.capacity * 4 {
                let target_cursor = pkt.seq_number - (self.capacity as u32 - 1);
                self.skip_cursor_to(target_cursor, out_data);
                offset = pkt.seq_number.offset_from(self.cursor_seq);
            } else {
                return;
            }
        }
        let _ = offset;

        // Detect sequence number gap relative to previously highest seen sequence.
        let expected_next = match self.highest_seq {
            None => self.cursor_seq,
            Some(hi) => hi + 1,
        };
        let gap = pkt.seq_number.offset_from(expected_next);
        if gap > 0 {
            let miss_first = expected_next;
            let miss_last = pkt.seq_number - 1;
            let count = (gap as usize).min(self.capacity);
            let mut cur = miss_first;
            for _ in 0..count {
                let idx = self.slot_index(cur);
                if matches!(self.slots[idx], RxSlot::Empty { .. }) {
                    self.slots[idx] = RxSlot::Empty {
                        nak_seq: Some(cur),
                        last_nak_at: Some(now),
                    };
                }
                cur += 1;
            }
            out_ctrl.push(ControlPacket {
                timestamp: now_ts_us,
                dest_sockid: self.peer_sockid,
                control_type: ControlType::Nak(vec![LossRange::new(miss_first, miss_last)]),
            });
            self.highest_seq = Some(pkt.seq_number);
        } else if gap == 0 {
            self.highest_seq = Some(pkt.seq_number);
        }

        let idx = self.slot_index(pkt.seq_number);
        if matches!(self.slots[idx], RxSlot::Occupied { seq, .. } if seq == pkt.seq_number) {
            self.need_reack = true;
            return;
        }

        if pkt.retransmitted || gap < 0 {
            self.recovered_pkts = self.recovered_pkts.saturating_add(1);
        }

        let delivery_time = self.compute_delivery_time(now, pkt.timestamp, pkt.retransmitted);
        self.slots[idx] = RxSlot::Occupied {
            seq: pkt.seq_number,
            timestamp: pkt.timestamp,
            delivery_time,
            payload: pkt.payload,
        };

        self.advance_contig_seq();
        self.pkts_since_ack = self.pkts_since_ack.saturating_add(1);

        if self.pkts_since_ack >= FULL_ACK_PACKET_COUNT
            && let Some(ack_pkt) = self.build_full_ack(now, now_ts_us)
        {
            out_ctrl.push(ack_pkt);
        }

        self.poll_delivery(now, out_data);
    }

    /// Processes an incoming `ACKACK` control packet to update EWMA `RTT` and `RTTVar`.
    pub fn on_ack_ack(&mut self, now: Instant, ack_number: u32) {
        let slot = &self.ack_history[(ack_number as usize) & (ACK_HISTORY_LEN - 1)];
        let Some(entry) = slot else {
            return;
        };
        if entry.ack_number != ack_number {
            return;
        }
        if entry.ack_seq.offset_from(self.highest_ack2_seq) > 0 {
            self.highest_ack2_seq = entry.ack_seq;
        }

        let sample_us = (now.saturating_duration_since(entry.sent_at).as_micros() as u32).max(100);
        if self.has_rtt_sample {
            let diff = self.rtt_us.abs_diff(sample_us);
            self.rtt_var_us = (3 * self.rtt_var_us + diff) / 4;
            self.rtt_us = (7 * self.rtt_us + sample_us) / 8;
        } else {
            self.rtt_us = sample_us;
            self.rtt_var_us = (sample_us / 2).max(50);
            self.has_rtt_sample = true;
        }
    }

    /// Processes a sender-initiated `DropReq` control packet, advancing past dropped sequences.
    pub fn on_drop_req(
        &mut self,
        first_seq: SeqNumber,
        last_seq: SeqNumber,
        out_data: &mut Vec<(u32, Bytes)>,
    ) {
        let _ = first_seq;
        let target = last_seq + 1;
        if target.offset_from(self.cursor_seq) > 0 {
            if self
                .highest_seq
                .is_none_or(|hi| last_seq.offset_from(hi) > 0)
            {
                self.highest_seq = Some(last_seq);
            }
            self.skip_cursor_to(target, out_data);
        }
    }

    /// Polls periodic `ACK`, periodic `NAK`, `TLPKTDROP`, and TSBPD packet delivery timers.
    pub fn poll_timers(
        &mut self,
        now: Instant,
        now_ts_us: u32,
        out_ctrl: &mut Vec<ControlPacket>,
        out_data: &mut Vec<(u32, Bytes)>,
    ) {
        self.poll_delivery(now, out_data);

        // 1. Periodic 10ms Full ACK (or RTT-backed ACK retransmission if ACKACK not yet received).
        if now.saturating_duration_since(self.last_full_ack_at) >= FULL_ACK_INTERVAL {
            let has_new_contig = self.contig_seq.offset_from(self.last_acked_seq) > 0;
            let unconfirmed_ack = self.contig_seq.offset_from(self.highest_ack2_seq) > 0
                && now.saturating_duration_since(self.last_full_ack_at)
                    >= Duration::from_micros(u64::from(self.rtt_us.max(20_000)));
            if (has_new_contig || self.need_reack || unconfirmed_ack)
                && let Some(ack_pkt) = self.build_full_ack(now, now_ts_us)
            {
                out_ctrl.push(ack_pkt);
            }
        }

        // 2. Periodic NAK report for unresolved gaps in `[contig_seq ..= highest_seq]`.
        if self.periodic_nak
            && let Some(hi) = self.highest_seq
        {
            let span = hi.offset_from(self.contig_seq);
            if span >= 0 {
                let nak_intv = self.nak_interval();
                let max_scan = ((span as usize) + 1).min(self.capacity);
                let mut lost_seqs = Vec::new();
                let mut seq = self.contig_seq;
                for _ in 0..max_scan {
                    let idx = self.slot_index(seq);
                    if let RxSlot::Empty {
                        nak_seq,
                        last_nak_at,
                    } = &mut self.slots[idx]
                    {
                        let due = match *last_nak_at {
                            Some(t) if *nak_seq == Some(seq) => {
                                now.saturating_duration_since(t) >= nak_intv
                            }
                            _ => true,
                        };
                        if due {
                            *nak_seq = Some(seq);
                            *last_nak_at = Some(now);
                            lost_seqs.push(seq);
                            if lost_seqs.len() >= MAX_NAK_SEQS_PER_PACKET {
                                break;
                            }
                        }
                    }
                    seq += 1;
                }
                if !lost_seqs.is_empty() {
                    let ranges = compress_loss_seqs(&lost_seqs);
                    out_ctrl.push(ControlPacket {
                        timestamp: now_ts_us,
                        dest_sockid: self.peer_sockid,
                        control_type: ControlType::Nak(ranges),
                    });
                }
            }
        }
    }

    /// Computes the earliest `Instant` at which `poll_timers` needs to run next.
    pub fn next_wakeup(&self, now: Instant) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        // Check TSBPD delivery deadline of cursor or next buffered packet (for TLPKTDROP).
        if let Some(hi) = self.highest_seq {
            let span = hi.offset_from(self.cursor_seq);
            if span >= 0 {
                let max_scan = ((span as usize) + 1).min(self.capacity);
                let mut seq = self.cursor_seq;
                for _ in 0..max_scan {
                    if let RxSlot::Occupied {
                        seq: s,
                        delivery_time,
                        ..
                    } = self.slots[self.slot_index(seq)]
                        && s == seq
                    {
                        consider(delivery_time);
                        break;
                    }
                    seq += 1;
                }
            }

            // Periodic NAK wakeup when unresolved loss exists (`contig_seq <= hi`).
            if self.periodic_nak && hi.offset_from(self.contig_seq) >= 0 {
                let nak_intv = self.nak_interval();
                if let RxSlot::Empty {
                    nak_seq: Some(s),
                    last_nak_at: Some(t),
                } = self.slots[self.slot_index(self.contig_seq)]
                {
                    if s == self.contig_seq {
                        consider(t + nak_intv);
                    } else {
                        consider(now + nak_intv);
                    }
                } else {
                    consider(now + nak_intv);
                }
            }
        }

        // Full ACK wakeup if unacknowledged progress exists.
        if self.contig_seq.offset_from(self.last_acked_seq) > 0 || self.need_reack {
            consider(self.last_full_ack_at + FULL_ACK_INTERVAL);
        } else if self.contig_seq.offset_from(self.highest_ack2_seq) > 0 {
            let rto = Duration::from_micros(u64::from(self.rtt_us.max(20_000)));
            consider(self.last_full_ack_at + rto);
        }

        earliest
    }

    /// Drains all buffered frames in sequence order upon graceful peer `Shutdown`.
    pub fn drain_on_shutdown(&mut self, out_data: &mut Vec<(u32, Bytes)>) {
        let Some(hi) = self.highest_seq else {
            return;
        };
        self.skip_cursor_to(hi + 1, out_data);
    }

    fn poll_delivery(&mut self, now: Instant, out_data: &mut Vec<(u32, Bytes)>) {
        loop {
            let cur_idx = self.slot_index(self.cursor_seq);
            match &self.slots[cur_idx] {
                RxSlot::Occupied {
                    seq, delivery_time, ..
                } if *seq == self.cursor_seq => {
                    if now < *delivery_time {
                        break;
                    }
                    let RxSlot::Occupied {
                        timestamp, payload, ..
                    } = std::mem::take(&mut self.slots[cur_idx])
                    else {
                        unreachable!()
                    };
                    out_data.push((timestamp, payload));
                    self.cursor_seq += 1;
                    if self.cursor_seq.offset_from(self.contig_seq) > 0 {
                        self.contig_seq = self.cursor_seq;
                        self.advance_contig_seq();
                    }
                }
                _ => {
                    if !self.tlpktdrop {
                        break;
                    }
                    let Some(hi) = self.highest_seq else {
                        break;
                    };
                    let span = hi.offset_from(self.cursor_seq);
                    if span <= 0 {
                        break;
                    }
                    let max_scan = (span as usize).min(self.capacity - 1);
                    let mut found_ready_seq = None;
                    let mut probe = self.cursor_seq + 1;
                    for _ in 0..max_scan {
                        if let RxSlot::Occupied {
                            seq, delivery_time, ..
                        } = self.slots[self.slot_index(probe)]
                            && seq == probe
                        {
                            if now >= delivery_time {
                                found_ready_seq = Some(probe);
                            }
                            break;
                        }
                        probe += 1;
                    }
                    if let Some(next_seq) = found_ready_seq {
                        self.skip_cursor_to(next_seq, out_data);
                    } else {
                        break;
                    }
                }
            }
        }
    }

    fn skip_cursor_to(&mut self, target_seq: SeqNumber, out_data: &mut Vec<(u32, Bytes)>) {
        while self.cursor_seq.offset_from(target_seq) < 0 {
            let idx = self.slot_index(self.cursor_seq);
            match std::mem::take(&mut self.slots[idx]) {
                RxSlot::Occupied {
                    seq,
                    timestamp,
                    payload,
                    ..
                } if seq == self.cursor_seq => {
                    out_data.push((timestamp, payload));
                }
                _ => {
                    self.dropped_pkts = self.dropped_pkts.saturating_add(1);
                }
            }
            self.cursor_seq += 1;
        }
        if self.cursor_seq.offset_from(self.contig_seq) > 0 {
            self.contig_seq = self.cursor_seq;
        }
        self.advance_contig_seq();
    }

    fn advance_contig_seq(&mut self) {
        let Some(hi) = self.highest_seq else {
            return;
        };
        while self.contig_seq.offset_from(hi) <= 0 {
            let idx = self.slot_index(self.contig_seq);
            if matches!(self.slots[idx], RxSlot::Occupied { seq, .. } if seq == self.contig_seq) {
                self.contig_seq += 1;
            } else {
                break;
            }
        }
    }

    fn compute_delivery_time(&mut self, now: Instant, raw_ts: u32, retransmitted: bool) -> Instant {
        let ext_ts = self.ts_extender.extend(raw_ts);
        let (base_inst, base_ts) = match self.clock_anchor {
            None => {
                self.clock_anchor = Some((now, ext_ts));
                self.drift_us = 0;
                (now, ext_ts)
            }
            Some((b_inst, b_ts)) => {
                if retransmitted {
                    (b_inst, b_ts)
                } else {
                    let wall_elapsed_us = now.saturating_duration_since(b_inst).as_micros() as i64;
                    let media_elapsed_us = ext_ts - b_ts;
                    let sample_drift = wall_elapsed_us - media_elapsed_us;
                    if sample_drift.abs() > CLOCK_RESYNC_THRESHOLD_US {
                        self.clock_anchor = Some((now, ext_ts));
                        self.drift_us = 0;
                        (now, ext_ts)
                    } else {
                        self.drift_us += (sample_drift - self.drift_us) / 32;
                        (b_inst, b_ts)
                    }
                }
            }
        };

        let target_offset_us = (ext_ts - base_ts) + self.drift_us + (self.latency_us as i64);
        if target_offset_us <= 0 {
            base_inst
        } else {
            base_inst + Duration::from_micros(target_offset_us as u64)
        }
    }

    fn build_full_ack(&mut self, now: Instant, now_ts_us: u32) -> Option<ControlPacket> {
        let used = self.highest_seq.map_or(0, |hi| {
            (hi.offset_from(self.cursor_seq) + 1).max(0) as usize
        });
        let available_buffer_pkts = self.capacity.saturating_sub(used).max(1) as u32;

        let ack_no = self.next_ack_number;
        self.next_ack_number = self.next_ack_number.wrapping_add(1);
        if self.next_ack_number == 0 {
            self.next_ack_number = 1;
        }

        self.ack_history[(ack_no as usize) & (ACK_HISTORY_LEN - 1)] = Some(SentAckEntry {
            ack_number: ack_no,
            ack_seq: self.contig_seq,
            sent_at: now,
        });
        self.last_acked_seq = self.contig_seq;
        self.last_full_ack_at = now;
        self.pkts_since_ack = 0;
        self.need_reack = false;

        Some(ControlPacket {
            timestamp: now_ts_us,
            dest_sockid: self.peer_sockid,
            control_type: ControlType::Ack(AckControlInfo::Full {
                ack_number: ack_no,
                ack_seq: self.contig_seq,
                stats: Some(AckStats {
                    rtt_us: self.rtt_us,
                    rtt_var_us: self.rtt_var_us,
                    available_buffer_pkts,
                    pkt_recv_rate: Some(self.rates.pkt_recv_rate),
                    link_capacity: Some(self.rates.link_capacity),
                    byte_recv_rate: Some(self.rates.byte_recv_rate),
                }),
            }),
        })
    }
}
