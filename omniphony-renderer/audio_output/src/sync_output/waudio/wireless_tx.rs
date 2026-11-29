//! High-priority wireless audio packetizer, XOR FEC generator, and UDP sender.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use audio_rt::Consumer;
use socket2::{Domain, Protocol, Socket, Type};
use waudio_proto::audio::{
    AUDIO_PACKET_HEADER_LEN, AudioHeader, XorFecEncoder, encode_audio_fec_packet,
    encode_audio_packet,
};
use waudio_proto::{LOGICAL_CHANNELS, LogicalChannel, SampleFormat, encode_samples, flags};

use super::router::{MAX_RX_NODES, WirelessBatchMeta};
use super::rx_manager::{ActiveWirelessTarget, RxRegistry};

/// DSCP EF (0xB8 = 46 << 2) maps into Wi-Fi WMM `AC_VO` highest-priority queue.
const DSCP_EF_TOS: u32 = 0xB8;
/// Socket send buffer size (2 MiB) to absorb short Wi-Fi driver bursts.
const UDP_SEND_BUF_BYTES: usize = 2 * 1024 * 1024;

pub struct WirelessTxConfig {
    pub bind_addr: String,
    pub audio_port: u16,
    pub session_id: u64,
    pub sample_rate_hz: u32,
    pub packet_samples: usize,
    pub sample_format: SampleFormat,
    pub fec_k: u8,
}

#[derive(Debug, Default)]
pub struct WirelessTxStats {
    pub audio_packets_sent: AtomicU64,
    pub fec_packets_sent: AtomicU64,
    pub send_errors: AtomicU64,
}

pub struct WirelessTxThread {
    pub audio_local_addr: SocketAddr,
    pub stats: Arc<WirelessTxStats>,
    handle: Option<JoinHandle<()>>,
}

struct SlotTxState {
    seq: u32,
    fec: Option<XorFecEncoder>,
}

