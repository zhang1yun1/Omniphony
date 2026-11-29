//! Control and telemetry packets (`packet_type = 6`).

use crate::{
    COMMON_HEADER_LEN, CommonHeader, LogicalChannel, PacketType, ProtoError, RxOutputMode,
};

/// Fixed 12-byte control sub-header (`cmd: u8, reserved: [u8; 3], device_id: u64`).
pub const CONTROL_SUBHEADER_LEN: usize = 12;

const CMD_REGISTER: u8 = 1;
const CMD_ASSIGN_CHANNEL: u8 = 2;
const CMD_READY: u8 = 3;
const CMD_MUTE_CONTROL: u8 = 4;
const CMD_TELEMETRY: u8 = 5;

const REGISTER_BODY_LEN: usize = 16;
const ASSIGN_BODY_LEN: usize = 12;
const READY_BODY_LEN: usize = 8;
const MUTE_BODY_LEN: usize = 12;
const TELEMETRY_BODY_LEN: usize = 20;

/// Control / telemetry command variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlCommand {
    /// RX → TX node registration and capabilities.
    Register {
        fw_ver: u32,
        caps_flags: u32,
        max_rate: u32,
        supported_modes: u8,
        audio_udp_port: u16,
    },
    /// TX → RX channel role and output mode assignment.
    AssignChannel {
        logical_ch: LogicalChannel,
        output_mode: RxOutputMode,
        target_jitter_ms: u16,
        enable_at_pts: u64,
    },
    /// RX → TX acknowledgement once hardware path & buffer are ready.
    Ready {
        assigned_ch: LogicalChannel,
        buffered_samples: u32,
    },
    /// TX → RX timed mute/unmute command.
    MuteControl {
        mute: bool,
        at_pts: u64,
    },
    /// RX → TX periodic health, buffer, and clock tracking telemetry.
    Telemetry {
        seq_lost: u32,
        fec_recovered: u32,
        jitter_us: u16,
        buf_level_samples: u16,
        phase_err_us: i16,
        drift_ppm_x10: i16,
        temp_c: i8,
        amp_fault: u8,
    },
}

impl ControlCommand {
    const fn cmd_id(&self) -> u8 {
        match self {
            Self::Register { .. } => CMD_REGISTER,
            Self::AssignChannel { .. } => CMD_ASSIGN_CHANNEL,
            Self::Ready { .. } => CMD_READY,
            Self::MuteControl { .. } => CMD_MUTE_CONTROL,
            Self::Telemetry { .. } => CMD_TELEMETRY,
        }
    }

    const fn body_len(&self) -> usize {
        match self {
            Self::Register { .. } => REGISTER_BODY_LEN,
            Self::AssignChannel { .. } => ASSIGN_BODY_LEN,
            Self::Ready { .. } => READY_BODY_LEN,
            Self::MuteControl { .. } => MUTE_BODY_LEN,
            Self::Telemetry { .. } => TELEMETRY_BODY_LEN,
        }
    }
}

/// Complete control packet bound to a stable RX `device_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlPacket {
    pub device_id: u64,
    pub command: ControlCommand,
}

impl ControlPacket {
    pub fn encoded_len(&self) -> usize {
        COMMON_HEADER_LEN + CONTROL_SUBHEADER_LEN + self.command.body_len()
    }

    pub fn encode(
        &self,
        session_id: u64,
        flags: u16,
        dst: &mut [u8],
    ) -> Result<usize, ProtoError> {
        let body_len = self.command.body_len();
        let payload_len = CONTROL_SUBHEADER_LEN + body_len;
        let total = COMMON_HEADER_LEN + payload_len;
        if dst.len() < total {
            return Err(ProtoError::BufferTooShort {
                expected: total,
                actual: dst.len(),
            });
        }
        let common = CommonHeader {
            packet_type: PacketType::Control,
            flags,
            payload_len: payload_len as u16,
            session_id,
        };
        common.encode(&mut dst[..COMMON_HEADER_LEN])?;

        let sub = &mut dst[COMMON_HEADER_LEN..COMMON_HEADER_LEN + CONTROL_SUBHEADER_LEN];
        sub[0] = self.command.cmd_id();
        sub[1..4].fill(0);
        sub[4..12].copy_from_slice(&self.device_id.to_le_bytes());

        let b = &mut dst[COMMON_HEADER_LEN + CONTROL_SUBHEADER_LEN..total];
        match self.command {
            ControlCommand::Register {
                fw_ver,
                caps_flags,
                max_rate,
                supported_modes,
                audio_udp_port,
            } => {
                b[0..4].copy_from_slice(&fw_ver.to_le_bytes());
                b[4..8].copy_from_slice(&caps_flags.to_le_bytes());
                b[8..12].copy_from_slice(&max_rate.to_le_bytes());
                b[12] = supported_modes;
                b[13] = 0;
                b[14..16].copy_from_slice(&audio_udp_port.to_le_bytes());
            }
            ControlCommand::AssignChannel {
                logical_ch,
                output_mode,
                target_jitter_ms,
                enable_at_pts,
            } => {
                b[0] = logical_ch as u8;
                b[1] = output_mode as u8;
                b[2..4].copy_from_slice(&target_jitter_ms.to_le_bytes());
                b[4..12].copy_from_slice(&enable_at_pts.to_le_bytes());
            }
            ControlCommand::Ready {
                assigned_ch,
                buffered_samples,
            } => {
                b[0] = assigned_ch as u8;
                b[1..4].fill(0);
                b[4..8].copy_from_slice(&buffered_samples.to_le_bytes());
            }
            ControlCommand::MuteControl { mute, at_pts } => {
                b[0] = u8::from(mute);
                b[1..4].fill(0);
                b[4..12].copy_from_slice(&at_pts.to_le_bytes());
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
                b[0..4].copy_from_slice(&seq_lost.to_le_bytes());
                b[4..8].copy_from_slice(&fec_recovered.to_le_bytes());
                b[8..10].copy_from_slice(&jitter_us.to_le_bytes());
                b[10..12].copy_from_slice(&buf_level_samples.to_le_bytes());
                b[12..14].copy_from_slice(&phase_err_us.to_le_bytes());
                b[14..16].copy_from_slice(&drift_ppm_x10.to_le_bytes());
                b[16] = temp_c as u8;
                b[17] = amp_fault;
                b[18..20].fill(0);
            }
        }
        Ok(total)
    }

