//! WAudio binary wire protocol (`waudio_proto`).
//!
//! All multi-byte integers are encoded in **little-endian** byte order with
//! fixed-size headers so both the Linux TX host and embedded RX firmware can
//! parse packets with zero heap allocation.

pub mod audio;
pub mod control;
pub mod sync;

use core::fmt;

/// Packet magic: ASCII `"WA"` (`0x5741`) encoded little-endian.
pub const MAGIC: u16 = 0x5741;
/// Current wire protocol version.
pub const PROTOCOL_VERSION: u8 = 1;

/// Default UDP ports.
pub const DEFAULT_AUDIO_PORT: u16 = 51_000;
pub const DEFAULT_CLOCK_PORT: u16 = 51_001;
pub const DEFAULT_CONTROL_PORT: u16 = 51_002;

/// Fixed byte length of [`CommonHeader`].
pub const COMMON_HEADER_LEN: usize = 16;

/// Total logical channels supported by WAudio (7.1.4).
pub const LOGICAL_CHANNELS: usize = 12;

/// Bit flags carried in [`CommonHeader::flags`].
pub mod flags {
    /// Target audio output should be muted.
    pub const MUTE: u16 = 1 << 0;
    /// Stream discontinuity / reset (flush jitter buffer and re-lock PTS).
    pub const STREAM_RESET: u16 = 1 << 1;
    /// Routing configuration changed.
    pub const ROUTE_CHANGE: u16 = 1 << 2;
    /// Enable / unmute precisely at the packet's `pts_samples` (or control `at_pts`).
    pub const KEY_PTS_ENABLE: u16 = 1 << 3;
}

/// Wire protocol parse/encode error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    BufferTooShort { expected: usize, actual: usize },
    InvalidMagic(u16),
    UnsupportedVersion(u8),
    InvalidPacketType(u8),
    UnexpectedPacketType { expected: PacketType, actual: PacketType },
    InvalidChannel(u8),
    InvalidSampleFormat(u8),
    InvalidOutputMode(u8),
    InvalidControlCommand(u8),
    PayloadLengthMismatch { declared: usize, expected: usize },
    InvalidFecParams { index: u8, k: u8 },
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BufferTooShort { expected, actual } => {
                write!(f, "buffer too short: need {expected} bytes, got {actual}")
            }
            Self::InvalidMagic(m) => write!(f, "invalid WAudio magic: 0x{m:04x}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported WAudio version: {v}"),
            Self::InvalidPacketType(t) => write!(f, "invalid packet type: {t}"),
            Self::UnexpectedPacketType { expected, actual } => {
                write!(f, "unexpected packet type: expected {expected:?}, got {actual:?}")
            }
            Self::InvalidChannel(c) => write!(f, "invalid logical channel id: {c}"),
            Self::InvalidSampleFormat(s) => write!(f, "invalid sample format: {s}"),
            Self::InvalidOutputMode(m) => write!(f, "invalid RX output mode: {m}"),
            Self::InvalidControlCommand(c) => write!(f, "invalid control command: {c}"),
            Self::PayloadLengthMismatch { declared, expected } => {
                write!(
                    f,
                    "payload length mismatch: header declares {declared} bytes, expected {expected}"
                )
            }
            Self::InvalidFecParams { index, k } => {
                write!(f, "invalid FEC parameters: index={index}, k={k}")
            }
        }
    }
}

impl std::error::Error for ProtoError {}

/// Fixed 12 logical channels for 7.1.4, matching `layouts/7.1.4.yaml` order.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogicalChannel {
    FL = 0,
    FR = 1,
    C = 2,
    LFE = 3,
    BL = 4,
    BR = 5,
    SL = 6,
    SR = 7,
    TFL = 8,
    TFR = 9,
    TBL = 10,
    TBR = 11,
}

impl LogicalChannel {
    pub const ALL: [Self; LOGICAL_CHANNELS] = [
        Self::FL,
        Self::FR,
        Self::C,
        Self::LFE,
        Self::BL,
        Self::BR,
        Self::SL,
        Self::SR,
        Self::TFL,
        Self::TFR,
        Self::TBL,
        Self::TBR,
    ];

