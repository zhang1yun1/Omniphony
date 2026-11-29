//! Audio data packets, XOR FEC packets, and stateful single-loss FEC encoder/decoder.

use crate::{
    COMMON_HEADER_LEN, CommonHeader, LogicalChannel, PacketType, ProtoError, SampleFormat,
};

/// Fixed byte length of [`AudioHeader`] (after the 16-byte common header).
pub const AUDIO_HEADER_LEN: usize = 24;
/// Total header length of an audio or FEC packet (`16 + 24 = 40` bytes).
pub const AUDIO_PACKET_HEADER_LEN: usize = COMMON_HEADER_LEN + AUDIO_HEADER_LEN;

/// Maximum FEC group size `K` supported by the fixed-slot decoder.
pub const MAX_FEC_K: usize = 16;

/// 24-byte audio packet extension header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub pts_samples: u64,
    pub seq: u32,
    pub sample_rate: u32,
    pub logical_ch: LogicalChannel,
    pub sample_fmt: SampleFormat,
    pub sample_count: u16,
    pub fec_group_id: u16,
    pub fec_index: u8,
    pub fec_k: u8,
}

impl AudioHeader {
    pub fn expected_payload_len(&self) -> usize {
        usize::from(self.sample_count) * self.sample_fmt.bytes_per_sample()
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.fec_k > 0
            && (usize::from(self.fec_k) > MAX_FEC_K || self.fec_index >= self.fec_k)
        {
            return Err(ProtoError::InvalidFecParams {
                index: self.fec_index,
                k: self.fec_k,
            });
        }
        Ok(())
    }

    fn encode(&self, dst: &mut [u8]) -> Result<(), ProtoError> {
        self.validate()?;
        if dst.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: dst.len(),
            });
        }
        dst[0..8].copy_from_slice(&self.pts_samples.to_le_bytes());
        dst[8..12].copy_from_slice(&self.seq.to_le_bytes());
        dst[12..16].copy_from_slice(&self.sample_rate.to_le_bytes());
        dst[16] = self.logical_ch as u8;
        dst[17] = self.sample_fmt as u8;
        dst[18..20].copy_from_slice(&self.sample_count.to_le_bytes());
        dst[20..22].copy_from_slice(&self.fec_group_id.to_le_bytes());
        dst[22] = self.fec_index;
        dst[23] = self.fec_k;
        Ok(())
    }

    fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: src.len(),
            });
        }
        let header = Self {
            pts_samples: u64::from_le_bytes(src[0..8].try_into().unwrap()),
            seq: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            sample_rate: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            logical_ch: LogicalChannel::from_u8(src[16])?,
            sample_fmt: SampleFormat::from_u8(src[17])?,
            sample_count: u16::from_le_bytes([src[18], src[19]]),
            fec_group_id: u16::from_le_bytes([src[20], src[21]]),
            fec_index: src[22],
            fec_k: src[23],
        };
        header.validate()?;
        Ok(header)
    }
}

/// Zero-copy view of a decoded [`PacketType::Audio`] datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketRef<'a> {
    pub common: CommonHeader,
    pub header: AudioHeader,
    pub payload: &'a [u8],
}

/// Encode a full audio UDP datagram (`CommonHeader + AudioHeader + payload`).
pub fn encode_audio_packet(
    session_id: u64,
    flags: u16,
    header: &AudioHeader,
    payload: &[u8],
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    let expected = header.expected_payload_len();
    if payload.len() != expected {
        return Err(ProtoError::PayloadLengthMismatch {
            declared: payload.len(),
            expected,
        });
    }
    let total = AUDIO_PACKET_HEADER_LEN + payload.len();
    if dst.len() < total {
        return Err(ProtoError::BufferTooShort {
            expected: total,
            actual: dst.len(),
        });
    }
    let common = CommonHeader {
        packet_type: PacketType::Audio,
        flags,
        payload_len: payload.len() as u16,
        session_id,
    };
    common.encode(&mut dst[..COMMON_HEADER_LEN])?;
    header.encode(&mut dst[COMMON_HEADER_LEN..AUDIO_PACKET_HEADER_LEN])?;
    dst[AUDIO_PACKET_HEADER_LEN..total].copy_from_slice(payload);
    Ok(total)
}

