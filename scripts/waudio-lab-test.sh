#!/usr/bin/env bash
# WAudio × Omniphony 交互式真机听音与混合输出测试脚本
#
# 默认拓扑：
#   TX: 原生 Linux 物理机 (root@192.168.31.37, enp3s0=10.77.0.1 -> waudio_rx 5.8GHz AP)
#   RX: CoreELEC ARM64 盒子 (root@192.168.31.240, wlan0=10.77.0.175 -> HDMI 电视)
#
# 示例：
#   1) 混合模式（物理机有线播 FL/FR，CoreELEC 电视无线同播 FL，方便人耳/录音对比有线无线同步）：
#      ./scripts/waudio-lab-test.sh --mode hybrid --rx-channel FL --seconds 30
#
#   2) 混合模式（物理机有线播 FL/FR，CoreELEC 电视无线播 C 中置或 SL 环绕）：
#      ./scripts/waudio-lab-test.sh --mode hybrid --rx-channel C --seconds 45
#
#   3) 微调有线对齐延迟（如果感觉有线和无线有一点回声，每次调整 ±2~5ms）：
#      ./scripts/waudio-lab-test.sh --mode hybrid --rx-channel FL --align-offset-ms 5.0
#
#   4) 纯无线模式（物理机不占声卡，仅 CoreELEC 电视无线播放）：
#      ./scripts/waudio-lab-test.sh --mode wireless --rx-channel FL --seconds 30
#
#   5) 播放自定义片源（支持物理机上的 .thd / .wav / .mkv / .m2ts）：
#      ./scripts/waudio-lab-test.sh --input /opt/Omniphony/test_truehd.thd --seconds 0

set -euo pipefail

MODE="hybrid"               # hybrid | wireless
WIRED_CHANNELS="FL,FR"      # 逗号分隔的有线声道列表，对应 TX 有线 DAC 0,1,2...
WIRED_DEVICE=""             # 留空=默认 PipeWire 声卡；可填 Pro Audio node.name
RX_CHANNEL="FL"             # 分配给 CoreELEC 无线 RX 的逻辑声道
RX_EXTRA_CHANNEL=""         # 可选：同时在 CoreELEC 后台加一个监控 RX 声道（如 C）
ALIGN_OFFSET_MS="0.0"       # 有线对齐无线微调偏移（ms）
JITTER_MS="40"              # 无线 Jitter Buffer 深度（ms）
NETWORK_LEAD_MS="6"         # 无线网络提前量（ms）
FEC_K="4"                   # XOR FEC 组大小（0=关闭）
PACKET_MS="4"               # 无线分包周期（ms）
SECONDS_RUN="30"            # 播放时长（秒），0=一直播到 Ctrl+C
INPUT_PATH="/opt/Omniphony/test_truehd.thd"
STEREO_MIRROR="true"        # CoreELEC HDMI 将单声道镜像到左右声道

TX_SSH="root@192.168.31.37"
TX_AUDIO_USER="aguan"
TX_AP_IP="10.77.0.1"
RX_SSH="root@192.168.31.240"
RX_AP_IP="10.77.0.175"
RX_ALSA_DEV="surround71:CARD=AMLAUGESOUND,DEV=0"
RX_DEVICE_ID="0x0000000000000001"
RX2_DEVICE_ID="0x0000000000000002"

