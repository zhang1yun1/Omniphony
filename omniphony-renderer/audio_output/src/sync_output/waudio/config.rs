//! WAudio TX output configuration (YAML parsing, validation, and initial routing).

use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use waudio_proto::{
    DEFAULT_AUDIO_PORT, DEFAULT_CLOCK_PORT, DEFAULT_CONTROL_PORT, LogicalChannel, RxOutputMode,
    SampleFormat,
};

use super::router::{
    MAX_RX_NODES, MAX_WIRED_CHANNELS, RoutingSnapshot, WiredSlot, WirelessSlot,
};

/// Wire sample format setting in YAML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleFormatConfig {
    #[default]
    Pcm24,
    Pcm32,
    F32,
}

impl From<SampleFormatConfig> for SampleFormat {
    fn from(v: SampleFormatConfig) -> Self {
        match v {
            SampleFormatConfig::Pcm24 => Self::Pcm24LePacked,
            SampleFormatConfig::Pcm32 => Self::Pcm32Le,
            SampleFormatConfig::F32 => Self::F32Le,
        }
    }
}

/// RX output path mode setting in YAML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RxModeConfig {
    Line,
    #[default]
    Power,
}

impl From<RxModeConfig> for RxOutputMode {
    fn from(v: RxModeConfig) -> Self {
        match v {
            RxModeConfig::Line => Self::Line,
            RxModeConfig::Power => Self::Power,
        }
    }
}

/// Single logical-to-physical route entry in YAML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum RouteTargetConfig {
    Wired {
        channel: u8,
        #[serde(default = "default_gain_db")]
        gain_db: f32,
        #[serde(default)]
        extra_delay_ms: f32,
        #[serde(default)]
        muted: bool,
    },
    Wireless {
        /// Hex (`"0x..."`) or decimal 64-bit stable RX device ID.
        device_id: String,
        #[serde(default)]
        mode: RxModeConfig,
        /// Optional static UDP destination (`ip:port`) for direct testing
        /// before dynamic RX registration arrives.
        #[serde(default)]
        static_addr: Option<String>,
        #[serde(default = "default_gain_db")]
        gain_db: f32,
        #[serde(default)]
        muted: bool,
    },
}

fn default_gain_db() -> f32 {
    0.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteConfig {
    pub logical: String,
    #[serde(flatten)]
    pub target: RouteTargetConfig,
}

/// Complete WAudio hybrid wired/wireless TX configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaudioConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default = "default_audio_port")]
    pub audio_port: u16,
    #[serde(default = "default_clock_port")]
    pub clock_port: u16,
    #[serde(default = "default_control_port")]
    pub control_port: u16,
    /// Audio packet duration in milliseconds (default 4 ms = 192 samples @ 48 kHz).
    #[serde(default = "default_packet_ms")]
    pub packet_ms: u16,
    /// XOR FEC group size `K` (`0` disables FEC; default `4`).
    #[serde(default = "default_fec_k")]
    pub fec_k: u8,
    #[serde(default)]
    pub sample_format: SampleFormatConfig,
    /// Target RX jitter buffer depth in milliseconds (default 40 ms).
    #[serde(default = "default_wireless_jitter_ms")]
    pub wireless_jitter_ms: u16,
    /// Additional network + scheduler transport lead (ms) added onto PTS.
    #[serde(default = "default_network_lead_ms")]
    pub network_lead_ms: u16,
    /// Fine calibration offset (ms) applied to the wired alignment delay.
    #[serde(default)]
    pub wired_align_offset_ms: f32,
    /// Optional wired PipeWire sink node name (`None` = system default when
    /// `wired_channels > 0`, or pure-wireless `TimerFd` mode when `wired_channels == 0`).
    #[serde(default)]
    pub wired_device: Option<String>,
    /// Number of local wired DAC channels (`0` forces pure-wireless TimerFd clock).
    #[serde(default)]
    pub wired_channels: u16,
    /// Optional broadcast/unicast target for periodic `ClockBeacon` packets.
    #[serde(default)]
    pub beacon_broadcast_addr: Option<String>,
    /// Logical → physical route definitions.
    #[serde(default)]
    pub routes: Vec<RouteConfig>,
}