/// Decode an audio UDP datagram without allocating.
pub fn decode_audio_packet(src: &[u8]) -> Result<AudioPacketRef<'_>, ProtoError> {
    let common = CommonHeader::decode(src)?;
    if common.packet_type != PacketType::Audio {
        return Err(ProtoError::UnexpectedPacketType {
            expected: PacketType::Audio,
            actual: common.packet_type,
        });
    }
    if src.len() < AUDIO_PACKET_HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: AUDIO_PACKET_HEADER_LEN,
            actual: src.len(),
        });
    }
    let header = AudioHeader::decode(&src[COMMON_HEADER_LEN..AUDIO_PACKET_HEADER_LEN])?;
    let expected = header.expected_payload_len();
    let declared = usize::from(common.payload_len);
    if declared != expected {
        return Err(ProtoError::PayloadLengthMismatch { declared, expected });
    }
    let total = AUDIO_PACKET_HEADER_LEN + expected;
    if src.len() < total {
        return Err(ProtoError::BufferTooShort {
            expected: total,
            actual: src.len(),
        });
    }
    Ok(AudioPacketRef {
        common,
        header,
        payload: &src[AUDIO_PACKET_HEADER_LEN..total],
    })
}

/// 24-byte XOR FEC packet extension header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFecHeader {
    pub base_pts_samples: u64,
    pub base_seq: u32,
    pub sample_rate: u32,
    pub logical_ch: LogicalChannel,
    pub sample_fmt: SampleFormat,
    pub sample_count: u16,
    pub fec_group_id: u16,
    pub fec_k: u8,
}

impl AudioFecHeader {
    pub fn expected_payload_len(&self) -> usize {
        usize::from(self.sample_count) * self.sample_fmt.bytes_per_sample()
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.fec_k == 0 || usize::from(self.fec_k) > MAX_FEC_K {
            return Err(ProtoError::InvalidFecParams {
                index: 0,
                k: self.fec_k,
            });
        }
        Ok(())
    }

    fn encode(&self, dst: &mut [u8]) -> Result<(), ProtoError> {
        self.validate()?;
        if dst.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: dst.len(),
            });
        }
        dst[0..8].copy_from_slice(&self.base_pts_samples.to_le_bytes());
        dst[8..12].copy_from_slice(&self.base_seq.to_le_bytes());
        dst[12..16].copy_from_slice(&self.sample_rate.to_le_bytes());
        dst[16] = self.logical_ch as u8;
        dst[17] = self.sample_fmt as u8;
        dst[18..20].copy_from_slice(&self.sample_count.to_le_bytes());
        dst[20..22].copy_from_slice(&self.fec_group_id.to_le_bytes());
        dst[22] = self.fec_k;
        dst[23] = 0; // reserved
        Ok(())
    }

    fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: src.len(),
            });
        }
        let header = Self {
            base_pts_samples: u64::from_le_bytes(src[0..8].try_into().unwrap()),
            base_seq: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            sample_rate: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            logical_ch: LogicalChannel::from_u8(src[16])?,
            sample_fmt: SampleFormat::from_u8(src[17])?,
            sample_count: u16::from_le_bytes([src[18], src[19]]),
            fec_group_id: u16::from_le_bytes([src[20], src[21]]),
            fec_k: src[22],
        };
        header.validate()?;
        Ok(header)
    }
}

/// Zero-copy view of a decoded [`PacketType::AudioFec`] datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFecPacketRef<'a> {
    pub common: CommonHeader,
    pub header: AudioFecHeader,
    pub xor_payload: &'a [u8],
}

/// Encode a full XOR FEC UDP datagram (`CommonHeader + AudioFecHeader + xor_payload`).
pub fn encode_audio_fec_packet(
    session_id: u64,
    flags: u16,
    header: &AudioFecHeader,
    xor_payload: &[u8],
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    let expected = header.expected_payload_len();
    if xor_payload.len() != expected {
        return Err(ProtoError::PayloadLengthMismatch {
            declared: xor_payload.len(),
            expected,
        });
    }
    let total = AUDIO_PACKET_HEADER_LEN + xor_payload.len();
    if dst.len() < total {
        return Err(ProtoError::BufferTooShort {
            expected: total,
            actual: dst.len(),
        });
    }
    let common = CommonHeader {
        packet_type: PacketType::AudioFec,
        flags,
        payload_len: xor_payload.len() as u16,
        session_id,
    };
    common.encode(&mut dst[..COMMON_HEADER_LEN])?;
    header.encode(&mut dst[COMMON_HEADER_LEN..AUDIO_PACKET_HEADER_LEN])?;
    dst[AUDIO_PACKET_HEADER_LEN..total].copy_from_slice(xor_payload);
    Ok(total)
}

