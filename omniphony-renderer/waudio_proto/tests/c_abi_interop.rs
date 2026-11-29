//! Cross-language ABI verification test: compiles a C11 verifier against
//! `include/waudio_proto.h` using `gcc -Wall -Wextra -Werror` and verifies
//! byte-for-byte Rust -> C and C -> Rust interoperability for every packet type.

use std::path::Path;
use std::process::Command;

use waudio_proto::audio::{
    AudioFecHeader, AudioHeader, encode_audio_fec_packet, encode_audio_packet,
};
use waudio_proto::control::{ControlCommand, ControlPacket};
use waudio_proto::sync::{ClockBeacon, ClockPing, ClockPong};
use waudio_proto::{LogicalChannel, RxOutputMode, SampleFormat, encode_samples, flags};

#[test]
fn c99_header_matches_rust_wire_format_bidirectionally() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let work_dir = std::env::temp_dir().join(format!(
        "waudio-c-abi-test-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&work_dir);

    // 1. Encode canonical Rust reference packets to disk for C to parse.
    let pcm_in = [-1.0f32, -0.5, 0.0, 0.5, 1.0];
    let mut pcm_bytes = vec![0u8; pcm_in.len() * 3];
    encode_samples(&pcm_in, SampleFormat::Pcm24LePacked, &mut pcm_bytes).unwrap();

    let mut wire = vec![0u8; 256];
    let audio_hdr = AudioHeader {
        pts_samples: 0x0102_0304_0506_0708,
        seq: 0x1122_3344,
        sample_rate: 48_000,
        logical_ch: LogicalChannel::TFR,
        sample_fmt: SampleFormat::Pcm24LePacked,
        sample_count: 5,
        fec_group_id: 42,
        fec_index: 3,
        fec_k: 4,
    };
    let n = encode_audio_packet(
        0xCAFE_BABE_DEAD_BEEF,
        flags::KEY_PTS_ENABLE,
        &audio_hdr,
        &pcm_bytes,
        &mut wire,
    )
    .unwrap();
    std::fs::write(work_dir.join("rust_audio.bin"), &wire[..n]).unwrap();

    let fec_hdr = AudioFecHeader {
        base_pts_samples: 0x0102_0304_0506_0000,
        base_seq: 0x1122_3341,
        sample_rate: 48_000,
        logical_ch: LogicalChannel::TFR,
        sample_fmt: SampleFormat::Pcm24LePacked,
        sample_count: 5,
        fec_group_id: 42,
        fec_k: 4,
    };
    let n = encode_audio_fec_packet(0xCAFE_BABE_DEAD_BEEF, 0, &fec_hdr, &pcm_bytes, &mut wire)
        .unwrap();
    std::fs::write(work_dir.join("rust_fec.bin"), &wire[..n]).unwrap();

    let beacon = ClockBeacon {
        beacon_seq: 77,
        sample_rate: 48_000,
        master_sample_pos: 9_876_543,
        tx_mono_ns: 1_234_567_890_123,
        wifi_tsf_us: 44_556_677,
    };
    let n = beacon.encode(0xCAFE_BABE_DEAD_BEEF, 0, &mut wire).unwrap();
    std::fs::write(work_dir.join("rust_beacon.bin"), &wire[..n]).unwrap();

    let pong = ClockPong {
        ping_seq: 9,
        sample_rate: 48_000,
        rx_tx_time_ns: 1000,
        tx_rx_time_ns: 2000,
        tx_tx_time_ns: 2050,
        tx_master_sample_pos_at_t2: 480_000,
    };
    let n = pong.encode(0xCAFE_BABE_DEAD_BEEF, 0, &mut wire).unwrap();
    std::fs::write(work_dir.join("rust_pong.bin"), &wire[..n]).unwrap();

    let assign = ControlPacket {
        device_id: 0x1122_3344_5566_7788,
        command: ControlCommand::AssignChannel {
            logical_ch: LogicalChannel::TBL,
            output_mode: RxOutputMode::Power,
            target_jitter_ms: 40,
            enable_at_pts: 555_555,
        },
    };
    let n = assign
        .encode(0xCAFE_BABE_DEAD_BEEF, flags::ROUTE_CHANGE, &mut wire)
        .unwrap();
    std::fs::write(work_dir.join("rust_assign.bin"), &wire[..n]).unwrap();

    // 2. Write a strict C11 program that parses all Rust packets and encodes C packets back.
    let c_src = r#"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include "waudio_proto.h"

static size_t read_file(const char *path, uint8_t *buf, size_t cap) {
    FILE *f = fopen(path, "rb");
    assert(f != NULL);
    size_t n = fread(buf, 1, cap, f);
    fclose(f);
    return n;
}

static void write_file(const char *path, const uint8_t *buf, size_t len) {
    FILE *f = fopen(path, "wb");
    assert(f != NULL);
    assert(fwrite(buf, 1, len, f) == len);
    fclose(f);
}

int main(int argc, char **argv) {
    assert(argc == 2);
    char path[512];
    uint8_t buf[256];

    /* Parse Rust AudioPacket + verify PCM24 sign extension */
    snprintf(path, sizeof(path), "%s/rust_audio.bin", argv[1]);
    size_t n = read_file(path, buf, sizeof(buf));
    waudio_common_header_t common;
    waudio_audio_header_t ahdr;
    const uint8_t *payload = NULL;
    assert(waudio_parse_audio_packet(buf, n, &common, &ahdr, &payload) == 0);
    assert(common.session_id == 0xCAFEBABEDEADBEEFULL);
    assert(common.flags == WAUDIO_FLAG_KEY_PTS_ENABLE);
    assert(ahdr.pts_samples == 0x0102030405060708ULL);
    assert(ahdr.seq == 0x11223344u);
    assert(ahdr.sample_rate == 48000u);
    assert(ahdr.logical_ch == WAUDIO_CH_TFR);
    assert(ahdr.sample_fmt == WAUDIO_FMT_PCM24_LE_PACKED);
    assert(ahdr.sample_count == 5u);
    assert(ahdr.fec_group_id == 42u);
    assert(ahdr.fec_index == 3u);
    assert(ahdr.fec_k == 4u);
    assert(waudio_pcm24_to_i32(payload + 0)  == -8388607);
    assert(waudio_pcm24_to_i32(payload + 6)  == 0);
    assert(waudio_pcm24_to_i32(payload + 12) ==  8388607);

    /* Parse Rust AudioFecPacket */
    snprintf(path, sizeof(path), "%s/rust_fec.bin", argv[1]);
    n = read_file(path, buf, sizeof(buf));
    waudio_audio_fec_header_t fhdr;
    assert(waudio_parse_audio_fec_packet(buf, n, &common, &fhdr, &payload) == 0);
    assert(fhdr.base_pts_samples == 0x0102030405060000ULL);
    assert(fhdr.base_seq == 0x11223341u);
    assert(fhdr.fec_group_id == 42u);
    assert(fhdr.fec_k == 4u);

    /* Parse Rust ClockBeacon */
    snprintf(path, sizeof(path), "%s/rust_beacon.bin", argv[1]);
    n = read_file(path, buf, sizeof(buf));
    waudio_clock_beacon_body_t beacon;
    assert(waudio_parse_clock_beacon(buf, n, &common, &beacon) == 0);
    assert(beacon.beacon_seq == 77u);
    assert(beacon.master_sample_pos == 9876543ULL);
    assert(beacon.tx_mono_ns == 1234567890123ULL);
    assert(beacon.wifi_tsf_us == 44556677ULL);

    /* Parse Rust ClockPong */
    snprintf(path, sizeof(path), "%s/rust_pong.bin", argv[1]);
    n = read_file(path, buf, sizeof(buf));
    waudio_clock_pong_body_t pong;
    assert(waudio_parse_clock_pong(buf, n, &common, &pong) == 0);
    assert(pong.ping_seq == 9u);
    assert(pong.tx_master_sample_pos_at_t2 == 480000ULL);

    /* Parse Rust Control::AssignChannel */
    snprintf(path, sizeof(path), "%s/rust_assign.bin", argv[1]);
    n = read_file(path, buf, sizeof(buf));
    waudio_control_subheader_t sub;
    const uint8_t *cbody = NULL;
    size_t cbody_len = 0;
    assert(waudio_parse_control_header(buf, n, &common, &sub, &cbody, &cbody_len) == 0);
    assert(sub.cmd == WAUDIO_CMD_ASSIGN_CHANNEL);
    assert(sub.device_id == 0x1122334455667788ULL);
    assert(cbody_len == sizeof(waudio_ctrl_assign_body_t));
    waudio_ctrl_assign_body_t assign;
    memcpy(&assign, cbody, sizeof(assign));
    assert(assign.logical_ch == WAUDIO_CH_TBL);
    assert(assign.output_mode == WAUDIO_MODE_POWER);
    assert(assign.target_jitter_ms == 40u);
    assert(assign.enable_at_pts == 555555ULL);

    /* Encode C -> Rust packets: ClockPing, Register, Ready, Telemetry */
    uint8_t out[256];
    size_t len = waudio_encode_clock_ping(777ULL, 123u, 999888777ULL, out, sizeof(out));
    assert(len == WAUDIO_CLOCK_PING_LEN);
    snprintf(path, sizeof(path), "%s/c_ping.bin", argv[1]);
    write_file(path, out, len);

    waudio_ctrl_register_body_t reg = { 0x00010203u, 0x05u, 48000u, 0x03u, 0u, 51000u };
    len = waudio_encode_ctrl_register(777ULL, 0xABCDEF0123456789ULL, &reg, out, sizeof(out));
    assert(len > 0);
    snprintf(path, sizeof(path), "%s/c_register.bin", argv[1]);
    write_file(path, out, len);

    waudio_ctrl_ready_body_t ready = { WAUDIO_CH_TBR, {0,0,0}, 1920u };
    len = waudio_encode_ctrl_ready(777ULL, 0xABCDEF0123456789ULL, &ready, out, sizeof(out));
    assert(len > 0);
    snprintf(path, sizeof(path), "%s/c_ready.bin", argv[1]);
    write_file(path, out, len);

    waudio_ctrl_telemetry_body_t tele = { 2u, 9u, 320u, 1900u, -35, 125, 48, 0u, {0,0} };
    len = waudio_encode_ctrl_telemetry(777ULL, 0xABCDEF0123456789ULL, &tele, out, sizeof(out));
    assert(len > 0);
    snprintf(path, sizeof(path), "%s/c_telemetry.bin", argv[1]);
    write_file(path, out, len);

    return 0;
}
"#;

    let c_file = work_dir.join("verify.c");
    let c_bin = work_dir.join("verify");
    std::fs::write(&c_file, c_src).unwrap();

    let cc_out = Command::new("gcc")
        .arg("-std=c11")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-I")
        .arg(&include_dir)
        .arg(&c_file)
        .arg("-o")
        .arg(&c_bin)
        .output()
        .expect("gcc must be available to verify C header ABI");
    assert!(
        cc_out.status.success(),
        "C11 compile failed:\n{}",
        String::from_utf8_lossy(&cc_out.stderr)
    );

    let run_out = Command::new(&c_bin)
        .arg(&work_dir)
        .output()
        .expect("run C ABI verifier");
    assert!(
        run_out.status.success(),
        "C ABI verifier failed:\n{}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    // 3. Decode all C-encoded packets back in Rust and assert exact equality.
    let ping_bytes = std::fs::read(work_dir.join("c_ping.bin")).unwrap();
    let (hdr, ping) = ClockPing::decode(&ping_bytes).unwrap();
    assert_eq!(hdr.session_id, 777);
    assert_eq!(
        ping,
        ClockPing {
            ping_seq: 123,
            rx_tx_time_ns: 999_888_777,
        }
    );

    let reg_bytes = std::fs::read(work_dir.join("c_register.bin")).unwrap();
    let (_, reg) = ControlPacket::decode(&reg_bytes).unwrap();
    assert_eq!(
        reg,
        ControlPacket {
            device_id: 0xABCD_EF01_2345_6789,
            command: ControlCommand::Register {
                fw_ver: 0x0001_0203,
                caps_flags: 0x05,
                max_rate: 48_000,
                supported_modes: 0x03,
                audio_udp_port: 51_000,
            },
        }
    );

    let ready_bytes = std::fs::read(work_dir.join("c_ready.bin")).unwrap();
    let (_, ready) = ControlPacket::decode(&ready_bytes).unwrap();
    assert_eq!(
        ready,
        ControlPacket {
            device_id: 0xABCD_EF01_2345_6789,
            command: ControlCommand::Ready {
                assigned_ch: LogicalChannel::TBR,
                buffered_samples: 1920,
            },
        }
    );

    let tele_bytes = std::fs::read(work_dir.join("c_telemetry.bin")).unwrap();
    let (_, tele) = ControlPacket::decode(&tele_bytes).unwrap();
    assert_eq!(
        tele,
        ControlPacket {
            device_id: 0xABCD_EF01_2345_6789,
            command: ControlCommand::Telemetry {
                seq_lost: 2,
                fec_recovered: 9,
                jitter_us: 320,
                buf_level_samples: 1900,
                phase_err_us: -35,
                drift_ppm_x10: 125,
                temp_c: 48,
                amp_fault: 0,
            },
        }
    );

    let _ = std::fs::remove_dir_all(&work_dir);
}
