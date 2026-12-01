#!/usr/bin/env bash
# WAudio × Omniphony 交互式多机（有线 + 双无线 RX）真机听音与同步测试脚本
#
# 默认拓扑：
#   TX  : 原生 Linux 物理机 (root@192.168.31.37, enp3s0=10.77.0.1 -> waudio_rx 5.8GHz AP)
#   RX-1: CoreELEC 盒子 1  (root@192.168.31.240, wlan0=10.77.0.175 -> surround71 HDMI 电视)
#   RX-2: CoreELEC 盒子 2  (root@192.168.1.3,    wlan0=10.77.0.104 -> hdmi / 3.5mm 模拟口)
#
# 常用示例：
#   1) 三机全开（物理机有线 FL/FR + 盒子1 无线 SL + 盒子2 无线 SR）：
#      ./scripts/waudio-lab-test.sh --mode hybrid --wired-channels FL,FR --rx-channel SL --rx2-channel SR --seconds 45
#
#   2) 双无线盒子同声道同步听感盲测（盒子1 与 盒子2 同时无线播 FL，零回声即代表严丝合缝同步）：
#      ./scripts/waudio-lab-test.sh --mode wireless --rx-channel FL --rx2-channel FL --seconds 45
#
#   3) 双无线盒子分声道立体声（盒子1 播 FL，盒子2 播 FR；如盒子2接3.5mm模拟口加 --rx2-alsa default:CARD=AMLAUGESOUND）：
#      ./scripts/waudio-lab-test.sh --mode wireless --rx-channel FL --rx2-channel FR --seconds 45
#
#   4) 混合模式微调有线对齐无线偏移（如果物理机比无线电视早，加大 --align-offset-ms 如 15.0 / 30.0）：
#      ./scripts/waudio-lab-test.sh --mode hybrid --wired-channels FL,FR --rx-channel FL --rx2-channel FR --align-offset-ms 20.0
#
#   5) 单无线盒子测试（不传 --rx2-channel 则只启动盒子1）：
#      ./scripts/waudio-lab-test.sh --mode hybrid --wired-channels FL,FR --rx-channel FL --seconds 30

set -euo pipefail

MODE="hybrid"               # hybrid | wireless
WIRED_CHANNELS="FL,FR"      # 逗号分隔的有线声道列表，对应 TX 有线 DAC 0,1,2...
WIRED_DEVICE=""             # 留空=默认 PipeWire 声卡；可填 Pro Audio node.name
RX_CHANNEL="FL"             # 分配给 RX-1 的逻辑声道
RX2_CHANNEL=""              # 分配给 RX-2（第二台物理盒子）的逻辑声道；留空则不启动 RX-2
RX_EXTRA_CHANNEL=""         # 可选：在 RX-1 上再挂一个无头监控节点（单盒多实例压测用）
ALIGN_OFFSET_MS="0.0"       # 有线对齐无线微调偏移（ms）
JITTER_MS="40"              # 无线 Jitter Buffer 深度（ms）
NETWORK_LEAD_MS="6"         # 无线网络提前量（ms）
FEC_K="4"                   # XOR FEC 组大小（0=关闭）
PACKET_MS="4"               # 无线分包周期（ms）
SECONDS_RUN="30"            # 播放时长（秒），0=一直播到 Ctrl+C
INPUT_PATH="/opt/Omniphony/test_truehd.thd"

TX_SSH="root@192.168.31.37"
TX_AUDIO_USER="aguan"
TX_AP_IP="10.77.0.1"

RX_SSH="root@192.168.31.240"
RX_AP_IP="10.77.0.175"
RX_ALSA_DEV="surround71:CARD=AMLAUGESOUND,DEV=0"
RX_DEVICE_ID="0x0000000000000001"

RX2_SSH="root@192.168.1.3"
RX2_AP_IP="10.77.0.104"
RX2_ALSA_DEV="hdmi:CARD=AMLAUGESOUND,DEV=0"
RX2_DEVICE_ID="0x0000000000000002"
RX3_DEVICE_ID="0x0000000000000003"