usage() {
    cat <<'EOF'
用法: ./scripts/waudio-lab-test.sh [选项]

音频与路由选项:
  --mode <hybrid|wireless>     运行模式 (默认: hybrid = 物理机有线 + 电视无线)
  --wired-channels <LIST>      有线逻辑声道列表，逗号分隔 (默认: FL,FR；例: FL,FR,C,LFE)
  --wired-device <NODE_NAME>   指定 TX PipeWire 有线声卡 node.name (默认: 系统默认声卡)
  --rx-channel <CH>            无线 RX 播放的逻辑声道: FL/FR/C/LFE/SL/SR/BL/BR/TFL/TFR/TBL/TBR (默认: FL)
  --rx-extra <CH>              可选: 在 CoreELEC 并发启动第 2 个无头监控 RX 声道 (如 C)
  --align-offset-ms <FLOAT>    有线路径对齐无线的延迟微调 ms，可正可负 (默认: 0.0)
  --jitter-ms <INT>            无线 Jitter Buffer 深度 ms (默认: 40)
  --fec-k <INT>                XOR FEC 组大小，0=关闭 (默认: 4)
  --packet-ms <INT>            无线分包周期 ms (默认: 4)
  --input <PATH>               TX 物理机上的音频/视频路径 (.thd/.wav/.mkv/.m2ts)
                               (默认: /opt/Omniphony/test_truehd.thd)
  --seconds <INT>              播放秒数，0=不限时直到按 Ctrl+C (默认: 30)

主机与网络选项:
  --tx-ssh <USER@HOST>         TX 物理机 SSH (默认: root@192.168.31.37)
  --tx-ap-ip <IP>              TX 专用 AP 口 IP (默认: 10.77.0.1)
  --rx-ssh <USER@HOST>         RX 盒子 SSH (默认: root@192.168.31.240)
  --rx-ap-ip <IP>              RX 专用 AP 口 IP (默认: 10.77.0.175)
  --rx-alsa <DEV>              RX ALSA 输出设备 (默认: surround71:CARD=AMLAUGESOUND,DEV=0)
  -h, --help                   显示帮助
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --mode) MODE="$2"; shift 2 ;;
        --wired-channels) WIRED_CHANNELS="$2"; shift 2 ;;
        --wired-device) WIRED_DEVICE="$2"; shift 2 ;;
        --rx-channel) RX_CHANNEL="$2"; shift 2 ;;
        --rx-extra) RX_EXTRA_CHANNEL="$2"; shift 2 ;;
        --align-offset-ms) ALIGN_OFFSET_MS="$2"; shift 2 ;;
        --jitter-ms) JITTER_MS="$2"; shift 2 ;;
        --fec-k) FEC_K="$2"; shift 2 ;;
        --packet-ms) PACKET_MS="$2"; shift 2 ;;
        --input) INPUT_PATH="$2"; shift 2 ;;
        --seconds) SECONDS_RUN="$2"; shift 2 ;;
        --tx-ssh) TX_SSH="$2"; shift 2 ;;
        --tx-ap-ip) TX_AP_IP="$2"; shift 2 ;;
        --rx-ssh) RX_SSH="$2"; shift 2 ;;
        --rx-ap-ip) RX_AP_IP="$2"; shift 2 ;;
        --rx-alsa) RX_ALSA_DEV="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "未知参数: $1" >&2; usage; exit 1 ;;
    esac
done

if [[ "$MODE" != "hybrid" && "$MODE" != "wireless" ]]; then
    echo "错误: --mode 必须是 hybrid 或 wireless" >&2
    exit 1
fi

# 1. 动态生成 WAudio YAML 配置
WIRED_COUNT=0
ROUTES_YAML=""

if [[ "$MODE" == "hybrid" ]]; then
    IFS=',' read -ra W_ARR <<< "$WIRED_CHANNELS"
    for ch in "${W_ARR[@]}"; do
        ch_trimmed="${ch// /}"
        [[ -z "$ch_trimmed" ]] && continue
        ROUTES_YAML+="  - { logical: ${ch_trimmed}, target: wired, channel: ${WIRED_COUNT}, gain_db: 0.0, extra_delay_ms: 0.0 }"$'\n'
        WIRED_COUNT=$((WIRED_COUNT + 1))
    done
fi

ROUTES_YAML+="  - { logical: ${RX_CHANNEL}, target: wireless, device_id: \"${RX_DEVICE_ID}\", mode: line }"$'\n'
if [[ -n "$RX_EXTRA_CHANNEL" ]]; then
    ROUTES_YAML+="  - { logical: ${RX_EXTRA_CHANNEL}, target: wireless, device_id: \"${RX2_DEVICE_ID}\", mode: power }"$'\n'
fi