/// Decode an XOR FEC UDP datagram without allocating.
pub fn decode_audio_fec_packet(src: &[u8]) -> Result<AudioFecPacketRef<'_>, ProtoError> {
    let common = CommonHeader::decode(src)?;
    if common.packet_type != PacketType::AudioFec {
        return Err(ProtoError::UnexpectedPacketType {
            expected: PacketType::AudioFec,
            actual: common.packet_type,
        });
    }
    if src.len() < AUDIO_PACKET_HEADER_LEN {
        return Err(ProtoError::BufferTooShort {
            expected: AUDIO_PACKET_HEADER_LEN,
            actual: src.len(),
        });
    }
    let header = AudioFecHeader::decode(&src[COMMON_HEADER_LEN..AUDIO_PACKET_HEADER_LEN])?;
    let expected = header.expected_payload_len();
    let declared = usize::from(common.payload_len);
    if declared != expected {
        return Err(ProtoError::PayloadLengthMismatch { declared, expected });
    }
    let total = AUDIO_PACKET_HEADER_LEN + expected;
    if src.len() < total {
        return Err(ProtoError::BufferTooShort {
            expected: total,
            actual: src.len(),
        });
    }
    Ok(AudioFecPacketRef {
        common,
        header,
        xor_payload: &src[AUDIO_PACKET_HEADER_LEN..total],
    })
}

/// Incremental TX-side XOR FEC accumulator for one wireless channel stream.
///
/// Pre-allocates its parity buffer once; `push` performs no heap allocation.
#[derive(Debug, Clone)]
pub struct XorFecEncoder {
    fec_k: u8,
    group_id: u16,
    index: u8,
    base_pts: u64,
    base_seq: u32,
    sample_rate: u32,
    logical_ch: LogicalChannel,
    sample_fmt: SampleFormat,
    sample_count: u16,
    parity: Vec<u8>,
}

impl XorFecEncoder {
    pub fn new(fec_k: u8, max_payload_bytes: usize) -> Result<Self, ProtoError> {
        if fec_k == 0 || usize::from(fec_k) > MAX_FEC_K {
            return Err(ProtoError::InvalidFecParams { index: 0, k: fec_k });
        }
        Ok(Self {
            fec_k,
            group_id: 1, // 0 is reserved for "FEC disabled"
            index: 0,
            base_pts: 0,
            base_seq: 0,
            sample_rate: 48_000,
            logical_ch: LogicalChannel::FL,
            sample_fmt: SampleFormat::Pcm24LePacked,
            sample_count: 0,
            parity: vec![0u8; max_payload_bytes],
        })
    }

    pub fn reset(&mut self) {
        self.index = 0;
        self.parity.fill(0);
    }

    /// Returns the `(group_id, fec_index, fec_k)` tags to stamp onto the next
    /// outgoing audio packet before calling [`push`].
    pub fn next_tags(&self) -> (u16, u8, u8) {
        (self.group_id, self.index, self.fec_k)
    }

    /// Accumulate one outgoing audio packet. When the `K`-th packet of the group
    /// is pushed, returns `Some((AudioFecHeader, parity_slice))` ready to send.
    pub fn push(
        &mut self,
        header: &AudioHeader,
        payload: &[u8],
    ) -> Result<Option<(AudioFecHeader, &[u8])>, ProtoError> {
        if payload.len() > self.parity.len() {
            return Err(ProtoError::BufferTooShort {
                expected: payload.len(),
                actual: self.parity.len(),
            });
        }
        if self.index == 0 {
            self.base_pts = header.pts_samples;
            self.base_seq = header.seq;
            self.sample_rate = header.sample_rate;
            self.logical_ch = header.logical_ch;
            self.sample_fmt = header.sample_fmt;
            self.sample_count = header.sample_count;
            self.parity[..payload.len()].copy_from_slice(payload);
        } else {
            for (acc, &b) in self.parity[..payload.len()].iter_mut().zip(payload.iter()) {
                *acc ^= b;
            }
        }
        self.index += 1;
        if self.index == self.fec_k {
            let fec_header = AudioFecHeader {
                base_pts_samples: self.base_pts,
                base_seq: self.base_seq,
                sample_rate: self.sample_rate,
                logical_ch: self.logical_ch,
                sample_fmt: self.sample_fmt,
                sample_count: self.sample_count,
                fec_group_id: self.group_id,
                fec_k: self.fec_k,
            };
            self.index = 0;
            // Wrap skipping 0 (which means FEC disabled).
            self.group_id = self.group_id.wrapping_add(1);
            if self.group_id == 0 {
                self.group_id = 1;
            }
            Ok(Some((fec_header, &self.parity[..payload.len()])))
        } else {
            Ok(None)
        }
    }
}

