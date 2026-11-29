//! WAudio hybrid wired/wireless TX output backend.
//!
//! Integrates into Omniphony's [`crate::sync_output`] stage so `OutputCore`
//! feeds a 12-channel logical bus that is split in real time between local
//! wired DAC channels (aligned with [`WiredAlignDelayBank`]) and wireless RX
//! nodes over UDP (`waudio_proto`).

pub mod clock;
pub mod config;
pub mod router;
pub mod rx_manager;
pub mod wired_driver;
pub mod wireless_tx;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;

use anyhow::Result;
use audio_rt::frame_ring;
use parking_lot::Mutex;
use waudio_proto::control::{ControlCommand, ControlPacket};
use waudio_proto::{LOGICAL_CHANNELS, LogicalChannel, RxOutputMode, SampleFormat, flags};

use self::clock::{MasterClockAnchor, mono_now_ns};
use self::config::WaudioConfig;
use self::router::{WaudioRtProcessor, WirelessBatchMeta, triple_buffer};
use self::rx_manager::{
    OutboundControl, RxEndpoint, RxManagerConfig, RxManagerThread, RxRegistry,
};
use self::wired_driver::{MasterDriverHandle, TimerDriver};
use self::wireless_tx::{WirelessTxConfig, WirelessTxStats, WirelessTxThread};
use crate::sync_output::core::OutputCore;

/// Bound UDP ports of a running [`WaudioSyncOutput`] instance (useful when
/// configured with ephemeral port `0` in tests).
#[derive(Debug, Clone, Copy)]
pub struct WaudioBoundPorts {
    pub audio_addr: SocketAddr,
    pub clock_addr: SocketAddr,
    pub control_addr: SocketAddr,
}

/// Live control & telemetry handle for a running WAudio TX output.
pub struct WaudioControlHandle {
    pub session_id: u64,
    pub registry: Arc<RxRegistry>,
    pub clock_anchor: Arc<MasterClockAnchor>,
    pub tx_stats: Arc<WirelessTxStats>,
    pub wireless_overruns: Arc<AtomicU64>,
    pub bound_ports: WaudioBoundPorts,
    target_jitter_ms: u16,
    outbound_ctrl: Mutex<mpsc::Sender<OutboundControl>>,
}

impl WaudioControlHandle {
    pub fn endpoints(&self) -> Vec<RxEndpoint> {
        self.registry.endpoints_snapshot()
    }

    pub fn set_master_mute(&self, mute: bool) {
        self.registry.update_routing(|r| r.master_mute = mute);
    }

    /// Safely reassign a registered RX node to a new logical channel & output mode:
    /// immediately mutes the slot, transmits `AssignChannel` with a future
    /// `enable_at_pts`, and automatically unmutes once the RX confirms `Ready`.
    pub fn reassign_rx_channel(
        &self,
        device_id: u64,
        logical_ch: LogicalChannel,
        output_mode: RxOutputMode,
    ) -> Result<()> {
        let Some(dst) = self
            .registry
            .assign_channel(device_id, logical_ch, output_mode)
        else {
            anyhow::bail!("RX device 0x{device_id:016x} is not currently registered");
        };
        let enable_at_pts = self
            .clock_anchor
            .snapshot()
            .map(|s| s.master_sample_pos + u64::from(s.sample_rate_hz) / 10)
            .unwrap_or(0);
        let packet = ControlPacket {
            device_id,
            command: ControlCommand::AssignChannel {
                logical_ch,
                output_mode,
                target_jitter_ms: self.target_jitter_ms,
                enable_at_pts,
            },
        };
        self.outbound_ctrl
            .lock()
            .send(OutboundControl {
                dst,
                packet,
                flags: flags::ROUTE_CHANGE | flags::KEY_PTS_ENABLE,
            })
            .map_err(|_| anyhow::anyhow!("WAudio RX manager channel closed"))?;
        Ok(())
    }

    /// Mute or unmute a single RX node (updates TX routing snapshot and notifies RX).
    pub fn set_rx_mute(&self, device_id: u64, mute: bool) -> Result<()> {
        let Some(dst) = self.registry.set_rx_mute(device_id, mute) else {
            anyhow::bail!("RX device 0x{device_id:016x} is not currently registered");
        };
        let at_pts = self
            .clock_anchor
            .snapshot()
            .map(|s| s.master_sample_pos)
            .unwrap_or(0);
        let packet = ControlPacket {
            device_id,
            command: ControlCommand::MuteControl { mute, at_pts },
        };
        self.outbound_ctrl
            .lock()
            .send(OutboundControl {
                dst,
                packet,
                flags: if mute { flags::MUTE } else { 0 },
            })
            .map_err(|_| anyhow::anyhow!("WAudio RX manager channel closed"))?;
        Ok(())
    }
}

/// Running WAudio hybrid output backend. Dropping it cleanly stops all threads.
pub struct WaudioSyncOutput {
    shutdown: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    refusal: Arc<Mutex<Option<String>>>,
    control: Arc<WaudioControlHandle>,
    master_driver: MasterDriverHandle,
    wireless_tx: WirelessTxThread,
    rx_manager: RxManagerThread,
}

