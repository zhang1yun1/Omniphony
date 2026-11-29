//! RX network receiver: UDP audio + XOR FEC single-loss recovery, periodic
//! `ClockPing/Pong` probing, and `Register / AssignChannel / Ready / Telemetry`.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use waudio_proto::audio::{
    XorFecDecoder, decode_audio_fec_packet, decode_audio_packet,
};
use waudio_proto::control::{ControlCommand, ControlPacket};
use waudio_proto::sync::{CLOCK_PING_PACKET_LEN, ClockBeacon, ClockPing, ClockPong};
use waudio_proto::{
    CommonHeader, LogicalChannel, PacketType, SampleFormat, decode_samples, flags,
};

use crate::clock_sync::ClockTracker;
use crate::jitter_buf::PtsJitterBuffer;
use crate::mono_now_ns;
use crate::pll::RxSyncMetrics;

const PING_INTERVAL: Duration = Duration::from_millis(100);
const REGISTER_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Shared RX state exchanged between the network thread and playback thread.
pub struct RxSharedState {
    pub clock: Mutex<ClockTracker>,
    pub jitter: Mutex<PtsJitterBuffer>,
    pub sync_metrics: Mutex<RxSyncMetrics>,
    pub muted: AtomicBool,
    pub assigned_channel: AtomicU32, // u32::MAX when unassigned
    pub session_id: AtomicU64,
    pub audio_packets_rx: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub seq_lost: AtomicU64,
    /// Simulated or hardware amplifier fault code (`0` = healthy).
    pub amp_fault_code: AtomicU8,
}