/// Recovered audio packet returned by [`XorFecDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredAudioPacket {
    pub header: AudioHeader,
    pub payload: Vec<u8>,
}

/// Active state for one FEC group on the RX side.
#[derive(Debug, Clone)]
struct FecGroupState {
    group_id: u16,
    fec_k: u8,
    received_mask: u16,
    has_parity: bool,
    recovered: bool,
    payload_len: usize,
    base_pts: u64,
    base_seq: u32,
    sample_rate: u32,
    logical_ch: LogicalChannel,
    sample_fmt: SampleFormat,
    sample_count: u16,
    xor_accum: Vec<u8>,
}

impl FecGroupState {
    fn new(max_payload_bytes: usize) -> Self {
        Self {
            group_id: 0,
            fec_k: 0,
            received_mask: 0,
            has_parity: false,
            recovered: false,
            payload_len: 0,
            base_pts: 0,
            base_seq: 0,
            sample_rate: 48_000,
            logical_ch: LogicalChannel::FL,
            sample_fmt: SampleFormat::Pcm24LePacked,
            sample_count: 0,
            xor_accum: vec![0u8; max_payload_bytes],
        }
    }

    fn init_from_audio(&mut self, h: &AudioHeader, payload_len: usize) {
        self.group_id = h.fec_group_id;
        self.fec_k = h.fec_k;
        self.received_mask = 0;
        self.has_parity = false;
        self.recovered = false;
        self.payload_len = payload_len;
        let step = u64::from(h.sample_count);
        self.base_pts = h.pts_samples.saturating_sub(step * u64::from(h.fec_index));
        self.base_seq = h.seq.wrapping_sub(u32::from(h.fec_index));
        self.sample_rate = h.sample_rate;
        self.logical_ch = h.logical_ch;
        self.sample_fmt = h.sample_fmt;
        self.sample_count = h.sample_count;
        self.xor_accum[..payload_len].fill(0);
    }

    fn init_from_fec(&mut self, h: &AudioFecHeader, payload_len: usize) {
        self.group_id = h.fec_group_id;
        self.fec_k = h.fec_k;
        self.received_mask = 0;
        self.has_parity = false;
        self.recovered = false;
        self.payload_len = payload_len;
        self.base_pts = h.base_pts_samples;
        self.base_seq = h.base_seq;
        self.sample_rate = h.sample_rate;
        self.logical_ch = h.logical_ch;
        self.sample_fmt = h.sample_fmt;
        self.sample_count = h.sample_count;
        self.xor_accum[..payload_len].fill(0);
    }

    fn try_recover(&mut self) -> Option<RecoveredAudioPacket> {
        if self.recovered || !self.has_parity || self.fec_k == 0 {
            return None;
        }
        let full_mask: u16 = if usize::from(self.fec_k) == 16 {
            u16::MAX
        } else {
            (1u16 << self.fec_k) - 1
        };
        let missing = full_mask & !self.received_mask;
        // Single-loss recovery works iff exactly one bit is missing.
        if missing.count_ones() != 1 {
            return None;
        }
        let missing_idx = missing.trailing_zeros() as u8;
        self.recovered = true;
        self.received_mask |= missing;
        let header = AudioHeader {
            pts_samples: self.base_pts + u64::from(self.sample_count) * u64::from(missing_idx),
            seq: self.base_seq.wrapping_add(u32::from(missing_idx)),
            sample_rate: self.sample_rate,
            logical_ch: self.logical_ch,
            sample_fmt: self.sample_fmt,
            sample_count: self.sample_count,
            fec_group_id: self.group_id,
            fec_index: missing_idx,
            fec_k: self.fec_k,
        };
        Some(RecoveredAudioPacket {
            header,
            payload: self.xor_accum[..self.payload_len].to_vec(),
        })
    }
}