impl WirelessTxThread {
    pub fn start(
        cfg: WirelessTxConfig,
        pcm_rx: Consumer<f32>,
        meta_rx: Consumer<WirelessBatchMeta>,
        registry: Arc<RxRegistry>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let bind_sa: SocketAddr = format!("{}:{}", cfg.bind_addr, cfg.audio_port)
            .parse()
            .with_context(|| {
                format!("invalid WAudio bind addr {}:{}", cfg.bind_addr, cfg.audio_port)
            })?;
        let domain = if bind_sa.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
            .context("create WAudio audio UDP socket")?;
        let _ = sock.set_send_buffer_size(UDP_SEND_BUF_BYTES);
        if bind_sa.is_ipv4() {
            let _ = sock.set_tos_v4(DSCP_EF_TOS);
        }
        sock.bind(&bind_sa.into())
            .with_context(|| format!("bind WAudio audio UDP socket {bind_sa}"))?;
        let udp: UdpSocket = sock.into();
        let audio_local_addr = udp.local_addr()?;

        let stats = Arc::new(WirelessTxStats::default());
        let stats_clone = Arc::clone(&stats);
        let handle = thread::Builder::new()
            .name("waudio-wireless-tx".into())
            .spawn(move || {
                run_wireless_tx(cfg, udp, pcm_rx, meta_rx, registry, stats_clone, shutdown);
            })?;

        Ok(Self {
            audio_local_addr,
            stats,
            handle: Some(handle),
        })
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_wireless_tx(
    cfg: WirelessTxConfig,
    udp: UdpSocket,
    mut pcm_rx: Consumer<f32>,
    mut meta_rx: Consumer<WirelessBatchMeta>,
    registry: Arc<RxRegistry>,
    stats: Arc<WirelessTxStats>,
    shutdown: Arc<AtomicBool>,
) {
    let pkt_samples = cfg.packet_samples.max(1);
    let payload_bytes = pkt_samples * cfg.sample_format.bytes_per_sample();

    let mut slot_states: [SlotTxState; MAX_RX_NODES] = std::array::from_fn(|_| SlotTxState {
        seq: 0,
        fec: if cfg.fec_k > 0 {
            XorFecEncoder::new(cfg.fec_k, payload_bytes).ok()
        } else {
            None
        },
    });

    // Interleaved 12ch staging buffer to slice arbitrary RT cycle sizes into exact `pkt_samples`.
    let mut stage_pcm: Vec<f32> = Vec::with_capacity(pkt_samples * 4 * LOGICAL_CHANNELS);
    let mut stage_start_pos: u64 = 0;
    let mut stage_has_pos = false;

    let mut batch_meta = [WirelessBatchMeta::default(); 16];
    let mut pull_pcm = vec![0.0f32; 4096 * LOGICAL_CHANNELS];
    let mut mono_scratch = vec![0.0f32; pkt_samples];
    let mut payload_buf = vec![0u8; payload_bytes];
    let mut wire_buf = vec![0u8; AUDIO_PACKET_HEADER_LEN + payload_bytes];
    let mut targets: Vec<ActiveWirelessTarget> = Vec::with_capacity(MAX_RX_NODES);

    while !shutdown.load(Ordering::Relaxed) {
        let n_meta = meta_rx.read_up_to(&mut batch_meta);
        if n_meta == 0 {
            thread::sleep(Duration::from_micros(500));
            continue;
        }

        for meta in &batch_meta[..n_meta] {
            let frames = usize::from(meta.frame_count);
            if frames == 0 {
                continue;
            }
            if pull_pcm.len() < frames * LOGICAL_CHANNELS {
                pull_pcm.resize(frames * LOGICAL_CHANNELS, 0.0);
            }
            if !pcm_rx.read_exact(&mut pull_pcm[..frames * LOGICAL_CHANNELS]) {
                continue;
            }

            // Detect discontinuity in master_sample_pos and realign staging cursor.
            let staged_frames = stage_pcm.len() / LOGICAL_CHANNELS;
            if !stage_has_pos
                || stage_start_pos.wrapping_add(staged_frames as u64) != meta.master_sample_pos
            {
                stage_pcm.clear();
                stage_start_pos = meta.master_sample_pos;
                stage_has_pos = true;
                for st in &mut slot_states {
                    if let Some(fec) = st.fec.as_mut() {
                        fec.reset();
                    }
                }
            }
            let stage_lead_samples = meta.wireless_lead_samples;
            stage_pcm.extend_from_slice(&pull_pcm[..frames * LOGICAL_CHANNELS]);

            // Emit full `pkt_samples` packets whenever enough frames have accumulated.
            while stage_pcm.len() >= pkt_samples * LOGICAL_CHANNELS {
                registry.active_targets(&mut targets);
                let pts_samples = stage_start_pos.wrapping_add(u64::from(stage_lead_samples));

                for target in &targets {
                    let ch = usize::from(target.logical_ch);
                    if ch >= LOGICAL_CHANNELS || target.slot >= MAX_RX_NODES {
                        continue;
                    }
                    let Ok(logical_ch) = LogicalChannel::from_u8(target.logical_ch) else {
                        continue;
                    };

                    if target.muted {
                        mono_scratch.fill(0.0);
                    } else {
                        for (i, dst) in mono_scratch.iter_mut().enumerate() {
                            *dst = stage_pcm[i * LOGICAL_CHANNELS + ch] * target.gain;
                        }
                    }

                    if encode_samples(&mono_scratch, cfg.sample_format, &mut payload_buf).is_err() {
                        continue;
                    }

                    let st = &mut slot_states[target.slot];
                    let (fec_group_id, fec_index, fec_k) = st
                        .fec
                        .as_ref()
                        .map_or((0, 0, 0), XorFecEncoder::next_tags);
                    let header = AudioHeader {
                        pts_samples,
                        seq: st.seq,
                        sample_rate: cfg.sample_rate_hz,
                        logical_ch,
                        sample_fmt: cfg.sample_format,
                        sample_count: pkt_samples as u16,
                        fec_group_id,
                        fec_index,
                        fec_k,
                    };
                    st.seq = st.seq.wrapping_add(1);

                    let pkt_flags = if target.muted { flags::MUTE } else { 0 };
                    if let Ok(n) = encode_audio_packet(
                        cfg.session_id,
                        pkt_flags,
                        &header,
                        &payload_buf,
                        &mut wire_buf,
                    ) {
                        if udp.send_to(&wire_buf[..n], target.addr).is_ok() {
                            stats.audio_packets_sent.fetch_add(1, Ordering::Relaxed);
                        } else {
                            stats.send_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    if let Some(fec) = st.fec.as_mut()
                        && let Ok(Some((fec_hdr, parity))) = fec.push(&header, &payload_buf)
                        && let Ok(n) = encode_audio_fec_packet(
                            cfg.session_id,
                            pkt_flags,
                            &fec_hdr,
                            parity,
                            &mut wire_buf,
                        )
                    {
                        if udp.send_to(&wire_buf[..n], target.addr).is_ok() {
                            stats.fec_packets_sent.fetch_add(1, Ordering::Relaxed);
                        } else {
                            stats.send_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }

                // Consume emitted frames from front of staging buffer.
                let consumed_samples = pkt_samples * LOGICAL_CHANNELS;
                stage_pcm.drain(..consumed_samples);
                stage_start_pos = stage_start_pos.wrapping_add(pkt_samples as u64);
            }
        }
    }
}
