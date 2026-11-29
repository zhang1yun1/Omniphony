//! Clock synchronisation packets: [`ClockBeacon`], [`ClockPing`], and [`ClockPong`].

use crate::{COMMON_HEADER_LEN, CommonHeader, PacketType, ProtoError};

pub const CLOCK_BEACON_BODY_LEN: usize = 32;
pub const CLOCK_BEACON_PACKET_LEN: usize = COMMON_HEADER_LEN + CLOCK_BEACON_BODY_LEN;

pub const CLOCK_PING_BODY_LEN: usize = 16;
pub const CLOCK_PING_PACKET_LEN: usize = COMMON_HEADER_LEN + CLOCK_PING_BODY_LEN;

pub const CLOCK_PONG_BODY_LEN: usize = 40;
pub const CLOCK_PONG_PACKET_LEN: usize = COMMON_HEADER_LEN + CLOCK_PONG_BODY_LEN;

/// Periodic TX master-clock beacon (`packet_type = 3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockBeacon {
    pub beacon_seq: u32,
    pub sample_rate: u32,
    /// TX audio master clock absolute sample position at snapshot instant.
    pub master_sample_pos: u64,
    /// TX `CLOCK_MONOTONIC` timestamp (nanoseconds) at snapshot instant.
    pub tx_mono_ns: u64,
    /// Optional Wi-Fi hardware TSF (microseconds); `0` when unavailable.
    pub wifi_tsf_us: u64,
}

impl ClockBeacon {
    pub fn encode(
        &self,
        session_id: u64,
        flags: u16,
        dst: &mut [u8],
    ) -> Result<usize, ProtoError> {
        if dst.len() < CLOCK_BEACON_PACKET_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: CLOCK_BEACON_PACKET_LEN,
                actual: dst.len(),
            });
        }
        let common = CommonHeader {
            packet_type: PacketType::ClockBeacon,
            flags,
            payload_len: CLOCK_BEACON_BODY_LEN as u16,
            session_id,
        };
        common.encode(&mut dst[..COMMON_HEADER_LEN])?;
        let b = &mut dst[COMMON_HEADER_LEN..CLOCK_BEACON_PACKET_LEN];
        b[0..4].copy_from_slice(&self.beacon_seq.to_le_bytes());
        b[4..8].copy_from_slice(&self.sample_rate.to_le_bytes());
        b[8..16].copy_from_slice(&self.master_sample_pos.to_le_bytes());
        b[16..24].copy_from_slice(&self.tx_mono_ns.to_le_bytes());
        b[24..32].copy_from_slice(&self.wifi_tsf_us.to_le_bytes());
        Ok(CLOCK_BEACON_PACKET_LEN)
    }

    pub fn decode(src: &[u8]) -> Result<(CommonHeader, Self), ProtoError> {
        let common = CommonHeader::decode(src)?;
        if common.packet_type != PacketType::ClockBeacon {
            return Err(ProtoError::UnexpectedPacketType {
                expected: PacketType::ClockBeacon,
                actual: common.packet_type,
            });
        }
        if usize::from(common.payload_len) != CLOCK_BEACON_BODY_LEN {
            return Err(ProtoError::PayloadLengthMismatch {
                declared: usize::from(common.payload_len),
                expected: CLOCK_BEACON_BODY_LEN,
            });
        }
        if src.len() < CLOCK_BEACON_PACKET_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: CLOCK_BEACON_PACKET_LEN,
                actual: src.len(),
            });
        }
        let b = &src[COMMON_HEADER_LEN..CLOCK_BEACON_PACKET_LEN];
        let beacon = Self {
            beacon_seq: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            sample_rate: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            master_sample_pos: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            tx_mono_ns: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            wifi_tsf_us: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        };
        Ok((common, beacon))
    }
}

/// RX → TX two-way clock probe (`packet_type = 4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPing {
    pub ping_seq: u32,
    /// RX local monotonic timestamp `t1` (nanoseconds) when sending the ping.
    pub rx_tx_time_ns: u64,
}