usage() {
    cat <<'EOF'
用法: ./scripts/waudio-lab-test.sh [选项]

音频与路由选项:
  --mode <hybrid|wireless>     运行模式 (默认: hybrid = 物理机有线 + 无线 RX)
  --wired-channels <LIST>      有线逻辑声道列表，逗号分隔 (默认: FL,FR；例: FL,FR,C,LFE)
  --wired-device <NODE_NAME>   指定 TX PipeWire 有线声卡 node.name (默认: 系统默认声卡)
  --rx-channel <CH>            RX-1 播放的逻辑声道: FL/FR/C/LFE/SL/SR/BL/BR/TFL/TFR/TBL/TBR (默认: FL)
  --rx2-channel <CH>           启用第二台物理盒子 RX-2 并分配逻辑声道 (例: FR / SR / FL)
  --rx-extra <CH>              可选: 在 RX-1 上额外启动一个无头监控节点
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
  --rx-ssh <USER@HOST>         RX-1 盒子 SSH (默认: root@192.168.31.240)
  --rx-ap-ip <IP>              RX-1 专用 AP IP (默认: 10.77.0.175)
  --rx-alsa <DEV>              RX-1 ALSA 输出设备 (默认: surround71:CARD=AMLAUGESOUND,DEV=0)
  --rx2-ssh <USER@HOST>        RX-2 盒子 SSH (默认: root@192.168.1.3)
  --rx2-ap-ip <IP>             RX-2 专用 AP IP (默认: 10.77.0.104)
  --rx2-alsa <DEV>             RX-2 ALSA 输出设备 (默认: hdmi:CARD=AMLAUGESOUND,DEV=0；
                               3.5mm模拟口可设为 default:CARD=AMLAUGESOUND；无声卡可设为 null)
  -h, --help                   显示帮助
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --mode) MODE="$2"; shift 2 ;;
        --wired-channels) WIRED_CHANNELS="$2"; shift 2 ;;
        --wired-device) WIRED_DEVICE="$2"; shift 2 ;;
        --rx-channel) RX_CHANNEL="$2"; shift 2 ;;
        --rx2-channel) RX2_CHANNEL="$2"; shift 2 ;;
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
        --rx2-ssh) RX2_SSH="$2"; shift 2 ;;
        --rx2-ap-ip) RX2_AP_IP="$2"; shift 2 ;;
        --rx2-alsa) RX2_ALSA_DEV="$2"; shift 2 ;;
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
if [[ -n "$RX2_CHANNEL" ]]; then
    ROUTES_YAML+="  - { logical: ${RX2_CHANNEL}, target: wireless, device_id: \"${RX2_DEVICE_ID}\", mode: line }"$'\n'
fi
if [[ -n "$RX_EXTRA_CHANNEL" ]]; then
    ROUTES_YAML+="  - { logical: ${RX_EXTRA_CHANNEL}, target: wireless, device_id: \"${RX3_DEVICE_ID}\", mode: power }"$'\n'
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
echo " WAudio 多机真机测试配置"
echo "----------------------------------------------------------------"
echo " 模式          : ${MODE} (TX 有线声道数=${WIRED_COUNT}: ${WIRED_CHANNELS})"
echo " 无线 RX-1     : ${RX_CHANNEL} -> ${RX_SSH} (${RX_AP_IP} / ${RX_ALSA_DEV})"
if [[ -n "$RX2_CHANNEL" ]]; then
    echo " 无线 RX-2     : ${RX2_CHANNEL} -> ${RX2_SSH} (${RX2_AP_IP} / ${RX2_ALSA_DEV})"
fi
[[ -n "$RX_EXTRA_CHANNEL" ]] && echo " 无线监控 RX-3 : ${RX_EXTRA_CHANNEL} (RX-1 后台无头监控)"
echo " 有线对齐微调  : ${ALIGN_OFFSET_MS} ms (基准 jitter=${JITTER_MS}ms + lead=${NETWORK_LEAD_MS}ms)"
echo " 片源          : ${INPUT_PATH} (时长=${SECONDS_RUN}s, 0=手动 Ctrl+C 停止)"
echo "================================================================"

RX1_SSH_PID=""
RX2_SSH_PID=""

