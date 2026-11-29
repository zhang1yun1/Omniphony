# WAudio × Omniphony 7.1.4 TrueHD 全景声实机联调与校准手册

本手册用于在 **原生 Linux 物理机（PipeWire）+ 5GHz 独立 AP 路由器 + 模拟/硬件 RX** 环境下，从零跑通完整的 **TrueHD Atmos 7.1.4 混合（有线 + 无线）家庭影院**。

---

## 1. 硬件与网络准备

### 1.1 测试期 5GHz AP 路由器配置
- 将路由器切为 **AP 模式**，通过 **千兆网线** 连接 TX Linux 主机。
- 仅开启 **5GHz** 专用 SSID（不接入手机、平板、下载机）。
- 手动固定信道至 **5.8GHz 非 DFS 频段（149 / 153 / 157 / 161）**，频宽固定 **20MHz**。
- 开启 **WMM**，关闭 TWT / Wi-Fi 节能 / 自动信道切换。

### 1.2 TX 主机与多声道有线声卡（混合模式）
- 推荐发行版：Ubuntu 24.04 / Debian 13 / Arch Linux / Fedora 40+（PipeWire ≥ 0.3.65）。
- 若使用 4~8 路有线声卡（如前置 FL/FR/C/LFE 走有线，后环绕与 4 天空走无线）：
  1. 在 `pavucontrol` → **配置（Configuration）** 中将有线声卡切换为 **Pro Audio**；
  2. 记录目标声卡的 `node.name`：
     ```bash
     wpctl status
     pw-dump | grep -E '"node.name"|"media.class"' | grep -B1 Audio/Sink
     ```
  3. 将该名称填入 `layouts/waudio-7.1.4-tv.yaml` 中的 `wired_device`。

---

## 2. 编译与安装解码桥

### 2.1 编译 `orender` 与 `waudio-rx-sim`
```bash
cd omniphony-renderer
cargo build --release --bin orender -p waudio_rx_sim --bin waudio-rx-sim
```

### 2.2 放置 TrueHD 解码桥（`harletty-bridge`）
Omniphony 本体不包含 TrueHD 解码器，请下载与引擎 `bridge_api 0.6.x` 匹配的 `harletty-bridge v0.9.x`，将以下动态库放入 `~/.local/share/omniphony/lib/`：
- `libharletty_dolby_bridge.so`（TrueHD / E-AC-3 / AC-3）
- `libharletty_dts_bridge.so`（DTS / DTS-HD）
- `libharletty_iamf_bridge.so`（IAMF）

验证解码桥加载成功：
```bash
./target/release/orender check-bridges
# 应看到: loaded: .../libharletty_dolby_bridge.so (dolby)
```

---

## 3. 启动 7.1.4 混合影院链路

### 3.1 启动 TX（方式 A：PipeWire 虚拟 IEC 61937 Sink，适配 Kodi / mpv / Jellyfin）
让 `orender` 在 PipeWire 中创建一个支持 TrueHD 直通的虚拟接收设备，并通过 WAudio 混合输出到有线 DAC + 8 个无线 RX：
```bash
./target/release/orender \
  --input-mode pipewire \
  --enable-vbap \
  --speaker-layout ../layouts/7.1.4.yaml \
  --output-backend waudio \
  --waudio-config ../layouts/waudio-7.1.4-tv.yaml \
  --osc
```
随后在 **Kodi** 或 **mpv** 中：
- 将音频输出设备选为 Omniphony 虚拟 Sink；
- 开启 **TrueHD / E-AC-3 / DTS-HD 直通（Passthrough）**，播放任意 7.1.4 TrueHD Atmos MKV 片源即可。

### 3.2 启动无线 RX 节点（在局域网树莓派 / Linux 模拟节点上）
针对 `layouts/waudio-7.1.4-tv.yaml` 中定义的 `device_id`（例如 `SL = 0x1`、`SR = 0x2`、`TFL = 0x5`...），在各 RX 设备上启动：
```bash
# 例：无线左环绕 SL（假设 TX 局域网 IP 为 192.168.50.10）
./waudio-rx-sim \
  --device-id 0x0000000000000001 \
  --tx-host 192.168.50.10 \
  --tx-clock-port 51001 \
  --tx-control-port 51002
```
观察终端日志：
```text
waudio-rx 0x0000000000000001: assigned channel SL ...
state=LOCKED rx_pkts=250 lost=0 fec_rec=0 buf=1918smp phase_err=+12.4us drift=-18.20ppm rtt_jitter=210us realigns=0
```
- `state=LOCKED`、`phase_err` 稳定在 `±100us` 内、`realigns=0` 即表示无线时钟锁相成功。
- 如同时打开 `omniphony-studio-egui`，可在 3D 场景中实时查看 7.1.4 对象轨迹与每声道电平表，并用 **Speaker Test** 逐一点击 12 个喇叭核对物理位置。

