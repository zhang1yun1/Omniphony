//! End-to-end CLI smoke test: `orender <demo.wav> --output-backend waudio`
//! renders 7.1.4 spatial audio through `reference_bridge` and emits valid
//! `waudio_proto` Audio + XOR FEC UDP datagrams.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use waudio_proto::audio::{decode_audio_fec_packet, decode_audio_packet};
use waudio_proto::{CommonHeader, LogicalChannel, PacketType, SampleFormat, decode_samples};

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn reference_bridge_path() -> PathBuf {
    let exe = Path::new(env!("CARGO_BIN_EXE_orender"));
    let name = format!(
        "{}reference_bridge{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let modified = |p: &Path| p.metadata().and_then(|m| m.modified()).ok();
    for dir in exe.parent().expect("bin dir").ancestors().take(5) {
        let mut found = vec![dir.join(&name), dir.join("deps").join(&name)];
        if let Ok(entries) = std::fs::read_dir(dir.join("build").join("reference_bridge")) {
            found.extend(entries.flatten().map(|e| e.path().join("out").join(&name)));
        }
        if let Some(path) = found
            .into_iter()
            .filter(|p| p.is_file())
            .max_by_key(|p| modified(p))
        {
            return path;
        }
    }
    panic!("reference_bridge cdylib not found near {}", exe.display());
}

#[test]
fn orender_cli_waudio_backend_renders_demo_714_and_streams_udp_audio_and_fec() {
    let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let rx_addr = rx_sock.local_addr().unwrap();

    let tmp_cfg = std::env::temp_dir().join(format!(
        "waudio-cli-test-{}.yaml",
        std::process::id()
    ));
    let yaml = format!(
        r#"
bind_addr: "127.0.0.1"
audio_port: 0
clock_port: 0
control_port: 0
packet_ms: 4
fec_k: 4
sample_format: pcm24
wireless_jitter_ms: 40
wired_channels: 0
routes:
  - logical: FL
    target: wireless
    device_id: "0x0000000000000101"
    mode: power
    static_addr: "{rx_addr}"
"#
    );
    std::fs::write(&tmp_cfg, yaml).unwrap();

    let demo_wav = manifest_dir().join("assets/demo/spatial-demo.wav");
    let layout_714 = manifest_dir().join("../layouts/7.1.4.yaml");
    let bridge = reference_bridge_path();

    let mut child = Command::new(env!("CARGO_BIN_EXE_orender"))
        .arg(&demo_wav)
        .arg("--bridge-path")
        .arg(&bridge)
        .arg("--enable-vbap")
        .arg("--speaker-layout")
        .arg(&layout_714)
        .arg("--output-backend")
        .arg("waudio")
        .arg("--waudio-config")
        .arg(&tmp_cfg)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn orender");

    let mut audio_pkts = 0usize;
    let mut fec_pkts = 0usize;
    let mut non_zero_audio = false;
    let mut buf = [0u8; 2048];
    let mut samples = [0.0f32; 512];
    let deadline = Instant::now() + Duration::from_secs(15);

    while (audio_pkts < 12 || fec_pkts < 2 || !non_zero_audio) && Instant::now() < deadline {
        if let Ok((len, _)) = rx_sock.recv_from(&mut buf)
            && let Ok(common) = CommonHeader::decode(&buf[..len])
        {
            match common.packet_type {
                PacketType::Audio => {
                    let pkt = decode_audio_packet(&buf[..len]).unwrap();
                    assert_eq!(pkt.header.logical_ch, LogicalChannel::FL);
                    assert_eq!(pkt.header.sample_fmt, SampleFormat::Pcm24LePacked);
                    assert_eq!(pkt.header.fec_k, 4);
                    let n = decode_samples(pkt.payload, SampleFormat::Pcm24LePacked, &mut samples)
                        .unwrap();
                    if samples[..n].iter().any(|&s| s.abs() > 1e-4) {
                        non_zero_audio = true;
                    }
                    audio_pkts += 1;
                }
                PacketType::AudioFec => {
                    let fec = decode_audio_fec_packet(&buf[..len]).unwrap();
                    assert_eq!(fec.header.logical_ch, LogicalChannel::FL);
                    assert_eq!(fec.header.fec_k, 4);
                    fec_pkts += 1;
                }
                _ => {}
            }
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&tmp_cfg);

    assert!(audio_pkts >= 12, "expected >=12 audio packets, got {audio_pkts}");
    assert!(fec_pkts >= 2, "expected >=2 FEC packets, got {fec_pkts}");
    assert!(
        non_zero_audio,
        "expected non-zero rendered FL audio from spatial-demo.wav"
    );
}
