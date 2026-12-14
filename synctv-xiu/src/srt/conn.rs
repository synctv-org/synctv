// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc};

use crate::srt::crypto::KeySize;
use crate::srt::errors::SrtError;
use crate::srt::handshake::{HandshakeCaller, NegotiatedSession, random_socket_id};
use crate::srt::packet::{ControlPacket, ControlType, KmResponse, SrtControlPacket, SrtPacket};
use crate::srt::transport::{LiveReceiver, LiveSender};

const INBOUND_PKT_CHANNEL_CAP: usize = 4096;
const APP_DATA_CHANNEL_CAP: usize = 2048;
const OUTBOUND_DATA_CHANNEL_CAP: usize = 2048;

pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
pub const PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_RETRY_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_MAX_ATTEMPTS: usize = 10;

/// Role-agnostic Live SRT connection shared identically by `SrtServer` (Listener)
/// and Caller dialers (`examples/srt_probe.rs` and future Phase 2 `SRT Pull/Push Relay`).
pub struct SrtConnection {
    pub peer_addr: SocketAddr,
    pub local_socket_id: u32,
    pub peer_socket_id: u32,
    /// Negotiated MPEG-TS payload size aligned down to a multiple of `188` bytes (default `1316`).
    pub max_ts_payload_size: usize,

    start_time: Instant,
    app_data_rx: mpsc::Receiver<(u32, Bytes)>,
    outbound_data_tx: mpsc::Sender<(u32, Bytes)>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
    driver_done: Arc<AtomicBool>,
    done_notify: Arc<Notify>,
}

impl Drop for SrtConnection {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.close_notify.notify_waiters();
    }
}

impl SrtConnection {
    /// Spawns the background Live ARQ / TSBPD / KeepAlive driver task for an established session.
    pub fn spawn(
        socket: Arc<UdpSocket>,
        session: NegotiatedSession,
        passphrase: Option<String>,
        inbound_rx: mpsc::Receiver<(Instant, SrtPacket)>,
        close_notify: Arc<Notify>,
        cleanup_tx: Option<mpsc::UnboundedSender<u32>>,
    ) -> Self {
        let start_time = Instant::now();
        let peer_addr = session.peer_addr;
        let local_socket_id = session.local_socket_id;
        let peer_socket_id = session.peer_socket_id;
        let max_ts_payload_size = session.max_ts_payload_size;

        let (app_data_tx, app_data_rx) = mpsc::channel(APP_DATA_CHANNEL_CAP);
        let (outbound_data_tx, outbound_data_rx) = mpsc::channel(OUTBOUND_DATA_CHANNEL_CAP);
        let closed = Arc::new(AtomicBool::new(false));
        let driver_done = Arc::new(AtomicBool::new(false));
        let done_notify = Arc::new(Notify::new());

        let closed_bg = Arc::clone(&closed);
        let close_notify_bg = Arc::clone(&close_notify);
        let driver_done_bg = Arc::clone(&driver_done);
        let done_notify_bg = Arc::clone(&done_notify);

        tokio::spawn(async move {
            run_connection_driver(
                socket,
                session,
                passphrase,
                start_time,
                inbound_rx,
                outbound_data_rx,
                app_data_tx,
                closed_bg,
                close_notify_bg,
            )
            .await;

            if let Some(tx) = cleanup_tx {
                let _ = tx.send(local_socket_id);
            }
            driver_done_bg.store(true, Ordering::Release);
            done_notify_bg.notify_waiters();
        });

        Self {
            peer_addr,
            local_socket_id,
            peer_socket_id,
            max_ts_payload_size,
            start_time,
            app_data_rx,
            outbound_data_tx,
            closed,
            close_notify,
            driver_done,
            done_notify,
        }
    }

    /// Dials a remote SRT Listener using symmetric HSv5 Caller handshake (`Induction` + `Conclusion`).
    pub async fn connect(
        remote_addr: SocketAddr,
        latency_ms: u16,
        stream_id: Option<String>,
        passphrase: Option<(String, KeySize)>,
    ) -> Result<Self, SrtError> {
        let bind_addr = if remote_addr.is_ipv6() {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        };
        let socket = UdpSocket::bind(bind_addr).await?;
        Self::connect_with_socket(socket, remote_addr, latency_ms, stream_id, passphrase).await
    }