/// Sliding multi-group RX-side XOR FEC decoder (handles out-of-order packets
/// across neighbouring FEC groups).
#[derive(Debug, Clone)]
pub struct XorFecDecoder {
    slots: Vec<FecGroupState>,
    next_evict: usize,
    max_payload_bytes: usize,
}

impl XorFecDecoder {
    /// Create a decoder tracking `group_slots` concurrent FEC groups (e.g. `4`).
    pub fn new(group_slots: usize, max_payload_bytes: usize) -> Self {
        let count = group_slots.max(1);
        let slots = (0..count)
            .map(|_| FecGroupState::new(max_payload_bytes))
            .collect();
        Self {
            slots,
            next_evict: 0,
            max_payload_bytes,
        }
    }

    pub fn reset(&mut self) {
        for slot in &mut self.slots {
            slot.group_id = 0;
            slot.received_mask = 0;
            slot.has_parity = false;
            slot.recovered = false;
        }
    }

    fn find_or_alloc_slot(&mut self, group_id: u16) -> (usize, bool) {
        if let Some(pos) = self.slots.iter().position(|s| s.group_id == group_id) {
            return (pos, false);
        }
        if let Some(pos) = self.slots.iter().position(|s| s.group_id == 0) {
            return (pos, true);
        }
        let pos = self.next_evict;
        self.next_evict = (self.next_evict + 1) % self.slots.len();
        (pos, true)
    }

    /// Feed an incoming audio packet. If its group was only waiting on this
    /// packet (with parity already present), returns the recovered missing packet.
    pub fn on_audio(
        &mut self,
        header: &AudioHeader,
        payload: &[u8],
    ) -> Result<Option<RecoveredAudioPacket>, ProtoError> {
        if header.fec_group_id == 0 || header.fec_k == 0 {
            return Ok(None);
        }
        header.validate()?;
        if payload.len() > self.max_payload_bytes {
            return Err(ProtoError::BufferTooShort {
                expected: payload.len(),
                actual: self.max_payload_bytes,
            });
        }
        let (idx, is_new) = self.find_or_alloc_slot(header.fec_group_id);
        let slot = &mut self.slots[idx];
        if is_new {
            slot.init_from_audio(header, payload.len());
        } else if slot.payload_len != payload.len() || slot.fec_k != header.fec_k {
            return Err(ProtoError::PayloadLengthMismatch {
                declared: payload.len(),
                expected: slot.payload_len,
            });
        }
        let bit = 1u16 << header.fec_index;
        if (slot.received_mask & bit) != 0 {
            // Duplicate packet: ignore so we don't cancel out its XOR contribution.
            return Ok(None);
        }
        slot.received_mask |= bit;
        for (acc, &b) in slot.xor_accum[..payload.len()]
            .iter_mut()
            .zip(payload.iter())
        {
            *acc ^= b;
        }
        Ok(slot.try_recover())
    }

    /// Feed an incoming XOR FEC parity packet. If exactly one original packet
    /// in the group is missing, recovers and returns it immediately.
    pub fn on_fec(
        &mut self,
        header: &AudioFecHeader,
        xor_payload: &[u8],
    ) -> Result<Option<RecoveredAudioPacket>, ProtoError> {
        header.validate()?;
        if xor_payload.len() > self.max_payload_bytes {
            return Err(ProtoError::BufferTooShort {
                expected: xor_payload.len(),
                actual: self.max_payload_bytes,
            });
        }
        let (idx, is_new) = self.find_or_alloc_slot(header.fec_group_id);
        let slot = &mut self.slots[idx];
        if is_new {
            slot.init_from_fec(header, xor_payload.len());
        } else if slot.payload_len != xor_payload.len() || slot.fec_k != header.fec_k {
            return Err(ProtoError::PayloadLengthMismatch {
                declared: xor_payload.len(),
                expected: slot.payload_len,
            });
        }
        if slot.has_parity {
            return Ok(None);
        }
        slot.has_parity = true;
        for (acc, &b) in slot.xor_accum[..xor_payload.len()]
            .iter_mut()
            .zip(xor_payload.iter())
        {
            *acc ^= b;
        }
        Ok(slot.try_recover())
    }
}