    pub fn decode(src: &[u8]) -> Result<(CommonHeader, Self), ProtoError> {
        let common = CommonHeader::decode(src)?;
        if common.packet_type != PacketType::Control {
            return Err(ProtoError::UnexpectedPacketType {
                expected: PacketType::Control,
                actual: common.packet_type,
            });
        }
        let declared = usize::from(common.payload_len);
        if declared < CONTROL_SUBHEADER_LEN {
            return Err(ProtoError::PayloadLengthMismatch {
                declared,
                expected: CONTROL_SUBHEADER_LEN,
            });
        }
        let total = COMMON_HEADER_LEN + declared;
        if src.len() < total {
            return Err(ProtoError::BufferTooShort {
                expected: total,
                actual: src.len(),
            });
        }
        let sub = &src[COMMON_HEADER_LEN..COMMON_HEADER_LEN + CONTROL_SUBHEADER_LEN];
        let cmd = sub[0];
        let device_id = u64::from_le_bytes(sub[4..12].try_into().unwrap());
        let b = &src[COMMON_HEADER_LEN + CONTROL_SUBHEADER_LEN..total];

        let expected_body = match cmd {
            CMD_REGISTER => REGISTER_BODY_LEN,
            CMD_ASSIGN_CHANNEL => ASSIGN_BODY_LEN,
            CMD_READY => READY_BODY_LEN,
            CMD_MUTE_CONTROL => MUTE_BODY_LEN,
            CMD_TELEMETRY => TELEMETRY_BODY_LEN,
            _ => return Err(ProtoError::InvalidControlCommand(cmd)),
        };
        if b.len() != expected_body {
            return Err(ProtoError::PayloadLengthMismatch {
                declared,
                expected: CONTROL_SUBHEADER_LEN + expected_body,
            });
        }

        let command = match cmd {
            CMD_REGISTER => ControlCommand::Register {
                fw_ver: u32::from_le_bytes(b[0..4].try_into().unwrap()),
                caps_flags: u32::from_le_bytes(b[4..8].try_into().unwrap()),
                max_rate: u32::from_le_bytes(b[8..12].try_into().unwrap()),
                supported_modes: b[12],
                audio_udp_port: u16::from_le_bytes([b[14], b[15]]),
            },
            CMD_ASSIGN_CHANNEL => ControlCommand::AssignChannel {
                logical_ch: LogicalChannel::from_u8(b[0])?,
                output_mode: RxOutputMode::from_u8(b[1])?,
                target_jitter_ms: u16::from_le_bytes([b[2], b[3]]),
                enable_at_pts: u64::from_le_bytes(b[4..12].try_into().unwrap()),
            },
            CMD_READY => ControlCommand::Ready {
                assigned_ch: LogicalChannel::from_u8(b[0])?,
                buffered_samples: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            },
            CMD_MUTE_CONTROL => ControlCommand::MuteControl {
                mute: b[0] != 0,
                at_pts: u64::from_le_bytes(b[4..12].try_into().unwrap()),
            },
            CMD_TELEMETRY => ControlCommand::Telemetry {
                seq_lost: u32::from_le_bytes(b[0..4].try_into().unwrap()),
                fec_recovered: u32::from_le_bytes(b[4..8].try_into().unwrap()),
                jitter_us: u16::from_le_bytes([b[8], b[9]]),
                buf_level_samples: u16::from_le_bytes([b[10], b[11]]),
                phase_err_us: i16::from_le_bytes([b[12], b[13]]),
                drift_ppm_x10: i16::from_le_bytes([b[14], b[15]]),
                temp_c: b[16] as i8,
                amp_fault: b[17],
            },
            _ => unreachable!(),
        };

        Ok((common, Self { device_id, command }))
    }
}