    /// Performs Caller HSv5 handshake over a caller-supplied `UdpSocket` and spawns `SrtConnection`.
    pub async fn connect_with_socket(
        socket: UdpSocket,
        remote_addr: SocketAddr,
        latency_ms: u16,
        stream_id: Option<String>,
        passphrase_and_key: Option<(String, KeySize)>,
    ) -> Result<Self, SrtError> {
        let local_ip = socket.local_addr()?.ip();
        let local_sockid = random_socket_id(0);
        let pass_only = passphrase_and_key.as_ref().map(|(p, _)| p.clone());
        let mut caller = HandshakeCaller::new(
            local_sockid,
            local_ip,
            latency_ms,
            stream_id,
            passphrase_and_key,
        )?;

        let hs_epoch = Instant::now();
        let mut buf = vec![0u8; 2048];

        // Phase 1: Induction
        let ind_req = caller.build_induction_req(0);
        let ind_req_bytes = ind_req.to_bytes();
        let mut conc_req_opt = None;

        for _ in 0..HANDSHAKE_MAX_ATTEMPTS {
            socket.send_to(&ind_req_bytes, remote_addr).await?;
            let deadline = tokio::time::Instant::now() + HANDSHAKE_RETRY_TIMEOUT;
            while let Ok(res) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
            {
                let (n, src) = res?;
                if src != remote_addr {
                    continue;
                }
                let raw = Bytes::copy_from_slice(&buf[..n]);
                let Ok(SrtPacket::Control(ctrl)) =
                    SrtPacket::parse_with_addr_family(&raw, Some(src.is_ipv6()))
                else {
                    continue;
                };
                if ctrl.dest_sockid != local_sockid && ctrl.dest_sockid != 0 {
                    continue;
                }
                if matches!(ctrl.control_type, ControlType::Handshake(_)) {
                    let ts_us = hs_epoch.elapsed().as_micros() as u32;
                    let conc_req = caller.handle_induction_rsp(&ctrl, ts_us)?;
                    conc_req_opt = Some(conc_req);
                    break;
                }
            }
            if conc_req_opt.is_some() {
                break;
            }
        }

        let Some(conc_req) = conc_req_opt else {
            return Err(SrtError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "SRT Induction handshake timed out",
            )));
        };

        // Phase 2: Conclusion
        let conc_req_bytes = conc_req.to_bytes();
        let mut negotiated_opt = None;
        let mut early_packets: Vec<(Instant, SrtPacket)> = Vec::new();

        for _ in 0..HANDSHAKE_MAX_ATTEMPTS {
            socket.send_to(&conc_req_bytes, remote_addr).await?;
            let deadline = tokio::time::Instant::now() + HANDSHAKE_RETRY_TIMEOUT;
            while let Ok(res) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
            {
                let (n, src) = res?;
                if src != remote_addr {
                    continue;
                }
                let now = Instant::now();
                let raw = Bytes::copy_from_slice(&buf[..n]);
                let Ok(pkt) = SrtPacket::parse_with_addr_family(&raw, Some(src.is_ipv6())) else {
                    continue;
                };
                if pkt.dest_sockid() != local_sockid && pkt.dest_sockid() != 0 {
                    continue;
                }
                match pkt {
                    SrtPacket::Control(ctrl)
                        if matches!(ctrl.control_type, ControlType::Handshake(_)) =>
                    {
                        let session = caller.handle_conclusion_rsp(&ctrl, remote_addr)?;
                        negotiated_opt = Some(session);
                        break;
                    }
                    other => {
                        if early_packets.len() < 256 {
                            early_packets.push((now, other));
                        }
                    }
                }
            }
            if negotiated_opt.is_some() {
                break;
            }
        }

        let Some(session) = negotiated_opt else {
            return Err(SrtError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "SRT Conclusion handshake timed out",
            )));
        };

        let socket = Arc::new(socket);
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_PKT_CHANNEL_CAP);
        for item in early_packets {
            let _ = inbound_tx.try_send(item);
        }

        let close_notify = Arc::new(Notify::new());
        let conn = Self::spawn(
            Arc::clone(&socket),
            session,
            pass_only,
            inbound_rx,
            Arc::clone(&close_notify),
            None,
        );

        let sock_reader = Arc::clone(&socket);
        let done_reader = Arc::clone(&conn.driver_done);
        let done_notify_reader = Arc::clone(&conn.done_notify);
        tokio::spawn(async move {
            let mut rx_buf = vec![0u8; 2048];
            loop {
                let notified = done_notify_reader.notified();
                if done_reader.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    biased;
                    () = notified => break,
                    res = sock_reader.recv_from(&mut rx_buf) => {
                        let Ok((n, src)) = res else {
                            break;
                        };
                        if src != remote_addr {
                            continue;
                        }
                        let Ok(dest_id) = SrtPacket::peek_dest_sockid(&rx_buf[..n]) else {
                            continue;
                        };
                        if dest_id != local_sockid {
                            continue;
                        }
                        let raw = Bytes::copy_from_slice(&rx_buf[..n]);
                        if let Ok(pkt) = SrtPacket::parse_with_addr_family(&raw, Some(src.is_ipv6()))
                            && inbound_tx.send((Instant::now(), pkt)).await.is_err() {
                                break;
                            }
                    }
                }
            }
        });

        Ok(conn)
    }

    /// Microseconds elapsed since this SRT connection was established (32-bit wrapping).
    #[inline]
    pub fn elapsed_us(&self) -> u32 {
        self.start_time.elapsed().as_micros() as u32
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Receives the next TSBPD-ordered payload `(srt_timestamp_us, payload)` from the peer,
    /// returning `None` when the SRT session closes or times out.
    pub async fn recv_data(&mut self) -> Option<(u32, Bytes)> {
        self.app_data_rx.recv().await
    }

    /// Queues a payload (`<= max_ts_payload_size` or automatically sliced into `<= max_ts_payload_size`
    /// SRT live packets) for transmission with ARQ retransmission protection.
    pub async fn send_data(&self, ts_us: u32, payload: Bytes) -> Result<(), SrtError> {
        if self.is_closed() {
            return Err(SrtError::ConnectionClosed);
        }
        self.outbound_data_tx
            .send((ts_us, payload))
            .await
            .map_err(|_| SrtError::ConnectionClosed)
    }

    /// Gracefully flushes pending outbound data, emits an SRT `Shutdown` control packet,
    /// and closes the connection.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.close_notify.notify_waiters();
        loop {
            let notified = self.done_notify.notified();
            if self.driver_finished() {
                break;
            }
            if tokio::time::timeout(Duration::from_millis(250), notified)
                .await
                .is_err()
            {
                break;
            }
        }
    }

    #[inline]
    fn driver_finished(&self) -> bool {
        self.driver_done.load(Ordering::Acquire)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_connection_driver(
    socket: Arc<UdpSocket>,
    mut session: NegotiatedSession,
    passphrase: Option<String>,
    start_time: Instant,
    mut inbound_rx: mpsc::Receiver<(Instant, SrtPacket)>,
    mut outbound_rx: mpsc::Receiver<(u32, Bytes)>,
    app_data_tx: mpsc::Sender<(u32, Bytes)>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
) {
    let peer_addr = session.peer_addr;
    let peer_sockid = session.peer_socket_id;
    let mut receiver = LiveReceiver::new(start_time, &session);
    let mut sender = LiveSender::new(&session);

    let mut last_peer_activity = start_time;
    let mut last_pkt_sent = start_time;

    let mut out_ctrl: Vec<ControlPacket> = Vec::with_capacity(8);
    let mut out_data: Vec<Bytes> = Vec::with_capacity(16);
    let mut ready_app_data: Vec<(u32, Bytes)> = Vec::with_capacity(16);

    let mut send_shutdown_on_exit = true;

    loop {
        let now = Instant::now();
        let now_ts_us = now.saturating_duration_since(start_time).as_micros() as u32;

        if now.saturating_duration_since(last_peer_activity) >= PEER_IDLE_TIMEOUT {
            tracing::debug!(
                "SRT peer {} (sockid={}) timed out after {:?}",
                peer_addr,
                session.local_socket_id,
                PEER_IDLE_TIMEOUT
            );
            break;
        }

        if now.saturating_duration_since(last_pkt_sent) >= KEEPALIVE_INTERVAL {
            out_ctrl.push(ControlPacket {
                timestamp: now_ts_us,
                dest_sockid: peer_sockid,
                control_type: ControlType::KeepAlive,
            });
        }

        receiver.poll_timers(now, now_ts_us, &mut out_ctrl, &mut ready_app_data);
        sender.poll_timers(now, now_ts_us, &mut out_ctrl);

        if flush_wire(
            &socket,
            peer_addr,
            &mut out_ctrl,
            &mut out_data,
            &mut last_pkt_sent,
        )
        .await
        .is_err()
        {
            send_shutdown_on_exit = false;
            break;
        }
        if !forward_app_data(&app_data_tx, &mut ready_app_data).await {
            // Application dropped `SrtConnection` / stopped reading while receiving; continue only if sending.
        }

        if closed.load(Ordering::Acquire) {
            break;
        }

        // Compute dynamic wakeup deadline across TSBPD/ARQ, sender DropReq, KeepAlive, and 5s timeout.
        let mut next_deadline =
            (last_pkt_sent + KEEPALIVE_INTERVAL).min(last_peer_activity + PEER_IDLE_TIMEOUT);
        if let Some(rx_wake) = receiver.next_wakeup(now) {
            next_deadline = next_deadline.min(rx_wake);
        }
        if let Some(tx_wake) = sender.next_wakeup() {
            next_deadline = next_deadline.min(tx_wake);
        }

        let close_fut = close_notify.notified();
        tokio::select! {
            biased;
            () = close_fut => {
                break;
            }
            inbound = inbound_rx.recv() => {
                let Some((pkt_time, pkt)) = inbound else {
                    send_shutdown_on_exit = false;
                    break;
                };
                last_peer_activity = pkt_time;
                let pkt_ts_us = pkt_time.saturating_duration_since(start_time).as_micros() as u32;
                let peer_closed = handle_inbound_packet(
                    pkt_time,
                    pkt_ts_us,
                    pkt,
                    &mut session,
                    passphrase.as_deref(),
                    &mut receiver,
                    &mut sender,
                    &mut out_ctrl,
                    &mut out_data,
                    &mut ready_app_data,
                );
                // Batch-drain any additional queued inbound packets before flushing.
                let mut closed_in_batch = peer_closed;
                while !closed_in_batch {
                    let Ok((t2, p2)) = inbound_rx.try_recv() else {
                        break;
                    };
                    last_peer_activity = t2;
                    let ts2 = t2.saturating_duration_since(start_time).as_micros() as u32;
                    closed_in_batch = handle_inbound_packet(
                        t2,
                        ts2,
                        p2,
                        &mut session,
                        passphrase.as_deref(),
                        &mut receiver,
                        &mut sender,
                        &mut out_ctrl,
                        &mut out_data,
                        &mut ready_app_data,
                    );
                }

                let _ = flush_wire(&socket, peer_addr, &mut out_ctrl, &mut out_data, &mut last_pkt_sent).await;
                let _ = forward_app_data(&app_data_tx, &mut ready_app_data).await;

                if closed_in_batch {
                    send_shutdown_on_exit = false;
                    break;
                }
            }
            outbound = outbound_rx.recv() => {
                let Some((ts_us, payload)) = outbound else {
                    break;
                };
                let send_now = Instant::now();
                if sender.send_payload(send_now, ts_us, &payload, &session, &mut out_data, &mut out_ctrl).is_err() {
                    break;
                }
                while out_data.len() < 32 {
                    let Ok((ts2, p2)) = outbound_rx.try_recv() else {
                        break;
                    };
                    if sender.send_payload(send_now, ts2, &p2, &session, &mut out_data, &mut out_ctrl).is_err() {
                        break;
                    }
                }
                if flush_wire(&socket, peer_addr, &mut out_ctrl, &mut out_data, &mut last_pkt_sent).await.is_err() {
                    send_shutdown_on_exit = false;
                    break;
                }
            }
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(next_deadline)) => {}
        }
    }

    closed.store(true, Ordering::Release);

    // Drain any queued outbound payloads submitted immediately prior to `close()`.
    let drain_now = Instant::now();
    while let Ok((ts_us, payload)) = outbound_rx.try_recv() {
        if sender
            .send_payload(
                drain_now,
                ts_us,
                &payload,
                &session,
                &mut out_data,
                &mut out_ctrl,
            )
            .is_err()
        {
            break;
        }
    }
    let _ = flush_wire(
        &socket,
        peer_addr,
        &mut out_ctrl,
        &mut out_data,
        &mut last_pkt_sent,
    )
    .await;

    // Brief ARQ linger so tail packets dropped right before `close()` can still answer NAKs.
    if send_shutdown_on_exit && sender.in_flight() > 0 {
        let linger_dur = Duration::from_millis(u64::from(session.send_latency_ms).clamp(30, 160));
        let linger_deadline = tokio::time::Instant::now() + linger_dur;
        while sender.in_flight() > 0 {
            let Ok(Some((pkt_time, pkt))) =
                tokio::time::timeout_at(linger_deadline, inbound_rx.recv()).await
            else {
                break;
            };
            let pkt_ts_us = pkt_time.saturating_duration_since(start_time).as_micros() as u32;
            let peer_closed = handle_inbound_packet(
                pkt_time,
                pkt_ts_us,
                pkt,
                &mut session,
                passphrase.as_deref(),
                &mut receiver,
                &mut sender,
                &mut out_ctrl,
                &mut out_data,
                &mut ready_app_data,
            );
            let _ = flush_wire(
                &socket,
                peer_addr,
                &mut out_ctrl,
                &mut out_data,
                &mut last_pkt_sent,
            )
            .await;
            if peer_closed {
                send_shutdown_on_exit = false;
                break;
            }
        }
    }

    if send_shutdown_on_exit {
        let end_ts = start_time.elapsed().as_micros() as u32;
        let shutdown_pkt = ControlPacket {
            timestamp: end_ts,
            dest_sockid: peer_sockid,
            control_type: ControlType::Shutdown,
        };
        let _ = socket.send_to(&shutdown_pkt.to_bytes(), peer_addr).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_inbound_packet(
    now: Instant,
    now_ts_us: u32,
    pkt: SrtPacket,
    session: &mut NegotiatedSession,
    passphrase: Option<&str>,
    receiver: &mut LiveReceiver,
    sender: &mut LiveSender,
    out_ctrl: &mut Vec<ControlPacket>,
    out_data: &mut Vec<Bytes>,
    ready_app_data: &mut Vec<(u32, Bytes)>,
) -> bool {
    match pkt {
        SrtPacket::Data(mut data_pkt) => {
            if session.open_data_packet(&mut data_pkt).is_ok() {
                receiver.on_data_packet(now, now_ts_us, data_pkt, out_ctrl, ready_app_data);
            }
            false
        }
        SrtPacket::Control(ctrl_pkt) => match ctrl_pkt.control_type {
            ControlType::Ack(ack_info) => {
                if let Some(ack2) = sender.on_ack(now_ts_us, &ack_info) {
                    out_ctrl.push(ack2);
                }
                false
            }
            ControlType::Nak(ranges) => {
                sender.on_nak(now_ts_us, &ranges, out_data, out_ctrl);
                false
            }
            ControlType::AckAck(ack_no) => {
                receiver.on_ack_ack(now, ack_no);
                false
            }
            ControlType::DropReq {
                first_seq,
                last_seq,
                ..
            } => {
                receiver.on_drop_req(first_seq, last_seq, ready_app_data);
                false
            }
            ControlType::Srt(SrtControlPacket::KeyRefreshRequest(km_req)) => {
                if let (Some(crypto), Some(pass)) = (&mut session.crypto, passphrase)
                    && let Ok(rsp_km) = crypto.rx.apply_km_refresh(pass, &km_req)
                {
                    out_ctrl.push(ControlPacket {
                        timestamp: now_ts_us,
                        dest_sockid: session.peer_socket_id,
                        control_type: ControlType::Srt(SrtControlPacket::KeyRefreshResponse(
                            KmResponse::Material(rsp_km),
                        )),
                    });
                }
                false
            }
            // Neither side of a session acts on these.
            ControlType::KeepAlive
            | ControlType::CongestionWarning
            | ControlType::Handshake(_)
            | ControlType::Srt(_) => false,
            ControlType::Shutdown | ControlType::PeerError(_) => {
                receiver.drain_on_shutdown(ready_app_data);
                true
            }
        },
    }
}

async fn flush_wire(
    socket: &UdpSocket,
    peer_addr: SocketAddr,
    out_ctrl: &mut Vec<ControlPacket>,
    out_data: &mut Vec<Bytes>,
    last_pkt_sent: &mut Instant,
) -> std::io::Result<()> {
    if out_ctrl.is_empty() && out_data.is_empty() {
        return Ok(());
    }
    for ctrl in out_ctrl.drain(..) {
        socket.send_to(&ctrl.to_bytes(), peer_addr).await?;
    }
    for wire in out_data.drain(..) {
        socket.send_to(&wire, peer_addr).await?;
    }
    *last_pkt_sent = Instant::now();
    Ok(())
}

async fn forward_app_data(
    app_data_tx: &mpsc::Sender<(u32, Bytes)>,
    ready_app_data: &mut Vec<(u32, Bytes)>,
) -> bool {
    for item in ready_app_data.drain(..) {
        if app_data_tx.send(item).await.is_err() {
            return false;
        }
    }
    true
}