---

## 4. 有线与无线 `< 0.1 ms` 脉冲环回校准

1. 将 TX 有线输出（例如 `FL`）和一台无线 RX 的 Line Out（例如 `SL`）同时接到一台双通道录音接口（或声卡 Line In 的 L/R 两路）。
2. 在 TX 上向 `FL` 与 `SL` 同时输出相同测试脉冲或方波（或在 `layouts/waudio-7.1.4-tv.yaml` 中临时将两者都绑定到 `FL` 逻辑声道）。
3. 用 Audacity / REW 录下双通道波形，读取有线通道脉冲峰值与无线通道脉冲峰值的样本差 $\Delta n$：
   - 若**有线比无线早** $\Delta t = \Delta n / 48\text{ ms}$，在 `waudio-7.1.4-tv.yaml` 中增大 `wired_align_offset_ms: +Δt`；
   - 若**有线比无线晚** $\Delta t$，减小 `wired_align_offset_ms: -Δt`。
4. 重新录回验证两路脉冲峰值重合在 **±5 样本（< 0.1 ms）** 以内即完成传输层对齐。
5. 传输层对齐完成后，再使用 REW + UMIK-1 麦克风测量房间 12 只音箱的声学距离 `delay_ms` 与单声道 FIR 房间校正滤波器 `correction_filter`（填入 `layouts/7.1.4.yaml`，详见 [`docs/output-correction.md`](output-correction.md)）。

---

## 5. 嵌入式 RX 固件与 ARM64 TX 移植指引

### 5.1 嵌入式 RX 固件接入 `waudio_proto.h`（ESP32-C5 / Cortex-M / RISC-V）
- 直接将 [`omniphony-renderer/waudio_proto/include/waudio_proto.h`](../omniphony-renderer/waudio_proto/include/waudio_proto.h) 拷贝进固件工程（`MIT OR Apache-2.0`，零第三方依赖、零堆分配、C99/C++11 兼容，已通过 `gcc -std=c11 -Werror` 与 `g++ -std=c++17 -Werror` 的 Rust ↔ C 双向 ABI 自动化校验）。
- 接收路径建议：
  1. 用 `waudio_parse_audio_packet()` / `waudio_parse_audio_fec_packet()` 零拷贝解包，利用 `waudio_pcm24_to_i32(p) << 8` 直接将 3 字节打包 PCM24 转为 32-bit MSB 对齐 I2S DMA 样本（无 FPU 芯片零浮点开销）。
  2. 同步优先使用硬件 Wi-Fi TSF（`esp_wifi_get_tsf_time()`）配合 `waudio_parse_clock_beacon()`，无 TSF 时使用 `waudio_encode_clock_ping()` + `waudio_parse_clock_pong()` 跑 Min-RTT 滤波（参考 `waudio_rx_sim/src/clock_sync.rs`）。
  3. 硬件故障引脚（TAS5825M FAULT / 过温 / 欠压）触发时，立刻拉低硬件静音脚，并在 `waudio_encode_ctrl_telemetry()` 中上报非零 `amp_fault`，TX 会同步锁存 Fault 状态并停止音频发送。

### 5.2 TX 编译至 ARM64 Linux SoC（`aarch64-unknown-linux-gnu`）
在目标 ARM64 板卡（如 RK3588 / 树莓派 5）本机安装 Rust ≥ 1.89 与 `libpipewire-0.3-dev` 后直接编译：
```bash
cd omniphony-renderer
cargo build --release --bin orender -p waudio_rx_sim --bin waudio-rx-sim
```
若使用板载 PCM3168A（8 路 TDM8 DAC），在设备树配好 ALSA TDM8 设备并由 PipeWire `Pro Audio` 接管后，将其 `node.name` 填入 `waudio-7.1.4-tv.yaml` 的 `wired_device` 即可无缝切换；后续若需绕过 PipeWire 直驱 ALSA DMA，只需在 `audio_output/src/sync_output/waudio/wired_driver.rs` 中新增一个 `AlsaTdmDriver` 变体驱动同一个 `WaudioRtProcessor`，上层全部代码保持不变。