WIRED_DEV_YAML="null"
if [[ -n "$WIRED_DEVICE" ]]; then
    WIRED_DEV_YAML="\"${WIRED_DEVICE}\""
fi

TMP_YAML=$(mktemp /tmp/waudio-lab-XXXXXX.yaml)
cat > "$TMP_YAML" <<EOF
bind_addr: "${TX_AP_IP}"
audio_port: 51000
clock_port: 51001
control_port: 51002
packet_ms: ${PACKET_MS}
fec_k: ${FEC_K}
sample_format: pcm24
wireless_jitter_ms: ${JITTER_MS}
network_lead_ms: ${NETWORK_LEAD_MS}
wired_align_offset_ms: ${ALIGN_OFFSET_MS}
wired_device: ${WIRED_DEV_YAML}
wired_channels: ${WIRED_COUNT}
routes:
${ROUTES_YAML}
EOF

echo "================================================================"
echo " WAudio 真机测试配置"
echo "----------------------------------------------------------------"
echo " 模式          : ${MODE} (有线声道数=${WIRED_COUNT}: ${WIRED_CHANNELS})"
echo " 无线 RX 声道  : ${RX_CHANNEL} -> ${RX_SSH} (${RX_AP_IP} / ${RX_ALSA_DEV})"
[[ -n "$RX_EXTRA_CHANNEL" ]] && echo " 无线监控声道  : ${RX_EXTRA_CHANNEL} (CoreELEC 后台无头监控)"
echo " 有线对齐微调  : ${ALIGN_OFFSET_MS} ms (基准 jitter=${JITTER_MS}ms + lead=${NETWORK_LEAD_MS}ms)"
echo " 片源          : ${INPUT_PATH} (时长=${SECONDS_RUN}s, 0=手动 Ctrl+C 停止)"
echo "================================================================"

cleanup() {
    echo ""
    echo "[清理] 正在停止 TX 与 RX 进程..."
    ssh -o BatchMode=yes -o ConnectTimeout=4 "$RX_SSH" \
        'killall waudio-rx-sim aplay 2>/dev/null || true' 2>/dev/null || true
    ssh -o BatchMode=yes -o ConnectTimeout=4 "$TX_SSH" '
        if [ -f /tmp/waudio-lab-tx.pid ]; then
            kill "$(cat /tmp/waudio-lab-tx.pid)" 2>/dev/null || true
            rm -f /tmp/waudio-lab-tx.pid
        fi
        pkill -f "waudio-lab-run.yaml" 2>/dev/null || true
    ' 2>/dev/null || true
    rm -f "$TMP_YAML"
    echo "[完成] 所有进程已清理。"
}
trap cleanup EXIT INT TERM

# 2. 上传配置到 TX 物理机并确保权限可读
scp -q "$TMP_YAML" "${TX_SSH}:/tmp/waudio-lab-run.yaml"
ssh -o BatchMode=yes "$TX_SSH" "chmod a+r /tmp/waudio-lab-run.yaml /opt/Omniphony/test_truehd.thd 2>/dev/null || true"

# 根据输入扩展名自动选择 bridge 与输入方式（.mkv/.m2ts 自动通过 ffmpeg 实时解封装 TrueHD 流）
EXT="${INPUT_PATH##*.}"
EXT_LOWER="${EXT,,}"
if [[ "$EXT_LOWER" == "wav" ]]; then
    BRIDGE_PATH="/opt/Omniphony/omniphony-renderer/target/release/libreference_bridge.so"
    TX_INPUT_CMD="\"${INPUT_PATH}\""
    USE_FFMPEG_PIPE="0"
elif [[ "$EXT_LOWER" == "mkv" || "$EXT_LOWER" == "m2ts" || "$EXT_LOWER" == "mp4" ]]; then
    BRIDGE_PATH="/usr/lib/orender/libharletty_dolby_bridge.so"
    USE_FFMPEG_PIPE="1"
else
    BRIDGE_PATH="/usr/lib/orender/libharletty_dolby_bridge.so"
    TX_INPUT_CMD="\"${INPUT_PATH}\""
    USE_FFMPEG_PIPE="0"
fi