impl WaudioSyncOutput {
    /// Start WAudio TX output driving the provided [`OutputCore`].
    pub fn start(
        cfg: &WaudioConfig,
        sample_rate_hz: u32,
        quantum: u32,
        core: OutputCore,
    ) -> Result<Self> {
        let (initial_routing, static_endpoints) = cfg.build_initial_routing(sample_rate_hz)?;
        let (routing_writer, routing_reader) = triple_buffer(initial_routing.clone());
        let registry = Arc::new(RxRegistry::new(
            initial_routing,
            routing_writer,
            &static_endpoints,
        ));
        let clock_anchor = Arc::new(MasterClockAnchor::new());
        let wireless_overruns = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let streaming = Arc::new(AtomicBool::new(false));
        let refusal = Arc::new(Mutex::new(None));

        // Unique session ID per TX start (monotonic ns XOR pid).
        let session_id = mono_now_ns() ^ (u64::from(std::process::id()) << 32);

        // Lock-free SPSC rings from RT audio callback to wireless TX thread:
        // 500 ms PCM headroom + 512 metadata batches.
        let pcm_ring_frames = (sample_rate_hz as usize / 2).max(4096);
        let (wireless_pcm_tx, wireless_pcm_rx) = frame_ring::<f32>(LOGICAL_CHANNELS, pcm_ring_frames);
        let (wireless_meta_tx, wireless_meta_rx) = frame_ring::<WirelessBatchMeta>(1, 512);

        let packet_samples = cfg.packet_samples(sample_rate_hz);
        let max_frames = quantum.max(packet_samples as u32).max(4096) as usize;

        let processor = WaudioRtProcessor::new(
            core,
            sample_rate_hz,
            max_frames,
            routing_reader,
            wireless_pcm_tx,
            wireless_meta_tx,
            Arc::clone(&clock_anchor),
            Arc::clone(&wireless_overruns),
        );

        let beacon_broadcast_addr = match cfg.beacon_broadcast_addr.as_deref() {
            Some(s) => Some(s.parse()?),
            None => None,
        };

        let rx_manager = RxManagerThread::start(
            RxManagerConfig {
                bind_addr: cfg.bind_addr.clone(),
                clock_port: cfg.clock_port,
                control_port: cfg.control_port,
                session_id,
                target_jitter_ms: cfg.wireless_jitter_ms,
                beacon_broadcast_addr,
            },
            Arc::clone(&registry),
            Arc::clone(&clock_anchor),
            Arc::clone(&shutdown),
        )?;

        let wireless_tx = WirelessTxThread::start(
            WirelessTxConfig {
                bind_addr: cfg.bind_addr.clone(),
                audio_port: cfg.audio_port,
                session_id,
                sample_rate_hz,
                packet_samples,
                sample_format: SampleFormat::from(cfg.sample_format),
                fec_k: cfg.fec_k,
            },
            wireless_pcm_rx,
            wireless_meta_rx,
            Arc::clone(&registry),
            Arc::clone(&shutdown),
        )?;

        let bound_ports = WaudioBoundPorts {
            audio_addr: wireless_tx.audio_local_addr,
            clock_addr: rx_manager.clock_local_addr,
            control_addr: rx_manager.control_local_addr,
        };

        let wired_channels = cfg.effective_wired_channels();
        let master_driver = if wired_channels > 0 {
            #[cfg(target_os = "linux")]
            {
                MasterDriverHandle::Pipewire(wired_driver::PipewireWiredDriver::start(
                    processor,
                    cfg.wired_device.clone(),
                    wired_channels as u32,
                    sample_rate_hz,
                    quantum,
                    Arc::clone(&streaming),
                    Arc::clone(&refusal),
                    Arc::clone(&shutdown),
                )?)
            }
            #[cfg(not(target_os = "linux"))]
            {
                log::warn!(
                    "waudio: wired PipeWire driver is Linux-only; running pure-wireless timer master"
                );
                MasterDriverHandle::Timer(TimerDriver::start(
                    processor,
                    sample_rate_hz,
                    packet_samples,
                    Arc::clone(&streaming),
                    Arc::clone(&shutdown),
                )?)
            }
        } else {
            MasterDriverHandle::Timer(TimerDriver::start(
                processor,
                sample_rate_hz,
                packet_samples,
                Arc::clone(&streaming),
                Arc::clone(&shutdown),
            )?)
        };

        let control = Arc::new(WaudioControlHandle {
            session_id,
            registry,
            clock_anchor,
            tx_stats: Arc::clone(&wireless_tx.stats),
            wireless_overruns,
            bound_ports,
            target_jitter_ms: cfg.wireless_jitter_ms,
            outbound_ctrl: Mutex::new(rx_manager.outbound_tx.clone()),
        });

        log::info!(
            "waudio: TX started (session=0x{session_id:016x}, rate={sample_rate_hz} Hz, \
             wired_ch={wired_channels}, packet={}ms/{packet_samples}smp, fec_k={}, \
             audio={}, clock={}, control={})",
            cfg.packet_ms,
            cfg.fec_k,
            bound_ports.audio_addr,
            bound_ports.clock_addr,
            bound_ports.control_addr,
        );

        Ok(Self {
            shutdown,
            streaming,
            refusal,
            control,
            master_driver,
            wireless_tx,
            rx_manager,
        })
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    pub fn refusal(&self) -> Option<String> {
        self.refusal.lock().clone()
    }

    pub fn control(&self) -> &Arc<WaudioControlHandle> {
        &self.control
    }
}

impl Drop for WaudioSyncOutput {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.master_driver.join();
        self.wireless_tx.join();
        self.rx_manager.join();
    }
}