fn default_bind_addr() -> String {
    "0.0.0.0".to_string()
}
fn default_audio_port() -> u16 {
    DEFAULT_AUDIO_PORT
}
fn default_clock_port() -> u16 {
    DEFAULT_CLOCK_PORT
}
fn default_control_port() -> u16 {
    DEFAULT_CONTROL_PORT
}
fn default_packet_ms() -> u16 {
    4
}
fn default_fec_k() -> u8 {
    4
}
fn default_wireless_jitter_ms() -> u16 {
    40
}
fn default_network_lead_ms() -> u16 {
    6
}

impl Default for WaudioConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            audio_port: default_audio_port(),
            clock_port: default_clock_port(),
            control_port: default_control_port(),
            packet_ms: default_packet_ms(),
            fec_k: default_fec_k(),
            sample_format: SampleFormatConfig::Pcm24,
            wireless_jitter_ms: default_wireless_jitter_ms(),
            network_lead_ms: default_network_lead_ms(),
            wired_align_offset_ms: 0.0,
            wired_device: None,
            wired_channels: 0,
            beacon_broadcast_addr: None,
            routes: Vec::new(),
        }
    }
}

/// Optional wrapper so a standalone YAML file or a shared `config.yaml` with a
/// top-level `waudio:` key both deserialize cleanly.
#[derive(Debug, Deserialize)]
struct SharedConfigEnvelope {
    waudio: Option<WaudioConfig>,
}

/// Static endpoint pre-seeded from `RouteTargetConfig::Wireless { static_addr }`.
#[derive(Debug, Clone)]
pub struct StaticWirelessEndpoint {
    pub slot: usize,
    pub device_id: u64,
    pub addr: SocketAddr,
    pub logical_ch: LogicalChannel,
    pub output_mode: RxOutputMode,
}