# 3. 启动物理机 TX（在 aguan 用户下运行以便混合模式直连 PipeWire 声卡）
echo "[TX] 正在启动 ${TX_SSH} 上的 orender (${MODE})..."
ssh -o BatchMode=yes "$TX_SSH" "
set -e
UID_U=\$(id -u ${TX_AUDIO_USER})
if [ '${MODE}' = 'hybrid' ]; then
    systemctl --machine=${TX_AUDIO_USER}@.host --user start pipewire pipewire-pulse wireplumber >/dev/null 2>&1 || true
fi
rm -f /tmp/waudio-lab-tx.log /tmp/waudio-lab-tx.pid
if [ '${USE_FFMPEG_PIPE}' = '1' ]; then
    su - ${TX_AUDIO_USER} -c \"XDG_RUNTIME_DIR=/run/user/\$UID_U RUST_LOG=info nohup sh -c 'ffmpeg -v error -i \\\"${INPUT_PATH}\\\" -map 0:a:0 -c:a copy -f truehd pipe:1 | /opt/Omniphony/omniphony-renderer/target/release/orender - --bridge-path ${BRIDGE_PATH} --enable-vbap --speaker-layout /opt/Omniphony/layouts/7.1.4.yaml --output-backend waudio --waudio-config /tmp/waudio-lab-run.yaml' > /tmp/waudio-lab-tx.log 2>&1 < /dev/null & echo \\\$! > /tmp/waudio-lab-tx.pid\"
else
    su - ${TX_AUDIO_USER} -c \"XDG_RUNTIME_DIR=/run/user/\$UID_U RUST_LOG=info nohup /opt/Omniphony/omniphony-renderer/target/release/orender ${TX_INPUT_CMD} --bridge-path ${BRIDGE_PATH} --enable-vbap --speaker-layout /opt/Omniphony/layouts/7.1.4.yaml --output-backend waudio --waudio-config /tmp/waudio-lab-run.yaml > /tmp/waudio-lab-tx.log 2>&1 < /dev/null & echo \\\$! > /tmp/waudio-lab-tx.pid\"
fi
sleep 1.5
grep -E 'engine ready|Dialog|VBAP render|waudio: TX started|ERROR|error' /tmp/waudio-lab-tx.log | head -n 12 || cat /tmp/waudio-lab-tx.log | head -n 12
"

# 4. 启动 CoreELEC 无线 RX 并输出到电视 HDMI（实时打印每秒同步日志）
echo "[RX] 正在启动 ${RX_SSH} 无线接收并输出至 ${RX_ALSA_DEV}（按 Ctrl+C 随时停止）..."
ssh -o BatchMode=yes "$RX_SSH" "
set -e
if [ -n '${RX_EXTRA_CHANNEL}' ]; then
    RUST_LOG=info /storage/waudio-rx-sim \
        --device-id ${RX2_DEVICE_ID} \
        --tx-host ${TX_AP_IP} \
        --tx-clock-port 51001 \
        --tx-control-port 51002 \
        --bind-addr ${RX_AP_IP} \
        --null-output \
        --seconds ${SECONDS_RUN} > /tmp/waudio-lab-rx2.log 2>&1 &
    RX2_PID=\$!
fi

RUST_LOG=info /storage/waudio-rx-sim \
    --device-id ${RX_DEVICE_ID} \
    --tx-host ${TX_AP_IP} \
    --tx-clock-port 51001 \
    --tx-control-port 51002 \
    --bind-addr ${RX_AP_IP} \
    --stdout-pcm \
    --seconds ${SECONDS_RUN} \
    | aplay -D '${RX_ALSA_DEV}' -f S16_LE -r 48000 -c 2 -t raw -B 40000 -q

if [ -n '${RX_EXTRA_CHANNEL}' ]; then
    wait \$RX2_PID 2>/dev/null || true
    echo '=== RX-2 (${RX_EXTRA_CHANNEL}) 同步日志尾部 ==='
    tail -n 5 /tmp/waudio-lab-rx2.log || true
    rm -f /tmp/waudio-lab-rx2.log
fi
"