impl ClockPing {
    pub fn encode(
        &self,
        session_id: u64,
        flags: u16,
        dst: &mut [u8],
    ) -> Result<usize, ProtoError> {
        if dst.len() < CLOCK_PING_PACKET_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: CLOCK_PING_PACKET_LEN,
                actual: dst.len(),
            });
        }
        let common = CommonHeader {
            packet_type: PacketType::ClockPing,
            flags,
            payload_len: CLOCK_PING_BODY_LEN as u16,
            session_id,
        };
        common.encode(&mut dst[..COMMON_HEADER_LEN])?;
        let b = &mut dst[COMMON_HEADER_LEN..CLOCK_PING_PACKET_LEN];
        b[0..4].copy_from_slice(&self.ping_seq.to_le_bytes());
        b[4..8].fill(0); // reserved
        b[8..16].copy_from_slice(&self.rx_tx_time_ns.to_le_bytes());
        Ok(CLOCK_PING_PACKET_LEN)
    }

    pub fn decode(src: &[u8]) -> Result<(CommonHeader, Self), ProtoError> {
        let common = CommonHeader::decode(src)?;
        if common.packet_type != PacketType::ClockPing {
            return Err(ProtoError::UnexpectedPacketType {
                expected: PacketType::ClockPing,
                actual: common.packet_type,
            });
        }
        if usize::from(common.payload_len) != CLOCK_PING_BODY_LEN {
            return Err(ProtoError::PayloadLengthMismatch {
                declared: usize::from(common.payload_len),
                expected: CLOCK_PING_BODY_LEN,
            });
        }
        if src.len() < CLOCK_PING_PACKET_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: CLOCK_PING_PACKET_LEN,
                actual: src.len(),
            });
        }
        let b = &src[COMMON_HEADER_LEN..CLOCK_PING_PACKET_LEN];
        let ping = Self {
            ping_seq: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            rx_tx_time_ns: u64::from_le_bytes(b[8..16].try_into().unwrap()),
        };
        Ok((common, ping))
    }
}

/// TX → RX two-way clock probe reply (`packet_type = 5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPong {
    pub ping_seq: u32,
    pub sample_rate: u32,
    /// Echoed RX send time `t1` (ns).
    pub rx_tx_time_ns: u64,
    /// TX receive time `t2` (ns).
    pub tx_rx_time_ns: u64,
    /// TX reply send time `t3` (ns).
    pub tx_tx_time_ns: u64,
    /// TX master audio sample position extrapolated to `t2`.
    pub tx_master_sample_pos_at_t2: u64,
}

impl ClockPong {
    pub fn encode(
        &self,
        session_id: u64,
        flags: u16,
        dst: &mut [u8],
    ) -> Result<usize, ProtoError> {
        if dst.len() < CLOCK_PONG_PACKET_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: CLOCK_PONG_PACKET_LEN,
                actual: dst.len(),
            });
        }
        let common = CommonHeader {
            packet_type: PacketType::ClockPong,
            flags,
            payload_len: CLOCK_PONG_BODY_LEN as u16,
            session_id,
        };
        common.encode(&mut dst[..COMMON_HEADER_LEN])?;
        let b = &mut dst[COMMON_HEADER_LEN..CLOCK_PONG_PACKET_LEN];
        b[0..4].copy_from_slice(&self.ping_seq.to_le_bytes());
        b[4..8].copy_from_slice(&self.sample_rate.to_le_bytes());
        b[8..16].copy_from_slice(&self.rx_tx_time_ns.to_le_bytes());
        b[16..24].copy_from_slice(&self.tx_rx_time_ns.to_le_bytes());
        b[24..32].copy_from_slice(&self.tx_tx_time_ns.to_le_bytes());
        b[32..40].copy_from_slice(&self.tx_master_sample_pos_at_t2.to_le_bytes());
        Ok(CLOCK_PONG_PACKET_LEN)
    }

    pub fn decode(src: &[u8]) -> Result<(CommonHeader, Self), ProtoError> {
        let common = CommonHeader::decode(src)?;
        if common.packet_type != PacketType::ClockPong {
            return Err(ProtoError::UnexpectedPacketType {
                expected: PacketType::ClockPong,
                actual: common.packet_type,
            });
        }
        if usize::from(common.payload_len) != CLOCK_PONG_BODY_LEN {
            return Err(ProtoError::PayloadLengthMismatch {
                declared: usize::from(common.payload_len),
                expected: CLOCK_PONG_BODY_LEN,
            });
        }
        if src.len() < CLOCK_PONG_PACKET_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: CLOCK_PONG_PACKET_LEN,
                actual: src.len(),
            });
        }
        let b = &src[COMMON_HEADER_LEN..CLOCK_PONG_PACKET_LEN];
        let pong = Self {
            ping_seq: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            sample_rate: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            rx_tx_time_ns: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            tx_rx_time_ns: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            tx_tx_time_ns: u64::from_le_bytes(b[24..32].try_into().unwrap()),
            tx_master_sample_pos_at_t2: u64::from_le_bytes(b[32..40].try_into().unwrap()),
        };
        Ok((common, pong))
    }
}