    pub const fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            0 => Ok(Self::FL),
            1 => Ok(Self::FR),
            2 => Ok(Self::C),
            3 => Ok(Self::LFE),
            4 => Ok(Self::BL),
            5 => Ok(Self::BR),
            6 => Ok(Self::SL),
            7 => Ok(Self::SR),
            8 => Ok(Self::TFL),
            9 => Ok(Self::TFR),
            10 => Ok(Self::TBL),
            11 => Ok(Self::TBR),
            _ => Err(ProtoError::InvalidChannel(v)),
        }
    }

    pub const fn as_usize(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::FL => "FL",
            Self::FR => "FR",
            Self::C => "C",
            Self::LFE => "LFE",
            Self::BL => "BL",
            Self::BR => "BR",
            Self::SL => "SL",
            Self::SR => "SR",
            Self::TFL => "TFL",
            Self::TFR => "TFR",
            Self::TBL => "TBL",
            Self::TBR => "TBR",
        }
    }

    /// Parse a channel name (case-insensitive, accepts `SBL`/`SBR`/`FC` aliases).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "FL" => Some(Self::FL),
            "FR" => Some(Self::FR),
            "C" | "FC" => Some(Self::C),
            "LFE" | "SUB" => Some(Self::LFE),
            "BL" | "SBL" | "RL" => Some(Self::BL),
            "BR" | "SBR" | "RR" => Some(Self::BR),
            "SL" => Some(Self::SL),
            "SR" => Some(Self::SR),
            "TFL" => Some(Self::TFL),
            "TFR" => Some(Self::TFR),
            "TBL" => Some(Self::TBL),
            "TBR" => Some(Self::TBR),
            _ => None,
        }
    }
}

/// RX analog/power output mode (mutually exclusive on hardware).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RxOutputMode {
    Line = 0,
    Power = 1,
}

impl RxOutputMode {
    pub const fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            0 => Ok(Self::Line),
            1 => Ok(Self::Power),
            _ => Err(ProtoError::InvalidOutputMode(v)),
        }
    }
}

/// Wire PCM sample encoding.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// Packed signed 24-bit little-endian integer (3 bytes per sample).
    Pcm24LePacked = 1,
    /// Signed 32-bit little-endian integer (4 bytes per sample).
    Pcm32Le = 2,
    /// IEEE-754 32-bit float little-endian (4 bytes per sample).
    F32Le = 3,
}

impl SampleFormat {
    pub const fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::Pcm24LePacked),
            2 => Ok(Self::Pcm32Le),
            3 => Ok(Self::F32Le),
            _ => Err(ProtoError::InvalidSampleFormat(v)),
        }
    }

    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Pcm24LePacked => 3,
            Self::Pcm32Le | Self::F32Le => 4,
        }
    }
}

/// Top-level wire packet discriminator.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PacketType {
    Audio = 1,
    AudioFec = 2,
    ClockBeacon = 3,
    ClockPing = 4,
    ClockPong = 5,
    Control = 6,
}

impl PacketType {
    pub const fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::Audio),
            2 => Ok(Self::AudioFec),
            3 => Ok(Self::ClockBeacon),
            4 => Ok(Self::ClockPing),
            5 => Ok(Self::ClockPong),
            6 => Ok(Self::Control),
            _ => Err(ProtoError::InvalidPacketType(v)),
        }
    }
}

/// 16-byte common header shared by all WAudio UDP packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonHeader {
    pub packet_type: PacketType,
    pub flags: u16,
    pub payload_len: u16,
    pub session_id: u64,
}

