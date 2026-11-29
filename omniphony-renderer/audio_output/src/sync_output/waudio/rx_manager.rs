//! RX node registry, heartbeat watchdog, ClockBeacon broadcaster,
//! ClockPing/ClockPong responder, and safe dynamic channel assignment.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Mutex, RwLock};
use waudio_proto::control::{ControlCommand, ControlPacket};
use waudio_proto::sync::{
    CLOCK_BEACON_PACKET_LEN, CLOCK_PONG_PACKET_LEN, ClockBeacon, ClockPing, ClockPong,
};
use waudio_proto::{LogicalChannel, RxOutputMode, flags};

use super::clock::{MasterClockAnchor, mono_now_ns};
use super::config::StaticWirelessEndpoint;
use super::router::{MAX_RX_NODES, RoutingSnapshot, TripleBufferWriter, WirelessSlot};

/// Heartbeat timeout after which a dynamically registered RX is marked offline.
const RX_HEARTBEAT_TIMEOUT_NS: u64 = 1_500_000_000; // 1.5 s
/// Periodic `ClockBeacon` interval.
const BEACON_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxNodeState {
    Offline,
    Registered,
    Ready,
    Fault,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RxTelemetrySnapshot {
    pub seq_lost: u32,
    pub fec_recovered: u32,
    pub jitter_us: u16,
    pub buf_level_samples: u16,
    pub phase_err_us: i16,
    pub drift_ppm_x10: i16,
    pub temp_c: i8,
    pub amp_fault: u8,
}

/// Runtime state of one wireless RX slot.
#[derive(Debug, Clone)]
pub struct RxEndpoint {
    pub slot: usize,
    pub device_id: u64,
    /// Destination UDP address for audio packets.
    pub audio_addr: Option<SocketAddr>,
    /// Source UDP address seen on the control port (for AssignChannel / MuteControl).
    pub control_addr: Option<SocketAddr>,
    /// True when pre-seeded via `static_addr` in config (not evicted by heartbeat timeout).
    pub is_static: bool,
    pub state: RxNodeState,
    pub logical_ch: LogicalChannel,
    pub output_mode: RxOutputMode,
    pub gain: f32,
    pub muted: bool,
    pub last_seen_ns: u64,
    pub telemetry: RxTelemetrySnapshot,
}

/// Snapshot consumed by `wireless_tx` without touching the RT thread.
#[derive(Debug, Clone, Copy)]
pub struct ActiveWirelessTarget {
    pub slot: usize,
    pub device_id: u64,
    pub addr: SocketAddr,
    pub logical_ch: u8,
    pub gain: f32,
    pub muted: bool,
}

/// Shared non-RT registry of RX endpoints and routing table writer.
pub struct RxRegistry {
    endpoints: RwLock<[Option<RxEndpoint>; MAX_RX_NODES]>,
    routing_state: Mutex<RoutingState>,
}

struct RoutingState {
    current: RoutingSnapshot,
    writer: TripleBufferWriter<RoutingSnapshot>,
}

impl RxRegistry {
    pub fn new(
        initial_routing: RoutingSnapshot,
        routing_writer: TripleBufferWriter<RoutingSnapshot>,
        static_endpoints: &[StaticWirelessEndpoint],
    ) -> Self {
        let mut endpoints: [Option<RxEndpoint>; MAX_RX_NODES] = std::array::from_fn(|_| None);
        for (slot, ws) in initial_routing.wireless_sources.iter().enumerate() {
            if let Some(ws) = ws {
                let logical_ch = LogicalChannel::from_u8(ws.logical_ch).unwrap_or(LogicalChannel::FL);
                let static_ep = static_endpoints.iter().find(|e| e.device_id == ws.device_id);
                endpoints[slot] = Some(RxEndpoint {
                    slot,
                    device_id: ws.device_id,
                    audio_addr: static_ep.map(|e| e.addr),
                    control_addr: None,
                    is_static: static_ep.is_some(),
                    state: if static_ep.is_some() {
                        RxNodeState::Ready
                    } else {
                        RxNodeState::Offline
                    },
                    logical_ch,
                    output_mode: ws.output_mode,
                    gain: ws.gain,
                    muted: ws.muted,
                    last_seen_ns: 0,
                    telemetry: RxTelemetrySnapshot::default(),
                });
            }
        }
        Self {
            endpoints: RwLock::new(endpoints),
            routing_state: Mutex::new(RoutingState {
                current: initial_routing,
                writer: routing_writer,
            }),
        }
    }

    /// Collect all currently routable wireless targets for `wireless_tx`.
    pub fn active_targets(&self, out: &mut Vec<ActiveWirelessTarget>) {
        out.clear();
        let guard = self.endpoints.read();
        for ep in guard.iter().flatten() {
            if matches!(ep.state, RxNodeState::Ready | RxNodeState::Registered)
                && let Some(addr) = ep.audio_addr
            {
                out.push(ActiveWirelessTarget {
                    slot: ep.slot,
                    device_id: ep.device_id,
                    addr,
                    logical_ch: ep.logical_ch as u8,
                    gain: ep.gain,
                    muted: ep.muted || ep.state != RxNodeState::Ready,
                });
            }
        }
    }

    /// Snapshot of all known RX nodes for diagnostics / telemetry.
    pub fn endpoints_snapshot(&self) -> Vec<RxEndpoint> {
        self.endpoints
            .read()
            .iter()
            .flatten()
            .cloned()
            .collect()
    }

    /// Publish an updated [`RoutingSnapshot`] to the RT thread atomically.
    pub fn update_routing<F>(&self, f: F) -> RoutingSnapshot
    where
        F: FnOnce(&mut RoutingSnapshot),
    {
        let mut st = self.routing_state.lock();
        f(&mut st.current);
        st.current.generation = st.current.generation.wrapping_add(1);
        let cloned = st.current.clone();
        st.writer.publish(cloned.clone());
        cloned
    }

    pub fn current_routing(&self) -> RoutingSnapshot {
        self.routing_state.lock().current.clone()
    }

    /// Register or refresh an RX node from a `ControlCommand::Register` packet.
    /// Returns the assigned `(logical_ch, output_mode)` if a route exists for
    /// this `device_id`.
    pub fn on_register(
        &self,
        device_id: u64,
        src_addr: SocketAddr,
        audio_udp_port: u16,
        now_ns: u64,
    ) -> Option<(LogicalChannel, RxOutputMode)> {
        let mut guard = self.endpoints.write();
        let audio_addr = SocketAddr::new(src_addr.ip(), audio_udp_port);

        if let Some(ep) = guard
            .iter_mut()
            .flatten()
            .find(|ep| ep.device_id == device_id)
        {
            ep.audio_addr = Some(audio_addr);
            ep.control_addr = Some(src_addr);
            ep.last_seen_ns = now_ns;
            if ep.state == RxNodeState::Offline {
                ep.state = RxNodeState::Registered;
            }
            return Some((ep.logical_ch, ep.output_mode));
        }

        // Unconfigured RX: allocate a free slot (unassigned/muted until configured).
        let free_slot = guard.iter().position(|e| e.is_none())?;
        guard[free_slot] = Some(RxEndpoint {
            slot: free_slot,
            device_id,
            audio_addr: Some(audio_addr),
            control_addr: Some(src_addr),
            is_static: false,
            state: RxNodeState::Registered,
            logical_ch: LogicalChannel::FL,
            output_mode: RxOutputMode::Line,
            gain: 1.0,
            muted: true,
            last_seen_ns: now_ns,
            telemetry: RxTelemetrySnapshot::default(),
        });
        None
    }

    pub fn on_ready(&self, device_id: u64, assigned_ch: LogicalChannel, now_ns: u64) {
        let mut slot_update = None;
        {
            let mut guard = self.endpoints.write();
            if let Some(ep) = guard
                .iter_mut()
                .flatten()
                .find(|ep| ep.device_id == device_id)
            {
                ep.logical_ch = assigned_ch;
                ep.state = RxNodeState::Ready;
                ep.muted = false;
                ep.last_seen_ns = now_ns;
                slot_update = Some((ep.slot, ep.gain, ep.output_mode));
            }
        }
        if let Some((slot, gain, output_mode)) = slot_update {
            self.update_routing(|r| {
                r.wireless_sources[slot] = Some(WirelessSlot {
                    logical_ch: assigned_ch as u8,
                    device_id,
                    gain,
                    muted: false,
                    output_mode,
                });
            });
        }
    }

    /// Update telemetry from RX. Returns `Some(control_addr)` when a hardware
    /// `amp_fault` occurred so the manager immediately transmits a failsafe mute.
    pub fn on_telemetry(
        &self,
        device_id: u64,
        telemetry: RxTelemetrySnapshot,
        now_ns: u64,
    ) -> Option<SocketAddr> {
        let mut fault_slot = None;
        let mut fault_ctrl_addr = None;
        {
            let mut guard = self.endpoints.write();
            if let Some(ep) = guard
                .iter_mut()
                .flatten()
                .find(|ep| ep.device_id == device_id)
            {
                ep.last_seen_ns = now_ns;
                ep.telemetry = telemetry;
                if telemetry.amp_fault != 0 {
                    ep.state = RxNodeState::Fault;
                    ep.muted = true;
                    fault_slot = Some(ep.slot);
                    fault_ctrl_addr = ep.control_addr;
                }
            }
        }
        if let Some(slot) = fault_slot {
            self.update_routing(|r| {
                if let Some(ws) = r.wireless_sources[slot].as_mut() {
                    ws.muted = true;
                }
            });
        }
        fault_ctrl_addr
    }

    /// Set mute state for a single RX node and mirror into `RoutingSnapshot`.
    pub fn set_rx_mute(&self, device_id: u64, mute: bool) -> Option<SocketAddr> {
        let mut control_addr = None;
        let mut target_slot = None;
        {
            let mut guard = self.endpoints.write();
            if let Some(ep) = guard
                .iter_mut()
                .flatten()
                .find(|ep| ep.device_id == device_id)
            {
                ep.muted = mute;
                control_addr = ep.control_addr;
                target_slot = Some(ep.slot);
            }
        }
        if let Some(slot) = target_slot {
            self.update_routing(|r| {
                if let Some(ws) = r.wireless_sources[slot].as_mut() {
                    ws.muted = mute;
                }
            });
        }
        control_addr
    }

    /// Reassign a known RX device to a new logical channel & output mode.
    /// Mutes the slot immediately until the RX confirms `Ready`.
    pub fn assign_channel(
        &self,
        device_id: u64,
        logical_ch: LogicalChannel,
        output_mode: RxOutputMode,
    ) -> Option<SocketAddr> {
        let mut control_addr = None;
        let mut target_slot = None;
        {
            let mut guard = self.endpoints.write();
            if let Some(ep) = guard
                .iter_mut()
                .flatten()
                .find(|ep| ep.device_id == device_id)
            {
                ep.logical_ch = logical_ch;
                ep.output_mode = output_mode;
                ep.state = RxNodeState::Registered;
                ep.muted = true;
                control_addr = ep.control_addr;
                target_slot = Some((ep.slot, ep.gain));
            }
        }
        if let Some((slot, gain)) = target_slot {
            self.update_routing(|r| {
                r.wireless_sources[slot] = Some(WirelessSlot {
                    logical_ch: logical_ch as u8,
                    device_id,
                    gain,
                    muted: true,
                    output_mode,
                });
            });
        }
        control_addr
    }

    /// Evict dynamically registered nodes whose heartbeat expired.
    fn expire_stale_nodes(&self, now_ns: u64) {
        let mut guard = self.endpoints.write();
        for ep in guard.iter_mut().flatten() {
            if !ep.is_static
                && ep.state != RxNodeState::Offline
                && now_ns.saturating_sub(ep.last_seen_ns) > RX_HEARTBEAT_TIMEOUT_NS
            {
                log::warn!(
                    "waudio rx_manager: device 0x{:016x} ({}) heartbeat timed out, marking offline",
                    ep.device_id,
                    ep.logical_ch.name()
                );
                ep.state = RxNodeState::Offline;
            }
        }
    }
}

/// Outbound control packet enqueued by [`super::WaudioControlHandle`] for
/// immediate transmission on the TX control UDP socket.
#[derive(Debug, Clone, Copy)]
pub struct OutboundControl {
    pub dst: SocketAddr,
    pub packet: ControlPacket,
    pub flags: u16,
}

pub struct RxManagerConfig {
    pub bind_addr: String,
    pub clock_port: u16,
    pub control_port: u16,
    pub session_id: u64,
    pub target_jitter_ms: u16,
    pub beacon_broadcast_addr: Option<SocketAddr>,
}

pub struct RxManagerThread {
    pub clock_local_addr: SocketAddr,
    pub control_local_addr: SocketAddr,
    pub outbound_tx: mpsc::Sender<OutboundControl>,
    handle: Option<JoinHandle<()>>,
}

impl RxManagerThread {
    pub fn start(
        cfg: RxManagerConfig,
        registry: Arc<RxRegistry>,
        clock_anchor: Arc<MasterClockAnchor>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let clock_sock = UdpSocket::bind((cfg.bind_addr.as_str(), cfg.clock_port)).with_context(
            || format!("bind WAudio clock socket {}:{}", cfg.bind_addr, cfg.clock_port),
        )?;
        clock_sock.set_nonblocking(true)?;
        if cfg.beacon_broadcast_addr.is_some() {
            let _ = clock_sock.set_broadcast(true);
        }
        let clock_local_addr = clock_sock.local_addr()?;

        let control_sock = UdpSocket::bind((cfg.bind_addr.as_str(), cfg.control_port))
            .with_context(|| {
                format!(
                    "bind WAudio control socket {}:{}",
                    cfg.bind_addr, cfg.control_port
                )
            })?;
        control_sock.set_nonblocking(true)?;
        let control_local_addr = control_sock.local_addr()?;

        let (outbound_tx, outbound_rx) = mpsc::channel();

        let handle = thread::Builder::new()
            .name("waudio-rx-mgr".into())
            .spawn(move || {
                run_rx_manager(
                    clock_sock,
                    control_sock,
                    outbound_rx,
                    cfg.session_id,
                    cfg.target_jitter_ms,
                    cfg.beacon_broadcast_addr,
                    registry,
                    clock_anchor,
                    shutdown,
                );
            })?;

        Ok(Self {
            clock_local_addr,
            control_local_addr,
            outbound_tx,
            handle: Some(handle),
        })
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_rx_manager(
    clock_sock: UdpSocket,
    control_sock: UdpSocket,
    outbound_rx: mpsc::Receiver<OutboundControl>,
    session_id: u64,
    target_jitter_ms: u16,
    beacon_broadcast_addr: Option<SocketAddr>,
    registry: Arc<RxRegistry>,
    clock_anchor: Arc<MasterClockAnchor>,
    shutdown: Arc<AtomicBool>,
) {
    let mut rx_buf = [0u8; 512];
    let mut tx_buf = [0u8; 128];
    let mut beacon_seq = 0u32;
    let mut next_beacon = Instant::now();
    let mut next_watchdog = Instant::now() + Duration::from_millis(250);
    let mut active_targets = Vec::with_capacity(MAX_RX_NODES);

    while !shutdown.load(Ordering::Relaxed) {
        let mut did_work = false;

        // 0. Transmit any host-initiated control commands (reassignment / mute).
        while let Ok(cmd) = outbound_rx.try_recv() {
            did_work = true;
            if let Ok(n) = cmd.packet.encode(session_id, cmd.flags, &mut tx_buf) {
                let _ = control_sock.send_to(&tx_buf[..n], cmd.dst);
            }
        }

        // 1. Drain clock ping packets immediately for lowest timestamp jitter.
        while let Ok((len, src)) = clock_sock.recv_from(&mut rx_buf) {
            did_work = true;
            let t2_ns = mono_now_ns();
            if let Ok((_hdr, ping)) = ClockPing::decode(&rx_buf[..len])
                && let Some((pos_at_t2, sample_rate)) = clock_anchor.extrapolate_sample_pos(t2_ns)
            {
                let t3_ns = mono_now_ns();
                let pong = ClockPong {
                    ping_seq: ping.ping_seq,
                    sample_rate,
                    rx_tx_time_ns: ping.rx_tx_time_ns,
                    tx_rx_time_ns: t2_ns,
                    tx_tx_time_ns: t3_ns,
                    tx_master_sample_pos_at_t2: pos_at_t2,
                };
                if let Ok(n) = pong.encode(session_id, 0, &mut tx_buf[..CLOCK_PONG_PACKET_LEN]) {
                    let _ = clock_sock.send_to(&tx_buf[..n], src);
                }
            }
        }

        // 2. Drain control / telemetry packets.
        while let Ok((len, src)) = control_sock.recv_from(&mut rx_buf) {
            did_work = true;
            let now_ns = mono_now_ns();
            if let Ok((_hdr, pkt)) = ControlPacket::decode(&rx_buf[..len]) {
                match pkt.command {
                    ControlCommand::Register { audio_udp_port, .. } => {
                        if let Some((logical_ch, output_mode)) =
                            registry.on_register(pkt.device_id, src, audio_udp_port, now_ns)
                        {
                            let enable_at_pts = clock_anchor
                                .snapshot()
                                .map(|s| s.master_sample_pos + u64::from(s.sample_rate_hz) / 10)
                                .unwrap_or(0);
                            let reply = ControlPacket {
                                device_id: pkt.device_id,
                                command: ControlCommand::AssignChannel {
                                    logical_ch,
                                    output_mode,
                                    target_jitter_ms,
                                    enable_at_pts,
                                },
                            };
                            if let Ok(n) = reply.encode(session_id, 0, &mut tx_buf) {
                                let _ = control_sock.send_to(&tx_buf[..n], src);
                            }
                            log::info!(
                                "waudio rx_manager: registered 0x{:016x} ({src}, audio port {audio_udp_port}) -> {}",
                                pkt.device_id,
                                logical_ch.name()
                            );
                        } else {
                            log::info!(
                                "waudio rx_manager: registered unrouted device 0x{:016x} ({src})",
                                pkt.device_id
                            );
                        }
                    }
                    ControlCommand::Ready { assigned_ch, .. } => {
                        registry.on_ready(pkt.device_id, assigned_ch, now_ns);
                        log::info!(
                            "waudio rx_manager: device 0x{:016x} ready on {}",
                            pkt.device_id,
                            assigned_ch.name()
                        );
                    }
                    ControlCommand::Telemetry {
                        seq_lost,
                        fec_recovered,
                        jitter_us,
                        buf_level_samples,
                        phase_err_us,
                        drift_ppm_x10,
                        temp_c,
                        amp_fault,
                    } => {
                        if let Some(fault_addr) = registry.on_telemetry(
                            pkt.device_id,
                            RxTelemetrySnapshot {
                                seq_lost,
                                fec_recovered,
                                jitter_us,
                                buf_level_samples,
                                phase_err_us,
                                drift_ppm_x10,
                                temp_c,
                                amp_fault,
                            },
                            now_ns,
                        ) {
                            log::error!(
                                "waudio rx_manager: amp_fault=0x{amp_fault:02x} on device 0x{:016x}, sending failsafe mute",
                                pkt.device_id
                            );
                            let mute_pkt = ControlPacket {
                                device_id: pkt.device_id,
                                command: ControlCommand::MuteControl {
                                    mute: true,
                                    at_pts: 0,
                                },
                            };
                            if let Ok(n) = mute_pkt.encode(session_id, flags::MUTE, &mut tx_buf) {
                                let _ = control_sock.send_to(&tx_buf[..n], fault_addr);
                            }
                        }
                    }
                    ControlCommand::AssignChannel { .. } | ControlCommand::MuteControl { .. } => {}
                }
            }
        }

        // 3. Emit periodic ClockBeacon.
        let now = Instant::now();
        if now >= next_beacon {
            next_beacon = now + BEACON_INTERVAL;
            if let Some(snap) = clock_anchor.snapshot() {
                beacon_seq = beacon_seq.wrapping_add(1);
                let beacon = ClockBeacon {
                    beacon_seq,
                    sample_rate: snap.sample_rate_hz,
                    master_sample_pos: snap.master_sample_pos,
                    tx_mono_ns: snap.mono_time_ns,
                    wifi_tsf_us: 0,
                };
                if let Ok(n) =
                    beacon.encode(session_id, 0, &mut tx_buf[..CLOCK_BEACON_PACKET_LEN])
                {
                    if let Some(bcast) = beacon_broadcast_addr {
                        let _ = clock_sock.send_to(&tx_buf[..n], bcast);
                    } else {
                        registry.active_targets(&mut active_targets);
                        for target in &active_targets {
                            let clock_dst =
                                SocketAddr::new(target.addr.ip(), clock_sock.local_addr().map(|a| a.port()).unwrap_or(waudio_proto::DEFAULT_CLOCK_PORT));
                            let _ = clock_sock.send_to(&tx_buf[..n], clock_dst);
                        }
                    }
                }
            }
        }

        // 4. Periodic heartbeat watchdog.
        if now >= next_watchdog {
            next_watchdog = now + Duration::from_millis(250);
            registry.expire_stale_nodes(mono_now_ns());
        }

        if !did_work {
            thread::sleep(Duration::from_millis(1));
        }
    }
}