cleanup() {
    echo ""
    echo "[清理] 正在停止 TX 与所有 RX 进程..."
    [[ -n "$RX1_SSH_PID" ]] && kill "$RX1_SSH_PID" 2>/dev/null || true
    [[ -n "$RX2_SSH_PID" ]] && kill "$RX2_SSH_PID" 2>/dev/null || true
    ssh -o BatchMode=yes -o ConnectTimeout=4 "$RX_SSH" \
        'killall waudio-rx-sim aplay 2>/dev/null || true' 2>/dev/null || true
    if [[ -n "$RX2_CHANNEL" ]]; then
        ssh -o BatchMode=yes -o ConnectTimeout=4 "$RX2_SSH" \
            'killall waudio-rx-sim aplay 2>/dev/null || true' 2>/dev/null || true
    fi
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

# 根据输入扩展名自动选择 bridge 与输入方式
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

# 辅助函数：构造远程 RX 运行命令（支持 ALSA 输出或 null 无头监控）
run_remote_rx() {
    local tag="$1"
    local ssh_target="$2"
    local ap_ip="$3"
    local dev_id="$4"
    local alsa_dev="$5"
    local extra_ch="${6:-}"

    if [[ "$alsa_dev" == "null" ]]; then
        ssh -o BatchMode=yes "$ssh_target" "
            RUST_LOG=info /storage/waudio-rx-sim \
                --device-id ${dev_id} \
                --tx-host ${TX_AP_IP} \
                --tx-clock-port 51001 \
                --tx-control-port 51002 \
                --bind-addr ${ap_ip} \
                --null-output \
                --seconds ${SECONDS_RUN}
        " 2>&1 | sed -u "s/^/[${tag}] /"
    else
        ssh -o BatchMode=yes "$ssh_target" "
            if [ -n '${extra_ch}' ]; then
                RUST_LOG=info /storage/waudio-rx-sim \
                    --device-id ${RX3_DEVICE_ID} \
                    --tx-host ${TX_AP_IP} \
                    --tx-clock-port 51001 \
                    --tx-control-port 51002 \
                    --bind-addr ${ap_ip} \
                    --null-output \
                    --seconds ${SECONDS_RUN} > /tmp/waudio-lab-rx3.log 2>&1 &
                RX3_PID=\$!
            fi
            RUST_LOG=info /storage/waudio-rx-sim \
                --device-id ${dev_id} \
                --tx-host ${TX_AP_IP} \
                --tx-clock-port 51001 \
                --tx-control-port 51002 \
                --bind-addr ${ap_ip} \
                --stdout-pcm \
                --seconds ${SECONDS_RUN} \
                | aplay -D '${alsa_dev}' -f S16_LE -r 48000 -c 2 -t raw -B 40000 -q
            if [ -n '${extra_ch}' ]; then
                wait \$RX3_PID 2>/dev/null || true
                tail -n 3 /tmp/waudio-lab-rx3.log || true
                rm -f /tmp/waudio-lab-rx3.log
            fi
        " 2>&1 | sed -u "s/^/[${tag}] /"
    fi
}

# 4. 并行启动 RX-1 与（可选的）RX-2
echo "[RX] 正在启动无线接收节点（按 Ctrl+C 随时停止）..."
if [[ -n "$RX2_CHANNEL" ]]; then
    run_remote_rx "RX1:${RX_CHANNEL}" "$RX_SSH" "$RX_AP_IP" "$RX_DEVICE_ID" "$RX_ALSA_DEV" "$RX_EXTRA_CHANNEL" &
    RX1_SSH_PID=$!
    run_remote_rx "RX2:${RX2_CHANNEL}" "$RX2_SSH" "$RX2_AP_IP" "$RX2_DEVICE_ID" "$RX2_ALSA_DEV" "" &
    RX2_SSH_PID=$!
    wait "$RX1_SSH_PID" "$RX2_SSH_PID" || true
else
    run_remote_rx "RX1:${RX_CHANNEL}" "$RX_SSH" "$RX_AP_IP" "$RX_DEVICE_ID" "$RX_ALSA_DEV" "$RX_EXTRA_CHANNEL"
fi