impl CommonHeader {
    pub fn encode(&self, dst: &mut [u8]) -> Result<usize, ProtoError> {
        if dst.len() < COMMON_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: COMMON_HEADER_LEN,
                actual: dst.len(),
            });
        }
        dst[0..2].copy_from_slice(&MAGIC.to_le_bytes());
        dst[2] = PROTOCOL_VERSION;
        dst[3] = self.packet_type as u8;
        dst[4..6].copy_from_slice(&self.flags.to_le_bytes());
        dst[6..8].copy_from_slice(&self.payload_len.to_le_bytes());
        dst[8..16].copy_from_slice(&self.session_id.to_le_bytes());
        Ok(COMMON_HEADER_LEN)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < COMMON_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: COMMON_HEADER_LEN,
                actual: src.len(),
            });
        }
        let magic = u16::from_le_bytes([src[0], src[1]]);
        if magic != MAGIC {
            return Err(ProtoError::InvalidMagic(magic));
        }
        let version = src[2];
        if version != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(version));
        }
        let packet_type = PacketType::from_u8(src[3])?;
        let flags = u16::from_le_bytes([src[4], src[5]]);
        let payload_len = u16::from_le_bytes([src[6], src[7]]);
        let session_id = u64::from_le_bytes(src[8..16].try_into().unwrap());
        Ok(Self {
            packet_type,
            flags,
            payload_len,
            session_id,
        })
    }
}

/// Scale factor for symmetric 24-bit signed PCM (`2^23 - 1`).
const PCM24_MAX: f32 = 8_388_607.0;
const PCM32_MAX: f64 = 2_147_483_647.0;

/// Encode normalised `f32` samples (`[-1.0, 1.0]`) into the chosen wire PCM format.
pub fn encode_samples(
    samples: &[f32],
    fmt: SampleFormat,
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    let needed = samples.len() * fmt.bytes_per_sample();
    if dst.len() < needed {
        return Err(ProtoError::BufferTooShort {
            expected: needed,
            actual: dst.len(),
        });
    }
    match fmt {
        SampleFormat::Pcm24LePacked => {
            for (i, &s) in samples.iter().enumerate() {
                let clamped = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let q = (clamped * PCM24_MAX).round() as i32;
                let bytes = q.to_le_bytes();
                let off = i * 3;
                dst[off] = bytes[0];
                dst[off + 1] = bytes[1];
                dst[off + 2] = bytes[2];
            }
        }
        SampleFormat::Pcm32Le => {
            for (i, &s) in samples.iter().enumerate() {
                let clamped = if s.is_finite() {
                    (s as f64).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let q = (clamped * PCM32_MAX).round() as i32;
                dst[i * 4..i * 4 + 4].copy_from_slice(&q.to_le_bytes());
            }
        }
        SampleFormat::F32Le => {
            for (i, &s) in samples.iter().enumerate() {
                let v = if s.is_finite() { s } else { 0.0 };
                dst[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
    Ok(needed)
}

/// Decode wire PCM bytes into normalised `f32` samples.
pub fn decode_samples(
    src: &[u8],
    fmt: SampleFormat,
    dst: &mut [f32],
) -> Result<usize, ProtoError> {
    let bps = fmt.bytes_per_sample();
    let count = src.len() / bps;
    if src.len() != count * bps {
        return Err(ProtoError::PayloadLengthMismatch {
            declared: src.len(),
            expected: count * bps,
        });
    }
    if dst.len() < count {
        return Err(ProtoError::BufferTooShort {
            expected: count,
            actual: dst.len(),
        });
    }
    match fmt {
        SampleFormat::Pcm24LePacked => {
            for (i, out) in dst[..count].iter_mut().enumerate() {
                let off = i * 3;
                // Sign-extend 24-bit little-endian into i32.
                let sign = if (src[off + 2] & 0x80) != 0 { 0xFF } else { 0x00 };
                let q = i32::from_le_bytes([src[off], src[off + 1], src[off + 2], sign]);
                *out = (q as f32) / PCM24_MAX;
            }
        }
        SampleFormat::Pcm32Le => {
            for (i, out) in dst[..count].iter_mut().enumerate() {
                let q = i32::from_le_bytes(src[i * 4..i * 4 + 4].try_into().unwrap());
                *out = ((q as f64) / PCM32_MAX) as f32;
            }
        }
        SampleFormat::F32Le => {
            for (i, out) in dst[..count].iter_mut().enumerate() {
                *out = f32::from_le_bytes(src[i * 4..i * 4 + 4].try_into().unwrap());
            }
        }
    }
    Ok(count)
}