impl WaudioConfig {
    /// Load a `WaudioConfig` from either a dedicated YAML file or a shared
    /// Omniphony `config.yaml` containing a top-level `waudio:` section.
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read WAudio config '{}'", path.display()))?;
        if let Ok(env) = serde_yaml_ng::from_str::<SharedConfigEnvelope>(&raw)
            && let Some(cfg) = env.waudio
        {
            cfg.validate()?;
            return Ok(cfg);
        }
        let cfg: Self = serde_yaml_ng::from_str(&raw)
            .with_context(|| format!("failed to parse WAudio config '{}'", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.packet_ms == 0 || self.packet_ms > 20 {
            anyhow::bail!("waudio.packet_ms must be in 1..=20 (got {})", self.packet_ms);
        }
        if usize::from(self.fec_k) > waudio_proto::audio::MAX_FEC_K {
            anyhow::bail!(
                "waudio.fec_k must be <= {} (got {})",
                waudio_proto::audio::MAX_FEC_K,
                self.fec_k
            );
        }
        if usize::from(self.wired_channels) > MAX_WIRED_CHANNELS {
            anyhow::bail!(
                "waudio.wired_channels must be <= {} (got {})",
                MAX_WIRED_CHANNELS,
                self.wired_channels
            );
        }
        Ok(())
    }

    /// Build the initial [`RoutingSnapshot`] and extract any statically
    /// addressed wireless endpoints.
    pub fn build_initial_routing(
        &self,
        sample_rate_hz: u32,
    ) -> Result<(RoutingSnapshot, Vec<StaticWirelessEndpoint>)> {
        self.validate()?;
        let sr = sample_rate_hz as f64;
        let wireless_lead_ms = f64::from(self.wireless_jitter_ms) + f64::from(self.network_lead_ms);
        let wireless_lead_samples = (wireless_lead_ms * sr / 1000.0).round().max(0.0) as u32;
        let wired_align_ms = (wireless_lead_ms + f64::from(self.wired_align_offset_ms)).max(0.0);
        let wired_align_delay_samples = (wired_align_ms * sr / 1000.0).round() as u32;

        let mut wired_sources: [Option<WiredSlot>; MAX_WIRED_CHANNELS] = [None; MAX_WIRED_CHANNELS];
        let mut wireless_sources: [Option<WirelessSlot>; MAX_RX_NODES] = [None; MAX_RX_NODES];
        let mut static_endpoints = Vec::new();
        let mut next_wireless_slot = 0usize;

        for route in &self.routes {
            let logical = LogicalChannel::from_name(&route.logical)
                .ok_or_else(|| anyhow!("unknown logical channel '{}'", route.logical))?;
            match &route.target {
                RouteTargetConfig::Wired {
                    channel,
                    gain_db,
                    extra_delay_ms,
                    muted,
                } => {
                    let ch = usize::from(*channel);
                    if ch >= MAX_WIRED_CHANNELS {
                        anyhow::bail!(
                            "wired channel {ch} for {} exceeds MAX_WIRED_CHANNELS ({MAX_WIRED_CHANNELS})",
                            logical.name()
                        );
                    }
                    if wired_sources[ch].is_some() {
                        anyhow::bail!(
                            "wired DAC channel {ch} is assigned to more than one logical channel"
                        );
                    }
                    wired_sources[ch] = Some(WiredSlot {
                        logical_ch: logical as u8,
                        gain: db_to_linear(*gain_db),
                        extra_delay_samples: (extra_delay_ms.max(0.0) as f64 * sr / 1000.0).round()
                            as u32,
                        muted: *muted,
                    });
                }
                RouteTargetConfig::Wireless {
                    device_id,
                    mode,
                    static_addr,
                    gain_db,
                    muted,
                } => {
                    let dev_id = parse_device_id(device_id)?;
                    if next_wireless_slot >= MAX_RX_NODES {
                        anyhow::bail!(
                            "more than MAX_RX_NODES ({MAX_RX_NODES}) wireless routes configured"
                        );
                    }
                    if wireless_sources
                        .iter()
                        .flatten()
                        .any(|s| s.device_id == dev_id)
                    {
                        anyhow::bail!("duplicate wireless device_id 0x{dev_id:016x} in routes");
                    }
                    let slot = next_wireless_slot;
                    next_wireless_slot += 1;
                    let output_mode = RxOutputMode::from(*mode);
                    wireless_sources[slot] = Some(WirelessSlot {
                        logical_ch: logical as u8,
                        device_id: dev_id,
                        gain: db_to_linear(*gain_db),
                        muted: *muted,
                        output_mode,
                    });
                    if let Some(addr_str) = static_addr {
                        let addr: SocketAddr = addr_str.parse().with_context(|| {
                            format!("invalid static_addr '{addr_str}' for device 0x{dev_id:016x}")
                        })?;
                        static_endpoints.push(StaticWirelessEndpoint {
                            slot,
                            device_id: dev_id,
                            addr,
                            logical_ch: logical,
                            output_mode,
                        });
                    }
                }
            }
        }

        let snapshot = RoutingSnapshot {
            generation: 1,
            wired_sources,
            wireless_sources,
            wired_align_delay_samples,
            wireless_lead_samples,
            master_mute: false,
        };
        Ok((snapshot, static_endpoints))
    }

    /// Number of wired channels actually needed (takes max of configured
    /// `wired_channels` and the highest wired route index + 1).
    pub fn effective_wired_channels(&self) -> usize {
        let max_route = self
            .routes
            .iter()
            .filter_map(|r| match r.target {
                RouteTargetConfig::Wired { channel, .. } => Some(usize::from(channel) + 1),
                RouteTargetConfig::Wireless { .. } => None,
            })
            .max()
            .unwrap_or(0);
        usize::from(self.wired_channels).max(max_route)
    }

    pub fn packet_samples(&self, sample_rate_hz: u32) -> usize {
        ((u64::from(sample_rate_hz) * u64::from(self.packet_ms)) / 1000).max(1) as usize
    }
}

pub fn parse_device_id(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
            .with_context(|| format!("invalid hex device_id '{raw}'"))
    } else {
        s.parse::<u64>()
            .with_context(|| format!("invalid decimal device_id '{raw}'"))
    }
}

fn db_to_linear(db: f32) -> f32 {
    if db <= -120.0 {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}