impl RxSharedState {
    pub fn new(jitter_capacity: usize) -> Self {
        Self {
            clock: Mutex::new(ClockTracker::new()),
            jitter: Mutex::new(PtsJitterBuffer::new(jitter_capacity)),
            sync_metrics: Mutex::new(RxSyncMetrics::default()),
            muted: AtomicBool::new(false),
            assigned_channel: AtomicU32::new(u32::MAX),
            session_id: AtomicU64::new(0),
            audio_packets_rx: AtomicU64::new(0),
            fec_recovered: AtomicU64::new(0),
            seq_lost: AtomicU64::new(0),
            amp_fault_code: AtomicU8::new(0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RxNetConfig {
    pub device_id: u64,
    pub tx_control_addr: SocketAddr,
    pub tx_clock_addr: SocketAddr,
    pub bind_addr: String,
    pub audio_listen_port: u16,
    pub max_rate: u32,
}

pub struct RxNetThread {
    pub audio_local_addr: SocketAddr,
    handle: Option<JoinHandle<()>>,
}

impl RxNetThread {
    pub fn start(
        cfg: RxNetConfig,
        shared: Arc<RxSharedState>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let audio_sock = UdpSocket::bind((cfg.bind_addr.as_str(), cfg.audio_listen_port))
            .with_context(|| {
                format!(
                    "bind RX audio UDP socket {}:{}",
                    cfg.bind_addr, cfg.audio_listen_port
                )
            })?;
        audio_sock.set_nonblocking(true)?;
        let audio_local_addr = audio_sock.local_addr()?;

        let ctrl_sock = UdpSocket::bind((cfg.bind_addr.as_str(), 0))
            .context("bind RX control UDP socket")?;
        ctrl_sock.set_nonblocking(true)?;

        let clock_sock = UdpSocket::bind((cfg.bind_addr.as_str(), 0))
            .context("bind RX clock UDP socket")?;
        clock_sock.set_nonblocking(true)?;

        let handle = thread::Builder::new()
            .name(format!("waudio-rx-net-{:x}", cfg.device_id & 0xFFFF))
            .spawn(move || {
                run_rx_net(
                    cfg,
                    audio_sock,
                    ctrl_sock,
                    clock_sock,
                    audio_local_addr.port(),
                    shared,
                    shutdown,
                );
            })?;

        Ok(Self {
            audio_local_addr,
            handle: Some(handle),
        })
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_rx_net(
    cfg: RxNetConfig,
    audio_sock: UdpSocket,
    ctrl_sock: UdpSocket,
    clock_sock: UdpSocket,
    audio_udp_port: u16,
    shared: Arc<RxSharedState>,
    shutdown: Arc<AtomicBool>,
) {
    let mut rx_buf = [0u8; 4096];
    let mut tx_buf = [0u8; 256];
    let mut pcm_scratch = vec![0.0f32; 2048];
    let mut fec_dec = XorFecDecoder::new(8, 2048 * 4);

    let mut ping_seq = 0u32;
    let mut registered_ch: Option<LogicalChannel> = None;
    let mut expected_seq: Option<u32> = None;
    let mut active_session: u64 = 0;

    let mut next_register = Instant::now();
    let mut next_ping = Instant::now();
    let mut next_telemetry = Instant::now() + TELEMETRY_INTERVAL;

    while !shutdown.load(Ordering::Relaxed) {
        let mut did_work = false;
        let now = Instant::now();

        // 1. Register with TX until assigned a channel.
        if registered_ch.is_none() && now >= next_register {
            next_register = now + REGISTER_RETRY_INTERVAL;
            let reg = ControlPacket {
                device_id: cfg.device_id,
                command: ControlCommand::Register {
                    fw_ver: 0x0001_0000,
                    caps_flags: 0x01,
                    max_rate: cfg.max_rate,
                    supported_modes: 0b11,
                    audio_udp_port,
                },
            };
            if let Ok(n) = reg.encode(0, 0, &mut tx_buf) {
                let _ = ctrl_sock.send_to(&tx_buf[..n], cfg.tx_control_addr);
            }
        }

        // 2. Periodic two-way ClockPing for Min-RTT clock sync.
        if now >= next_ping {
            next_ping = now + PING_INTERVAL;
            ping_seq = ping_seq.wrapping_add(1);
            let ping = ClockPing {
                ping_seq,
                rx_tx_time_ns: mono_now_ns(),
            };
            if let Ok(n) = ping.encode(active_session, 0, &mut tx_buf[..CLOCK_PING_PACKET_LEN]) {
                let _ = clock_sock.send_to(&tx_buf[..n], cfg.tx_clock_addr);
            }
        }

        // 3. Receive ClockPong / ClockBeacon packets.
        while let Ok((len, _)) = clock_sock.recv_from(&mut rx_buf) {
            did_work = true;
            let t4_ns = mono_now_ns();
            if let Ok(common) = CommonHeader::decode(&rx_buf[..len]) {
                match common.packet_type {
                    PacketType::ClockPong => {
                        if let Ok((_, pong)) = ClockPong::decode(&rx_buf[..len]) {
                            shared.clock.lock().on_pong(&pong, t4_ns);
                        }
                    }
                    PacketType::ClockBeacon => {
                        if let Ok((_, beacon)) = ClockBeacon::decode(&rx_buf[..len]) {
                            shared.clock.lock().on_beacon(&beacon);
                        }
                    }
                    _ => {}
                }
            }
        }

        // 4. Receive Control commands from TX.
        while let Ok((len, _)) = ctrl_sock.recv_from(&mut rx_buf) {
            did_work = true;
            if let Ok((common, pkt)) = ControlPacket::decode(&rx_buf[..len])
                && pkt.device_id == cfg.device_id
            {
                match pkt.command {
                    ControlCommand::AssignChannel { logical_ch, .. } => {
                        let changed = registered_ch != Some(logical_ch);
                        registered_ch = Some(logical_ch);
                        active_session = common.session_id;
                        shared.session_id.store(active_session, Ordering::Relaxed);
                        shared
                            .assigned_channel
                            .store(logical_ch as u32, Ordering::Relaxed);
                        if changed {
                            // Flush stale channel audio before accepting the newly assigned channel.
                            shared.jitter.lock().clear();
                            fec_dec.reset();
                            expected_seq = None;
                        }
                        let ready = ControlPacket {
                            device_id: cfg.device_id,
                            command: ControlCommand::Ready {
                                assigned_ch: logical_ch,
                                buffered_samples: 0,
                            },
                        };
                        if let Ok(n) = ready.encode(active_session, 0, &mut tx_buf) {
                            let _ = ctrl_sock.send_to(&tx_buf[..n], cfg.tx_control_addr);
                        }
                        log::info!(
                            "waudio-rx 0x{:016x}: assigned channel {} (session 0x{:016x})",
                            cfg.device_id,
                            logical_ch.name(),
                            active_session
                        );
                    }
                    ControlCommand::MuteControl { mute, .. } => {
                        shared.muted.store(mute, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        }

        // 5. Receive Audio + XOR FEC packets.
        while let Ok((len, _)) = audio_sock.recv_from(&mut rx_buf) {
            did_work = true;
            let Ok(common) = CommonHeader::decode(&rx_buf[..len]) else {
                continue;
            };
            if active_session != 0 && common.session_id != active_session {
                // TX restarted: reset FEC & jitter state cleanly.
                active_session = common.session_id;
                shared.session_id.store(active_session, Ordering::Relaxed);
                fec_dec.reset();
                shared.jitter.lock().clear();
                shared.clock.lock().reset();
                expected_seq = None;
            } else if active_session == 0 {
                active_session = common.session_id;
                shared.session_id.store(active_session, Ordering::Relaxed);
            }
            shared
                .muted
                .store((common.flags & flags::MUTE) != 0, Ordering::Relaxed);

            match common.packet_type {
                PacketType::Audio => {
                    if let Ok(pkt) = decode_audio_packet(&rx_buf[..len]) {
                        // Track raw sequence gaps (before FEC).
                        if let Some(exp) = expected_seq {
                            let gap = pkt.header.seq.wrapping_sub(exp);
                            if gap > 0 && gap < 1000 {
                                shared.seq_lost.fetch_add(u64::from(gap), Ordering::Relaxed);
                            }
                        }
                        expected_seq = Some(pkt.header.seq.wrapping_add(1));

                        push_decoded_payload(
                            pkt.header.pts_samples,
                            pkt.header.sample_fmt,
                            pkt.payload,
                            &mut pcm_scratch,
                            &shared,
                        );
                        shared.audio_packets_rx.fetch_add(1, Ordering::Relaxed);

                        if let Ok(Some(rec)) = fec_dec.on_audio(&pkt.header, pkt.payload) {
                            push_decoded_payload(
                                rec.header.pts_samples,
                                rec.header.sample_fmt,
                                &rec.payload,
                                &mut pcm_scratch,
                                &shared,
                            );
                            shared.fec_recovered.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                PacketType::AudioFec => {
                    if let Ok(fec) = decode_audio_fec_packet(&rx_buf[..len])
                        && let Ok(Some(rec)) = fec_dec.on_fec(&fec.header, fec.xor_payload)
                    {
                        push_decoded_payload(
                            rec.header.pts_samples,
                            rec.header.sample_fmt,
                            &rec.payload,
                            &mut pcm_scratch,
                            &shared,
                        );
                        shared.fec_recovered.fetch_add(1, Ordering::Relaxed);
                    }
                }
                _ => {}
            }
        }

        // 6. Send periodic Telemetry heartbeat back to TX.
        if registered_ch.is_some() && now >= next_telemetry {
            next_telemetry = now + TELEMETRY_INTERVAL;
            let metrics = *shared.sync_metrics.lock();
            let jitter_us = shared.clock.lock().jitter_us();
            let tele = ControlPacket {
                device_id: cfg.device_id,
                command: ControlCommand::Telemetry {
                    seq_lost: shared.seq_lost.load(Ordering::Relaxed) as u32,
                    fec_recovered: shared.fec_recovered.load(Ordering::Relaxed) as u32,
                    jitter_us,
                    buf_level_samples: metrics
                        .buffered_samples
                        .round()
                        .clamp(0.0, f64::from(u16::MAX)) as u16,
                    phase_err_us: metrics
                        .phase_err_us
                        .round()
                        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
                    drift_ppm_x10: (metrics.drift_ppm * 10.0)
                        .round()
                        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
                    temp_c: 35,
                    amp_fault: shared.amp_fault_code.load(Ordering::Relaxed),
                },
            };
            if let Ok(n) = tele.encode(active_session, 0, &mut tx_buf) {
                let _ = ctrl_sock.send_to(&tx_buf[..n], cfg.tx_control_addr);
            }
        }

        if !did_work {
            thread::sleep(Duration::from_micros(500));
        }
    }
}

fn push_decoded_payload(
    pts_samples: u64,
    fmt: SampleFormat,
    payload: &[u8],
    pcm_scratch: &mut Vec<f32>,
    shared: &RxSharedState,
) {
    let needed = payload.len() / fmt.bytes_per_sample();
    if pcm_scratch.len() < needed {
        pcm_scratch.resize(needed, 0.0);
    }
    if let Ok(n) = decode_samples(payload, fmt, &mut pcm_scratch[..needed]) {
        shared.jitter.lock().write_packet(pts_samples, &pcm_scratch[..n]);
    }
}
