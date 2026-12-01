# WAudio × Omniphony 代码集成与协议设计文档

**版本：** 1.0  
**日期：** 2026-11-29  
**状态：** 设计基线（用于分阶段代码实施）  
**前置文档：** [`WAudio_Architecture_Design.md`](../WAudio_Architecture_Design.md)

---

## 1. 目标与边界

本文档定义如何将 **WAudio 无线家庭影院混合输出架构（7.1.4，12 声道有线+无线混合）** 集成到 **Omniphony (`omniphony-renderer`)** 中，使其既能复用 Omniphony 完整的空间音频处理链路，又满足 WAudio 的硬实时同步、低抖动传输和硬件安全静音要求。

### 1.1 职责划分（Omniphony 复用 vs WAudio 自研）

| WAudio TX 子系统 | 实现归属 | Omniphony 现有模块 / 新增模块 |
| :--- | :--- | :--- |
| 媒体播放与解码（TrueHD / E-AC-3 / DTS-HD / IAMF） | 复用 Omniphony | `mpv-omniphony` 或独立 `orender`（PipeWire 虚拟 IEC 61937 Sink）+ `harletty-bridge` |
| 7.1.4 空间渲染（VBAP / Volumetric / Lua 后端） | 复用 Omniphony | `omniphony-renderer/renderer/src/spatial_renderer/` |
| 低音管理（Bass Management / 分频） | 复用 Omniphony | `omniphony-renderer/renderer/src/crossover/` |
| 单声道增益 / FIR 房间声学校正 / 声学距离延迟 | 复用 Omniphony | `renderer/src/output_correction.rs`、`delay_line.rs`（上限 `MAX_DELAY_MS = 250.0` ms） |
| 声学扫频测量与 3D 监控 UI | 复用 Omniphony | `renderer/src/measurement.rs`、`omniphony-studio-egui` |
| 上游源时钟伺服与重采样 | 复用 Omniphony | `audio_output/src/sync_output/core.rs`（`OutputCore`）、`audio_sync`、`audio_rt` |
| **12ch 逻辑总线 → 物理有线/无线路由与有线对齐延迟** | **新增（WAudio）** | `audio_output/src/sync_output/waudio/router.rs` |
| **Audio Master Clock 统一时间轴** | **新增（WAudio）** | `audio_output/src/sync_output/waudio/clock.rs` |
| **无线音频分包、FEC、平滑发送、时钟信标与 RX 节点管理** | **新增（WAudio）** | `waudio_proto/`、`audio_output/src/sync_output/waudio/{wireless_tx,rx_manager}.rs` |
| **Linux 模拟 RX 客户端（原型同步验证用）** | **新增（WAudio）** | `waudio_rx_sim/`（先验证算法，后续移植至 RX MCU 固件） |

### 1.2 核心设计约束

1. **RT 回调铁律**：Audio Master RT 回调线程内**严禁堆分配、严禁锁竞争、严禁网络/文件 I/O 阻塞**。
2. **单一主时钟域**：有线模式以 TX 本地有线 DAC 硬件 DMA（原型阶段为 PipeWire `RT_PROCESS`）作为唯一 `Audio Master Clock`；纯无线模式退回单调定时器时钟（`timerfd` + `CLOCK_MONOTONIC`）。
3. **两层延迟解耦**：
   - `renderer` 内的每声道 `delay_ms` 仅负责**房间声学距离对齐**；
   - `WaudioRouter` 内的有线对齐延迟仅负责**介质传输延迟对齐**（使有线路径匹配无线 Jitter Buffer + 空口延迟）。
4. **安全静音优先**：启动、路由热切换、节点失联、严重失步时，均采用软斜坡静音/恢复机制，防止直推后级产生爆音。

---

## 2. Crate 与目录结构规划

在 `omniphony-renderer/` workspace 下新增以下模块，并对现有文件做最小侵入扩展：

```text
omniphony-renderer/
├── Cargo.toml                              # [修改] workspace 增加 waudio_proto、waudio_rx_sim
├── waudio_proto/                           # [新增 crate] 线协议定义与编解码（轻量、零额外重依赖）
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs                          # 协议魔数、版本、LogicalChannel、公共头 CommonHeader
│       ├── audio.rs                        # AudioPacket / AudioFecPacket 编解码与 XOR FEC 编解码器
│       ├── sync.rs                         # ClockBeacon / ClockPing / ClockPong
│       └── control.rs                      # Register / AssignChannel / Ready / Mute / Telemetry
│
├── waudio_rx_sim/                          # [新增 binary crate] Linux 模拟无线 RX 端（复用 audio_rt/audio_sync）
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs                         # CLI 参数（device_id、tx_addr、pipewire target、jitter_ms）
│       ├── net.rs                          # UDP 接收、FEC 恢复、控制面心跳与遥测上报
│       ├── clock_sync.rs                   # Min-RTT 滤波 + TSF 抽象 + 相位误差计算
│       ├── jitter_buf.rs                   # 按 PTS 索引的样本级 Jitter Buffer
│       └── playback.rs                     # PipeWire 输出 + DriftResampler PI 锁相环
│
├── audio_output/
│   ├── Cargo.toml                          # [修改] 依赖 waudio_proto、arc-swap（或自研无锁双缓冲）
│   └── src/
│       ├── control.rs                      # [修改] 支持 output_backend = "waudio" 及配置字段
│       └── sync_output/
│           ├── mod.rs                      # [修改] 导出 waudio 模块
│           ├── device.rs                   # [修改] 扩展 SyncOutput 支持 WAudio 后端
│           └── waudio/                     # [新增] TX 侧 WAudio 混合输出后端
│               ├── mod.rs                  # WaudioSyncOutput 启停生命周期与外部控制句柄
│               ├── config.rs               # WAudio 配置结构（YAML 解析与校验）
│               ├── clock.rs                # MasterClockAnchor（无锁原子发布 master_sample_pos ↔ mono_ns）
│               ├── router.rs               # RoutingSnapshot、WiredAlignDelayBank、RT 路由核心
│               ├── wired_driver.rs         # 有线物理输出驱动（PipeWire / TimerFd 纯无线时钟源）
│               ├── wireless_tx.rs          # 无锁消费无线 Ring、切片封包、XOR FEC、pacing UDP 发送
│               └── rx_manager.rs           # RX 注册表、心跳超时检测、安全切道状态机、遥测聚合
│
├── host_audio/src/options.rs               # [修改] 注册 waudio 输出后端与配置选项
└── src/cli/sync_host/mod.rs                # [修改] start_device() 根据 output_backend 路由到 WAudio
```

---

## 3. 核心数据结构设计

### 3.1 逻辑声道与物理输出资源

```rust
/// 固定 12 逻辑声道，索引顺序与 layouts/7.1.4.yaml 保持一致
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogicalChannel {
    FL  = 0,
    FR  = 1,
    C   = 2,
    LFE = 3,
    BL  = 4,   // 对应 WAudio SBL
    BR  = 5,   // 对应 WAudio SBR
    SL  = 6,
    SR  = 7,
    TFL = 8,
    TFR = 9,
    TBL = 10,
    TBR = 11,
}

pub const LOGICAL_CHANNELS: usize = 12;
pub const MAX_WIRED_CHANNELS: usize = 8;
pub const MAX_RX_NODES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RxOutputMode {
    Line  = 0,
    Power = 1,
}
```

### 3.2 RT 无锁路由快照（`RoutingSnapshot`）

控制面修改任何路由、静音或延迟参数时，构造新的 `RoutingSnapshot` 并通过原子指针发布；RT 回调线程每周期无锁读取快照：

```rust
#[derive(Debug, Clone, Copy)]
pub struct WiredSlot {
    pub logical_ch: u8,          // 0..11
    pub gain: f32,               // 线性增益
    pub extra_delay_samples: u32,// 单通道微调延迟（相对 wired_align_delay_samples）
    pub muted: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct WirelessSlot {
    pub logical_ch: u8,          // 0..11
    pub device_id: u64,          // 目标 RX 稳定唯一 ID
    pub gain: f32,
    pub muted: bool,
    pub output_mode: RxOutputMode,
}

#[derive(Debug, Clone)]
pub struct RoutingSnapshot {
    pub generation: u64,
    pub wired_sources: [Option<WiredSlot>; MAX_WIRED_CHANNELS],
    pub wireless_sources: [Option<WirelessSlot>; MAX_RX_NODES],
    /// 有线路径统一对齐延迟（样本数）：使有线与无线在空气中同时发声
    pub wired_align_delay_samples: u32,
    /// 无线包 PTS 相对当前 Master Clock 的提前量（样本数），通常 = JitterBuffer + 网络预算
    pub wireless_lead_samples: u32,
    /// 全局安全静音（上电/失步/切流保护）
    pub master_mute: bool,
}
```

### 3.3 有线对齐延迟组（`WiredAlignDelayBank`）

- 构造时一次性分配固定缓冲：`MAX_WIRED_CHANNELS × (max_align_samples + 1)`（48 kHz 下 250 ms = 12,000 samples/ch，总计约 384 KB）。
- 每个通道独立维护 `mute_ramp_gain: f32` 与目标静音状态，执行 **5 ms 线性淡出/淡入斜坡**（240 samples @ 48 kHz），避免路由变更或延迟跳变时出现直流冲击爆音。

### 3.4 RT → Wireless TX 无锁传递结构

复用 `audio_rt::frame_ring<f32>` 搬运无线声道 PCM（宽度固定为 `MAX_RX_NODES` 或活跃逻辑总线 `LOGICAL_CHANNELS`），并配对一个小型无锁元数据 SPSC 环传递精确的时钟与批次锚点：

```rust
#[derive(Debug, Clone, Copy, Default)]
pub struct WirelessBatchMeta {
    /// 本批次第一帧对应的全局 Master Sample Index
    pub master_sample_pos: u64,
    /// 本批次第一帧对应的 CLOCK_MONOTONIC（纳秒）
    pub mono_time_ns: u64,
    /// 本批次帧数
    pub frame_count: u16,
    /// 对应的路由快照代数
    pub routing_gen: u64,
    /// 本批次生效的无线 PTS 提前量（样本数）
    pub wireless_lead_samples: u32,
    /// 当前活跃的无线槽位 bitmask（bit i 对应 wireless_sources[i]）
    pub active_slot_mask: u16,
}
```

> **选型建议**：将 `WirelessPcmRing` 设为固定 `LOGICAL_CHANNELS`（12 通道）写入经过 `OutputCore` 的逻辑总线，无线发送线程按 `RoutingSnapshot.wireless_sources` 按需抽取对应 `logical_ch` 打包发送。好处是：**RT 线程搬运开销固定且极小，且一个逻辑声道复制到多个无线 RX（如双无线低音炮）时在发送线程完成，零额外 Ring 带宽开销**。

### 3.5 主时钟原子锚点（`MasterClockAnchor`）

为了在 RT 线程发布时间锚点、同时由控制线程读取发 `ClockBeacon` 而不加锁，采用经典的 **Seqlock（顺序锁）** 结构：

```rust
pub struct MasterClockAnchor {
    seq: AtomicU64, // 奇数表示正在写，偶数表示稳定可读
    master_sample_pos: AtomicU64,
    mono_time_ns: AtomicU64,
    sample_rate_hz: AtomicU32,
}
```

---

## 4. 线程模型与实时数据流

```text
[Thread 0: orender_engine 解码与空间渲染线程] (Omniphony 原有)
    │ 写入 12ch interleaved f32 → audio_rt::Producer<f32>
    ▼
┌───────────────────────────────────────────────────────────────────────────┐
│ [Thread 1: Audio Master RT 线程]  (SCHED_FIFO / PipeWire RT_PROCESS)       │
│ 周期：硬件 DMA / PipeWire quantum（推荐 2ms 或 4ms，即 96/192 frames）      │
│ 1. 读取底层设备 DeviceTiming (t_s, position_frames, heard_delay_s)          │
│ 2. 将总传输对齐延迟累加进 timing.heard_delay_s（让 A/V Sync 自动补偿）        │
│ 3. 调用 OutputCore::process(timing, &mut logical_scratch, 12)              │
│ 4. 读取当前 RoutingSnapshot（无锁）                                          │
│ 5. 有线通道 → WiredAlignDelayBank（对齐无线延迟 + 防爆音斜坡）→ 写有线缓冲    │
│ 6. 无线通道 → 写 WirelessPcmRing(12ch) + WirelessMetaRing，非阻塞唤醒 T2    │
│ 7. 更新 MasterClockAnchor (master_sample_pos, mono_time_ns)               │
│ 8. master_sample_pos += frames                                            │
└───────────────────────────────┬───────────────────────────────────────────┘
                                │ (SPSC Lock-free Ring + eventfd/condvar)
                                ▼
┌───────────────────────────────────────────────────────────────────────────┐
│ [Thread 2: Wireless TX 发包线程]  (高优先级线程，建议 CPU 亲和性隔离)        │
│ 1. 从 WirelessPcmRing 攒齐固定分包长度（默认 packet_ms = 4ms = 192 samples）│
│ 2. 按活跃 wireless_sources 提取对应逻辑声道，转换格式（f32 → PCM24 packed） │
│ 3. 封装 AudioPacket：seq++，pts = batch_master_pos + wireless_lead_samples│
│ 4. 每 K=4 个音频包生成 1 个 AudioFecPacket（按字节异或 XOR 校验）            │
│ 5. 使用 sendmmsg() + 轻微时间错峰（pacing）发送至各 RX，DSCP 标记 CS6/EF    │
└───────────────────────────────────────────────────────────────────────────┘
                                ▲  (读取最新在线 RX 端点快照)
┌───────────────────────────────┴───────────────────────────────────────────┐
│ [Thread 3: RX Manager & Clock Beacon 线程]  (普通线程，epoll / 定时轮询)    │
│ 1. 每 50ms 从 MasterClockAnchor 采样并广播/单播 ClockBeacon                 │
│ 2. 响应 RX 的 ClockPing → 立即回 ClockPong（尽量靠近网卡收包时间戳）         │
│ 3. 维护 RX 节点状态机（Offline → Registered → Buffering → Ready → Fault）  │
│ 4. 心跳超时检测（>500ms 无遥测 → 标记掉线并更新 RoutingSnapshot 停止发流）   │
│ 5. 执行安全动态换道：Mute旧声道 → 下发 AssignChannel → 等 Ready → PTS 恢复  │
│ 6. 汇总各 RX 丢包/FEC恢复/水位/相位误差/温度，供日志与后续 OSC/Studio 展示   │
└───────────────────────────────────────────────────────────────────────────┘
```

### 4.1 两种驱动模式（有线混合 vs 纯无线）

- **混合模式（存在至少 1 路有线输出，默认）**：`Thread 1` 由 PipeWire（MVP 阶段）或 ALSA TDM8 DMA（ARM SoC 阶段）的硬件回调驱动，有线 DAC 晶振即全系统唯一主时钟。
- **纯无线模式（0 路有线输出）**：`Thread 1` 由 Linux `timerfd`（`CLOCK_MONOTONIC`，每 4ms 触发一次）生成合成 `DeviceTiming`，驱动 `OutputCore::process` 与 `MasterClockAnchor`，其余线程零改动。

### 4.2 安全动态重分配状态机（对应 WAudio §3.1 & §12.3）

当用户将某个 RX 从 `SL` 改配为 `TFL`，或更改 `LINE / POWER` 模式时：
1. TX 构造新 `RoutingSnapshot`：先将该 RX 槽位 `muted = true`（若涉有线通道亦先 `muted = true`），等待至少 10 ms 完成软淡出。
2. TX 向 RX 发送 `Control::AssignChannel { device_id, logical_ch, output_mode, enable_at_pts: 0 }`（此时 RX 硬件保持静音、清空旧 Jitter Buffer、切换 LINE/POWER 路径并等待功放/DAC 稳定）。
3. RX 稳定后回复 `Control::Ready { device_id, assigned_ch }`。
4. TX 选定未来安全切换点 `target_pts = current_master_pos + wireless_lead_samples + 4800`（约 +100 ms），将新槽位 `muted = false` 生效并携带 `KEY_PTS_ENABLE` 标志通知 RX 在 `target_pts` 同步解除静音。

---

## 5. `waudio_proto` 二进制线协议规范

- **字节序**：全协议统一 **Little-Endian**。
- **UDP 端口约定**（可配置）：
  - `51000`：音频数据流（`AudioPacket` / `AudioFecPacket`），建议 Socket 设置 `IP_TOS = 0xB8`（DSCP EF，映射 Wi-Fi WMM `AC_VO` 队列）。
  - `51001`：时钟同步（`ClockBeacon` / `ClockPing` / `ClockPong`），高优先级。
  - `51002`：控制与遥测（`ControlPacket`）。

### 5.1 公共包头 `CommonHeader`（16 Bytes）

| 偏移 | 类型 | 字段 | 说明 |
| :---: | :--- | :--- | :--- |
| `0..2` | `u16` | `magic` | 固定 `0x5741`（ASCII `"WA"`） |
| `2` | `u8` | `version` | 协议版本，当前为 `1` |
| `3` | `u8` | `packet_type` | `1`=Audio，`2`=AudioFec，`3`=ClockBeacon，`4`=ClockPing，`5`=ClockPong，`6`=Control |
| `4..6` | `u16` | `flags` | `bit0`: MUTE，`bit1`: STREAM_RESET，`bit2`: ROUTE_CHANGE，`bit3`: KEY_PTS_ENABLE |
| `6..8` | `u16` | `payload_len` | 紧随扩展头之后的负载字节数 |
| `8..16` | `u64` | `session_id` | TX 进程每次启动生成的随机 64-bit ID（RX 用于识别 TX 重启） |

### 5.2 音频数据包 `AudioPacket`（`packet_type = 1`，扩展头 24 Bytes）

| 偏移 | 类型 | 字段 | 说明 |
| :---: | :--- | :--- | :--- |
| `16..24` | `u64` | `pts_samples` | 计划播放的全局主时钟绝对样本号 |
| `24..28` | `u32` | `seq` | 针对目标节点的单调递增包序号 |
| `28..32` | `u32` | `sample_rate` | 采样率（Hz，如 `48000`） |
| `32` | `u8` | `logical_ch` | 逻辑声道 ID（`0..11`） |
| `33` | `u8` | `sample_fmt` | `1`=PCM24_LE_PACKED（3B/sample，默认），`2`=PCM32_LE（4B），`3`=F32_LE（4B） |
| `34..36` | `u16` | `sample_count` | 本包样本数（默认 4ms @ 48kHz = `192`；支持 2ms = `96`） |
| `36..38` | `u16` | `fec_group_id` | 所属 FEC 组号（`0` 表示未开启 FEC） |
| `38` | `u8` | `fec_index` | 组内数据包索引 `0..fec_k-1` |
| `39` | `u8` | `fec_k` | 本组原始音频包总数 `K`（默认 `4`） |
| `40..` | `[u8]` | `payload` | `sample_count × bytes_per_sample` 字节 PCM 数据 |

> **带宽与 MTU 核算（默认 `4ms`、48 kHz、PCM24、`K=4` XOR FEC）**：
> - 单音频包总长：`16 + 24 + (192 × 3) = 616 Bytes`（远低于 1500B MTU，零 IP 分片）。
> - 单声道发包率：250 音频包/秒 + 62.5 FEC 包/秒 = **312.5 pps**。
> - 8 路无线合计：原始净荷 9.22 Mbps，含 FEC + 包头约 **12.5 Mbps**，总包率 **2500 pps**（相较 2ms 无 FEC 单播的 4000 pps 显著降低空口竞争，同时获得 16ms 窗口内任意单包无损恢复能力）。

### 5.3 前向纠错包 `AudioFecPacket`（`packet_type = 2`，扩展头 24 Bytes）

| 偏移 | 类型 | 字段 | 说明 |
| :---: | :--- | :--- | :--- |
| `16..24` | `u64` | `base_pts_samples` | 该 FEC 组第 0 个包的 `pts_samples` |
| `24..28` | `u32` | `base_seq` | 该 FEC 组第 0 个包的 `seq` |
| `28..32` | `u32` | `sample_rate` | 采样率 |
| `32` | `u8` | `logical_ch` | 逻辑声道 ID |
| `33` | `u8` | `sample_fmt` | 采样格式 |
| `34..36` | `u16` | `sample_count` | 每包样本数 |
| `36..38` | `u16` | `fec_group_id` | 所属 FEC 组号 |
| `38` | `u8` | `fec_k` | 本组涵盖的原始包数 `K` |
| `39` | `u8` | `reserved` | 保留 `0` |
| `40..` | `[u8]` | `xor_payload` | 组内 `K` 个原始包 `payload` 逐字节 XOR 结果 |

### 5.4 时钟同步包（`packet_type = 3, 4, 5`）

1. **`ClockBeacon`（`packet_type = 3`，TX 每 50ms 发出，扩展头 32 Bytes）**
   - `beacon_seq: u32`
   - `sample_rate: u32`
   - `master_sample_pos: u64`（采样瞬间的 $S_{\text{tx}}$）
   - `tx_mono_ns: u64`（采样瞬间的 TX `CLOCK_MONOTONIC`）
   - `wifi_tsf_us: u64`（若可用则填 AP 硬件 TSF 微秒值，否则填 `0`）

2. **`ClockPing`（`packet_type = 4`，RX 每 100ms 发给 TX，扩展头 16 Bytes）**
   - `ping_seq: u32`
   - `reserved: u32`
   - `rx_tx_time_ns: u64`（RX 发出时刻 $t_1$）

3. **`ClockPong`（`packet_type = 5`，TX 收到 Ping 立即回复，扩展头 40 Bytes）**
   - `ping_seq: u32`
   - `sample_rate: u32`
   - `rx_tx_time_ns: u64`（原样回传 $t_1$）
   - `tx_rx_time_ns: u64`（TX 收到 Ping 时刻 $t_2$）
   - `tx_tx_time_ns: u64`（TX 发出 Pong 时刻 $t_3$）
   - `tx_master_sample_pos_at_t2: u64`（通过 `MasterClockAnchor` 外推到 $t_2$ 瞬间的精确主样本号 $S_{\text{tx}}(t_2)$）

### 5.5 控制与遥测包 `ControlPacket`（`packet_type = 6`）

扩展头 12 Bytes（`cmd: u8`, `reserved: [u8; 3]`, `device_id: u64`）+ 定长命令体（或 JSON/CBOR，MVP 建议统一用固定二进制结构体以方便嵌入式直接复用）：

| `cmd` | 方向 | 名称 | 核心字段 |
| :---: | :---: | :--- | :--- |
| `1` | RX → TX | `Register` | `fw_ver`, `caps_flags`, `max_rate`, `supported_modes`, `audio_udp_port` |
| `2` | TX → RX | `AssignChannel` | `logical_ch`, `output_mode`, `target_jitter_ms`, `enable_at_pts` |
| `3` | RX → TX | `Ready` | `assigned_ch`, `buffered_samples` |
| `4` | TX → RX | `MuteControl` | `mute (bool)`, `at_pts` |
| `5` | RX → TX | `Telemetry` | `seq_lost`, `fec_recovered`, `jitter_us`, `buf_level_samples`, `phase_err_us`, `drift_ppm_x10`, `temp_c`, `amp_fault` |

---

## 6. 多 RX `< 0.1ms` 同步算法设计

### 6.1 时间对齐（计算任意 RX 本地时刻对应的 TX 主样本号）

- **模式 A（硬件 Wi-Fi TSF 可用，最终嵌入式首选）**：
  所有 RX 共享独立 AP 的硬件微秒时钟 `TSF_us`（节点间天然 `< 20 μs` 偏差）。RX 直接通过 `ClockBeacon` 建立线性映射：
  $$S_{\text{target}}(T_{\text{tsf}}) = S_{\text{beacon}} + (T_{\text{tsf}} - T_{\text{tsf\_beacon}}) \cdot \frac{f_s}{10^6}$$
- **模式 B（纯 UDP Min-RTT 滤波，Linux 模拟原型与通用回退）**：
  RX 维护过去 20 次 `ClockPing/Pong`（2 秒窗口）的观测记录，取 **最小往返时间** $\text{RTT}_{\min} = \min((t_4 - t_1) - (t_3 - t_2))$ 对应的记录（滤除 Wi-Fi 排队毛刺），得到单向延迟估计与偏移：
  $$t_{\text{tx}}(t_{\text{rx}}) = t_{\text{rx}} + \hat{\theta}, \quad S_{\text{target}}(t_{\text{rx}}) = S_{\text{tx}}(t_2) + (t_{\text{tx}}(t_{\text{rx}}) - t_2) \cdot \frac{f_s}{10^9}$$
  随后用时间常数 ~2 s 的一阶低通 / 线性回归平滑 $\hat{\theta}$ 与时钟斜率 $\hat{\alpha}$。

### 6.2 精确起播 + PI 采样时钟锁相

1. **起播对齐**：RX 缓冲达到安全水位（如 30 ms）后，在下一个 I2S/PipeWire 回调周期预测本周期第 0 帧实际出声时刻对应的 $S_{\text{target}}$，计算与队首包 `pts_samples` 的整数样本差，精确填充前导静音或跳过多余旧样本，使初始相位误差 $< 1$ sample（`20.8 μs`）。
2. **稳态锁相**：每个回调周期测量相位误差：
   $$e = S_{\text{read\_pos}} - S_{\text{target}}$$
   送入低带宽 PI 控制器（带宽 `0.05 ~ 0.1 Hz`，阻尼比 `0.707`），输出重采样率/时钟微调比：
   $$r = 1.0 + \text{clamp}(K_p \cdot e + K_i \int e\,dt,\ -100\text{ ppm},\ +100\text{ ppm})$$
   - 在 `waudio_rx_sim` 中直接喂给 Omniphony 现成的 `audio_rt::DriftResampler`；
   - 在未来硬件 RX 中，优先调硬件 APLL/小数分频器，无 APLL 时执行定点 ASRC。
3. **失步硬恢复**：当 $|e| > 240$ samples（5 ms）或连续欠载 > 3 周期时，立即执行 5 ms 淡出静音 → 触发故障标记 → 重新起播对齐 → 5 ms 淡入恢复，绝不做硬丢帧/插帧产生“咔哒”声。

---

## 7. Omniphony 现有模块配置与代码接入点

### 7.1 `config.yaml` 扩展格式

```yaml
render:
  output_backend: waudio
  speaker_layout: /path/to/layouts/7.1.4.yaml

waudio:
  bind_addr: "0.0.0.0"
  audio_port: 51000
  clock_port: 51001
  control_port: 51002
  packet_ms: 4
  fec_k: 4
  wireless_jitter_ms: 40
  wired_align_offset_ms: 0.0   # 额外有线硬件延迟微调（实测环回校准后填入）
  wired_device: null           # PipeWire target node.name；null 表示纯无线模式或默认设备
  wired_channels: 8
  routes:
    - { logical: FL,  target: wired,    channel: 0 }
    - { logical: FR,  target: wired,    channel: 1 }
    - { logical: C,   target: wired,    channel: 2 }
    - { logical: LFE, target: wired,    channel: 3 }
    - { logical: SL,  target: wireless, device_id: "0x0000000000000001", mode: power }
    - { logical: SR,  target: wireless, device_id: "0x0000000000000002", mode: power }
    - { logical: BL,  target: wireless, device_id: "0x0000000000000003", mode: power }
    - { logical: BR,  target: wireless, device_id: "0x0000000000000004", mode: power }
    - { logical: TFL, target: wireless, device_id: "0x0000000000000005", mode: power }
    - { logical: TFR, target: wireless, device_id: "0x0000000000000006", mode: power }
    - { logical: TBL, target: wireless, device_id: "0x0000000000000007", mode: power }
    - { logical: TBR, target: wireless, device_id: "0x0000000000000008", mode: power }
```

### 7.2 精确改动点索引

1. `omniphony-renderer/audio_output/src/control.rs`：
   - 保持 `RequestedAudioOutputConfig::output_backend` 接受 `"waudio"`；
   - 增加 `waudio_config_path: Option<String>`（或由 `config.yaml` 解析后传入）。
2. `omniphony-renderer/host_audio/src/options.rs`：
   - 在 `AUDIO_OUTPUT` 组把 `"waudio"` 加入 `output_backend` 允许列表，并暴露 `waudio_config`。
3. `omniphony-renderer/audio_output/src/sync_output/device.rs`：
   - 保持现有 `PipewireSyncOutput` / `CpalSyncOutput` 不变；
   - 提供 `WaudioSyncOutput` 并复用相同的 `is_streaming()` / `refusal()` 监控接口。
4. `omniphony-renderer/src/cli/sync_host/mod.rs`：
   - 在 `start_device()`（约 L1568）根据 `output_backend == Waudio` 分支启动 `WaudioSyncOutput`，并将已协商的 `OutputCore` 交给它驱动。

---

## 8. 分阶段实施路线图与验收标准

后续开发严格按以下 5 个里程碑推进，每一阶段均可独立编译、测试和验收：

| 阶段 | 核心交付物 | 量化验收标准 |
| :--- | :--- | :--- |
| **M1：线协议与 FEC 基石** | 新建 `waudio_proto` crate（全部报文结构、编解码、PCM24 打包、XOR FEC 恢复器） | `cargo test -p waudio_proto` 全部通过：往返编解码零拷贝/精确字节长、随机丢 1/4 包 100% 位精确恢复、越界/坏魔数安全拒绝 |
| **M2：TX 侧 WAudio 后端核心** | 在 `audio_output/src/sync_output/waudio/` 实现 `MasterClockAnchor`、`RoutingSnapshot`、`WiredAlignDelayBank`、`wireless_tx`、`rx_manager` 与 `WaudioSyncOutput`，并接入 `sync_host` | 1. 无硬件 RX 时，有线通道正常播放 `spatial-demo.wav` 且延迟对齐精确；<br>2. RT 路径通过无堆分配/无锁自检测试；<br>3. `orender --output-backend waudio` 正常发出符合协议的 UDP 音频包与 ClockBeacon |
| **M3：Linux 模拟 RX 与闭环同步** | 新建 `waudio_rx_sim`（UDP 收包 + FEC 恢复 + Min-RTT 时钟跟踪 + PTS Jitter Buffer + `DriftResampler` PI 锁相 + PipeWire 输出） | 本机环回与局域网 Wi-Fi 环境下：<br>1. 模拟 1~4 个 RX 节点同时运行 > 1 小时零欠载；<br>2. 脉冲对齐实测：多 RX 间稳态同步误差 **< 0.1 ms**，有线与无线对齐误差 **< 0.2 ms**；<br>3. 人为注入 5% 随机丢包无明显爆音/断流 |
| **M4：TrueHD 7.1.4 全链路联调** | 结合 `harletty-bridge` + PipeWire 虚拟 IEC 61937 Sink（或 `mpv-omniphony`）播放真实 TrueHD Atmos 7.1.4 电影 + Studio 3D 监控 + 房间 FIR 校正 | 1. 12 声道混合输出（有线+模拟无线）正确定位；<br>2. 切音轨/Seek/热重分配 RX 声道无爆音；<br>3. A/V Sync 自动补偿延迟，唇音同步正常 |
| **M5：嵌入式硬件移植准备** | 冻结 `waudio_proto` v1 C 头文件、补充 TSF 硬件时间接入接口、将 `wired_driver.rs` 扩展原生 ALSA TDM8（PCM3168A）支持 | 生成 C 头文件与 Rust 协议 ABI 测试一致；ARM64 (`aarch64-unknown-linux-gnu`) 交叉编译通过 |

---

## 9. 工程与合规补充约定

### 9.1 测试期无线路由器（AP 模式）调优基线
原型阶段可直接使用普通 5GHz Wi-Fi 路由器切换为 AP 模式，千兆有线连接 TX 主机：
- 仅开启 **5GHz** 独立专用 SSID，不接入日常手机/视频流量；
- 信道固定在 **5.8GHz 非 DFS 频段（149 / 153 / 157 / 161）**，初期频宽固定 **20MHz**；
- 开启 **WMM**（使音频 UDP 的 DSCP EF/CS6 映射至 `AC_VO` 队列），关闭节能/TWT 与自动跳频；
- 优先推荐可刷 **OpenWrt** 的 Wi-Fi 6 路由器（如 MT7981 / MT7986），便于后续实测空口队列、调整 MAC 最大重传次数及读取硬件 TSF。

### 9.2 开源协议与硬件量产边界
- `waudio_proto` 采用宽松协议（`MIT OR Apache-2.0`），零外部依赖；独立实现的 RX 硬件与嵌入式固件仅通过 UDP 线协议通信，不链接 Omniphony GPL 代码，可独立商业化量产。
- TX 侧基于 Omniphony 修改的部分遵循 `GPL-3.0-or-later` 开源发布。
- RX 硬件仅处理标准线性 PCM，不捆绑第三方杜比解码桥、不使用 Dolby / Atmos / TrueHD 商标。

### 9.3 开发环境分工
- **WSL2（Debian 13）**：承担 M1、M2 全部开发/编译/单元测试，以及 M3 协议与算法仿真。
- **原生 Linux 物理机**：承担 M3 真实 `< 0.1ms` 声卡环回与无线同步压测、M4 7.1.4 真机声卡播放、M5 ARM64/TDM8 硬件联调。

---

## 10. 实施进度日志

### 2026-11-29 — 环境准备 & 仓库 Fork
- 已在 GitHub Fork 仓库至 `https://github.com/zhang1yun1/Omniphony`（`origin` 指向 Fork，`upstream` 指向 `mgth/Omniphony`）。
- 创建开发分支 `feat/waudio`。
- WSL2（Debian 13 trixie, x86_64）工具链验证通过：`rustc 1.100.1`、`cargo 1.100.1`、`libpipewire-0.3 1.4.2`、`clang 19.1.7`。
- 建立基线设计文档 `docs/waudio-integration-design.md`。

### 2026-11-29 — M1：`waudio_proto` 线协议与 XOR FEC（✅ 已完成）
- 新增零依赖 crate `omniphony-renderer/waudio_proto`（`MIT OR Apache-2.0`）：
  - `src/lib.rs`：`CommonHeader`（16B）、`LogicalChannel`（12ch + 别名解析）、`SampleFormat`（PCM24 packed / PCM32 / F32 编解码与防溢出/NaN 保护）、`RxOutputMode`、`PacketType`、`flags`、`ProtoError`。
  - `src/audio.rs`：`AudioHeader`（24B）、`AudioFecHeader`（24B）、零拷贝 `decode_audio_packet` / `decode_audio_fec_packet`、`XorFecEncoder`（无堆分配增量 XOR）、`XorFecDecoder`（多组乱序单包无损恢复）。
  - `src/sync.rs`：`ClockBeacon`（48B）、`ClockPing`（32B）、`ClockPong`（56B）。
  - `src/control.rs`：`ControlPacket`（`Register`、`AssignChannel`、`Ready`、`MuteControl`、`Telemetry`）。
  - `tests/wire_tests.rs`：覆盖 4ms PCM24 精确 616B 线长验证、三格式边界/NaN 测试、全套时钟与控制报文往返、顺序/乱序单丢包 100% 恢复、双丢包防误恢复、包类型不匹配及损坏输入拒绝测试。
- 注册进 `omniphony-renderer/Cargo.toml` workspace。
- **验收结果**：
  - `cargo test -p waudio_proto`：7/7 全部通过（0 failed）。
  - `cargo clippy -p waudio_proto --all-targets -- -D warnings`：零警告通过。
- **下一步**：进入 **M2**，在 `audio_output/src/sync_output/waudio/` 实现 TX 侧混合输出后端（`MasterClockAnchor`、`RoutingSnapshot`、`WiredAlignDelayBank`、`wireless_tx`、`rx_manager`、`WaudioSyncOutput`）并接入 `host_audio` 与 `sync_host`。

### 2026-11-29 — M2：TX 侧 WAudio 混合输出后端与 `orender` 集成（✅ 已完成）
- 在 `omniphony-renderer/audio_output/src/sync_output/waudio/` 实现完整 TX 混合输出后端（零新增外部第三方 crate，全部复用 workspace 依赖）：
  - `config.rs`：`WaudioConfig` YAML 解析与校验（兼容独立配置或共享 `config.yaml` 的 `waudio:` 段）、`parse_device_id`、`build_initial_routing`。
  - `clock.rs`：Seqlock 无锁 `MasterClockAnchor`（RT 线程纯原子发布，非 RT 线程无撕裂快照与精确样本外推 `extrapolate_sample_pos`）。
  - `router.rs`：自研零依赖无锁三缓冲 `TripleBuffer<RoutingSnapshot>`、`WiredAlignDelayBank`（最高 250ms 有线对齐延迟 + 5ms 防爆音静音斜坡）、`WaudioRtProcessor`（RT 回调零分配/零锁/自动将对齐延迟累加至 `heard_delay_s` 以支持上游 A/V Sync）。
  - `rx_manager.rs`：RX 节点注册表、1.5s 心跳超时 watchdog、50ms `ClockBeacon` 发送、`ClockPing` → `ClockPong` 精确外推响应、以及 `Register` / `AssignChannel` / `Ready` / `Telemetry` 控制面状态机。
  - `wireless_tx.rs`：消费 `audio_rt::frame_ring` 12ch 逻辑总线与 `WirelessBatchMeta`，按 `packet_ms` 切片、PCM24/32/F32 编码、每槽位 `XorFecEncoder`、DSCP EF (`0xB8`) 高优先级 UDP 发包。
  - `wired_driver.rs`：Linux PipeWire `RT_PROCESS` 有线主时钟驱动（混合模式）+ `TimerDriver` 单调定时器主时钟驱动（纯无线 / 无声卡模式）。
  - `mod.rs`：`WaudioSyncOutput` 统一封装、`WaudioControlHandle` 与优雅停机。
- 接入 `omniphony-renderer` CLI（最小侵入，零破坏现有契约测试）：
  - `src/cli/command.rs`：新增 `OutputBackend::Waudio`（`--output-backend waudio`）与 `--waudio-config <PATH>`。
  - `src/cli/decode/session_run.rs` & `src/cli/sync_host/controls.rs` & `src/cli/sync_host/mod.rs`：新增 `OutputKind::Waudio` 与 `DeviceOutput::Waudio`，复用 `OutputCore` / `SourceTap` / `SyncTelemetry` 完整链路。
- **验收结果**：
  - `cargo test -p audio_output --test waudio_backend --test realtime_callbacks`：**8/8 通过**（精确验证 100/110 样本有线对齐延迟、Seqlock 外推精度、50,000 次三缓冲并发零撕裂、以及真实 UDP 闭环 Register → AssignChannel → Ready → Audio/FEC 收包 → ClockPing/Pong）。
  - `cargo test --bin orender`（75/75）、`--test host_parity`（3/3）、`--test file_render`（3/3）：全部通过，无回归。
  - `cargo test --test waudio_cli`：**1/1 通过**（真实启动 `orender` 加载 `reference_bridge` 渲染 `spatial-demo.wav` 为 7.1.4 并通过 WAudio 输出合法 PCM24 UDP 音频包 + XOR FEC 包）。
- **下一步**：进入 **M3**，新建 `waudio_rx_sim` crate（UDP 收包 + XOR FEC 恢复 + Min-RTT 时钟同步滤波 + PTS Jitter Buffer + `DriftResampler` PI 锁相），并做多节点闭环同步误差测试。

### 2026-11-29 — M3：`waudio_rx_sim` Linux 模拟 RX 端与闭环同步验证（✅ 已完成）
- 新增 crate `omniphony-renderer/waudio_rx_sim`（`MIT OR Apache-2.0`，同时提供库与 `waudio-rx-sim` CLI 可执行程序，零新增第三方依赖）：
  - `src/clock_sync.rs`：`ClockTracker` 支持模式 B（20 点滑动窗口 Min-RTT 滤波，5 μs 容差内优先取最新样本消除干净网络下的窗口滞后）与模式 A（`ClockBeacon` Wi-Fi 硬件 TSF 映射）。
  - `src/jitter_buf.rs`：`PtsJitterBuffer`（2 的幂次按绝对 `pts_samples` 标签索引，天然处理乱序/重复包，对未被 FEC 恢复的空洞执行尾样本指数衰减 PLC 防咔哒）。
  - `src/pll.rs`：`RxSyncEngine` 精确 PTS 起播对齐（`< 1` 采样点初始误差）+ 临界阻尼二阶 PI 伺服（`ζ = 0.707`，±300 ppm 限幅）+ 复用 `audio_rt::DriftResampler`（64-tap Kaiser windowed-sinc）+ 5ms 软斜坡静音保护与 >5ms 严重失步重锁。
  - `src/net.rs`：`RxNetThread` 完整实现 `Register → AssignChannel → Ready`、`AudioPacket`/`AudioFecPacket` 接收与 `XorFecDecoder` 恢复、100ms `ClockPing/Pong`、250ms `Telemetry` 回报 TX、以及 TX `session_id` 变更自动复位。
  - `src/playback.rs`：Linux PipeWire 实时播放输出（支持单声道与立体声镜像试听）+ 无头 `NullTimerPlayback`（支持注入任意 `--crystal-drift-ppm` 模拟晶振偏差）。
  - `src/main.rs`：`waudio-rx-sim` 命令行工具（可直接部署到局域网树莓派 / Linux 主机连接 5GHz AP 做真机实测）。
- **验收结果**：
  - `cargo test -p waudio_rx_sim`：**4/4 全部通过**：
    1. `clock_tracker_min_rtt_rejects_wifi_queue_spikes`：注入 5ms / 12ms 非对称 Wi-Fi 排队尖峰，Min-RTT 时间误差 **< 50 μs**。
    2. `pi_servo_locks_two_drifting_rx_nodes_within_100us_steady_state`：30 秒确定性异步物理时钟仿真，RX-A（+50 ppm）与 RX-B（-50 ppm，相差 100 ppm）稳态单点误差 **< 20 μs**、节点间同步误差 **< 30 μs**（远优于 `< 0.1 ms` 目标），PI 积分器精确收敛至 `-50 ppm` / `+50 ppm`，0 欠载、0 重锁。
    3. `packet_loss_recovered_via_xor_fec_without_jitter_underrun`：12.5% 丢包下经 XOR FEC 100% 位精确恢复，0 缺失采样。
    4. `live_tx_and_two_rx_sim_nodes_lock_and_report_telemetry_over_real_udp`：真实 `WaudioSyncOutput` TX + 2 个 `waudio_rx_sim`（+25 ppm / -25 ppm）经本机 UDP 自动注册、锁定并向 TX 持续上报遥测。
  - `cargo clippy -p waudio_rx_sim --no-deps --all-targets -- -D warnings`：**0 warnings**。
  - `cargo build -p waudio_rx_sim --bin waudio-rx-sim`：构建通过。
- **下一步**：进入 **M4**（7.1.4 完整示例配置、热重分配/故障恢复/多节点并发闭环测试、TrueHD + PipeWire 实机联调手册）与 **M5**（`waudio_proto` C 头文件生成 + Rust/C ABI 校验测试 + ARM64 交叉编译就绪）。

### 2026-11-29 — M4：7.1.4 全场景配置、8 节点并发与热切道/故障保护闭环（✅ 软件端已完成，待原生 Linux 真机实测）
- 补齐 TX 主动控制面下发与安全保护闭环：
  - `audio_output/src/sync_output/waudio/{rx_manager.rs, mod.rs}`：新增 `OutboundControl` 下发队列与 `WaudioControlHandle::{reassign_rx_channel, set_rx_mute}`；热切道时立即将旧槽位静音并下发 `AssignChannel`，待 RX 确认 `Ready` 后自动解除静音；收到 RX 上报 `amp_fault != 0` 时立即锁存 `RxNodeState::Fault`、静音路由槽位并回发 `MuteControl { mute: true }`。
  - `waudio_rx_sim/src/net.rs`：收到新声道 `AssignChannel` 时自动清空旧声道 `PtsJitterBuffer` 与 `XorFecDecoder` 并回复 `Ready`；支持 `amp_fault_code` 注入测试。
- 新增两套标准 7.1.4 安装配置模板：
  - `layouts/waudio-7.1.4-tv.yaml`（前置 FL/FR/C/LFE 走 TX 有线 4 路 DAC，环绕与 4 天空走 8 个无线 RX）。
  - `layouts/waudio-7.1.4-projector.yaml`（后环绕与后天空走 TX 有线 4 路 DAC，前置/LFE/侧环绕/前天空走 8 个无线 RX）。
- 新增实机联调与校准手册：`docs/waudio-714-bringup-guide.md`（覆盖 5GHz AP 调优、Pro Audio 声卡、`harletty-bridge` TrueHD 解码、Kodi/mpv PipeWire 虚拟 Sink、`waudio-rx-sim` 局域网联调与双通道脉冲环回校准步骤）。
- **验收结果**：
  - `cargo test -p waudio_rx_sim --test full_714_scenarios`：**3/3 通过**（TV/Projector 配置 12 声道完整覆盖；8 个无线 RX 并发锁相 0 TX overrun；热切道 `SL → TFL (Line)` 与 `amp_fault` 双向静音闭环通过）。
  - `cargo test -p waudio_rx_sim --test closed_loop_sync`（4/4）、`cargo test -p audio_output --test waudio_backend`（4/4）、`cargo test --test waudio_cli`（1/1）：全部通过。
  - `cargo clippy -p waudio_rx_sim --no-deps --all-targets -- -D warnings`：0 warnings。
- **下一步**：进入 **M5**，冻结 `waudio_proto` v1 C99 嵌入式头文件（`waudio_proto/include/waudio_proto.h`），编写 Rust ↔ C（`gcc` 编译运行）跨语言 ABI 与编解码一致性测试，并补齐 ARM64 交叉编译说明。

### 2026-11-29 — M5：嵌入式 C99 协议头文件与跨语言 ABI 验证（✅ 软件端已完成）
- 新增嵌入式独立头文件 `omniphony-renderer/waudio_proto/include/waudio_proto.h`（`MIT OR Apache-2.0`，C99/C++11 兼容，零外部依赖、零堆分配、`memcpy` 未对齐安全访问）：
  - 定义 v1 全套 packed 报文结构体，并附 12 条编译期 `_Static_assert` / `static_assert` 精确字节尺寸校验；
  - 提供全套收发辅助内联函数及零浮点 `waudio_pcm24_to_i32()` 符号扩展转换，可直接集成进 ESP32-C5 / Cortex-M / RISC-V 固件。
- 新增跨语言 ABI 自动化测试 `omniphony-renderer/waudio_proto/tests/c_abi_interop.rs`：
  - 测试中实时调用 `gcc -std=c11 -Wall -Wextra -Werror` 编译 C11 验证器，完成 **Rust → C**（Audio / AudioFec / PCM24 / ClockBeacon / ClockPong / AssignChannel）与 **C → Rust**（ClockPing / Register / Ready / Telemetry）双向字节级精确校验。
- 在 `docs/waudio-714-bringup-guide.md` 补充 §5 嵌入式 RX 固件接入与 ARM64 SoC / TDM8 移植指引。
- **验收结果**：
  - `cargo test -p waudio_proto`：**8/8 全部通过**（含 `c99_header_matches_rust_wire_format_bidirectionally`）。
  - `g++ -std=c++17 -Wall -Wextra -Werror` 头文件编译校验：**0 warnings**。
  - `cargo clippy -p waudio_proto --all-targets -- -D warnings`：**0 warnings**。
- **当前总状态**：M1–M5 全部软件基线、协议、TX 混合后端、RX 模拟端、7.1.4 配置与跨语言 C ABI 已全部落地并通过自动化验证，待在原生 Linux 物理机 + 5GHz AP + 多声道声卡/硬件 RX 上开展真实声学与 RF 实测。

### 2026-11-30 — 物理机原生环境部署与方案 A 真实 5GHz Wi-Fi 6 空口首测（✅ 已完成）
- **测试物理机**（`192.168.31.37`，Debian 13 trixie `x86_64`，`6.12.118 PREEMPT_DYNAMIC`，12 核 / 15 GiB，Intel Wi-Fi 6 AX200 连 `Xiaomi_C336_5G` 5220 MHz 信道 44，Intel PCH `ALC269VC` 声卡）：
  - 补装 `git`、`build-essential`、`pipewire`、`pipewire-audio`、`pipewire-pulse`、`wireplumber`、`alsa-utils`；启用 `aguan` 用户 `linger` 并启动 PipeWire 1.4.2 + WirePlumber 0.5.8。
  - 原生 release 编译 `/opt/Omniphony/omniphony-renderer/target/release/{orender, waudio-rx-sim, libreference_bridge.so}`，并通过 `waudio_proto` 全套 8 个测试（含 C11 ABI 双向校验）。
- **关键无线实测发现 1：AX200 `power_save` 对延迟抖动的决定性影响**
  - 默认 `power_save on`：ping RTT `min=30.3 ms / avg=71.8 ms / max=110.7 ms / mdev=27.8 ms`；
  - 执行 `iw dev wlp4s0 set power_save off` 后：ping RTT `min=4.6 ms / avg=5.9 ms / max=6.7 ms / mdev=0.58 ms`（**抖动降低 48 倍**，生产/原型 RX 固件必须禁用 Wi-Fi 节能模式）。
- **方案 A 跨机真 5GHz Wi-Fi 6 实测与锁相环调优**（开发机 `192.168.31.219` TX `orender --output-backend waudio` → 经小米路由 5GHz Wi-Fi 6 空口 → 物理机 `192.168.31.37` `waudio-rx-sim` 实驱 PipeWire `ALC269VC` 声卡播放 7.1.4 渲染流）：
  - **Run #1（初始参数：0.35 Hz PI + 原始 `mono_now_ns()`）**：16 秒 4001/4001 包 `lost=0`、`realigns=0`（成功抗住 42 ms 突发 Wi-Fi 尖峰），但因观测调度抖动被高带宽 `kp` 放大，`drift` 频繁触及 `±300 ppm` 限幅，`phase_err` 波动 `±484 μs`。
  - **针对性代码优化**：
    1. `waudio_rx_sim/src/playback.rs`：PipeWire 回调改用驱动 DLL 平滑后的 `pw_time.now` 替代毛躁的 `mono_now_ns()`；
    2. `audio_output/src/sync_output/waudio/{router.rs, wired_driver.rs}`：TX `MasterClockAnchor` 优先采用驱动平滑时间戳 `timing.t_s`（且 `TimerDriver` 发布理想周期单调时间戳），消除 TX 线程唤醒抖动泄漏；
    3. `waudio_rx_sim/src/{pll.rs, clock_sync.rs}`：将默认 PI 环路带宽调整至 `0.08 Hz`、`ClockTracker::smooth_alpha` 调整至 `0.05`。
  - **Run #2（优化后复测，18 秒 4500/4500 包）**：
    - `lost=0`（0% 丢包）、`realigns=0`、`buf ≈ 1820~2020 smp`（稳定在 38~42 ms）；
    - `drift` 彻底脱离 ±300 ppm 限幅，平滑收敛在 `-60 ~ +56 ppm` 区间；
    - 稳态中后段（共享家用路由器 `rtt_jitter = 2.6~5.9 ms` 条件下）`phase_err` 收敛至 **`-17.4 μs ~ +64.2 μs`**（末帧 `+4.1 μs`），已达到 `< 0.1 ms` 工程验收量级。
- **下一步**：可在原生物理机部署 `harletty-bridge` 进行 TrueHD 7.1.4 真实电影播放，或在局域网挂载多台 RX / 专用 5GHz AP 进行双通道脉冲声卡环回校准。

### 2026-11-30 — TrueHD 真实电影全链路 5GHz Wi-Fi 6 双 RX 实测（✅ 已完成）
- **解码桥部署**：下载并部署 `harletty/harletty-bridge v0.9.0`（`libharletty_dolby_bridge.so`、`libharletty_dts_bridge.so`、`libharletty_iamf_bridge.so`）至开发机 `~/.local/share/omniphony/lib/` 与物理机 `/usr/lib/orender/`（及 `/home/aguan/.local/share/omniphony/lib/`），两端 `orender check-bridges` 均成功加载全部 3 族解码桥（`bridge_api 0.6.x`）。
- **真实 TrueHD 片源**：从蓝光原盘演示片 `TRUEHD-宝莱坞双雄之战：摩托车追逐.m2ts`（`stream 1`: 48 kHz 7.1 TrueHD，Dialnorm `-20 dBFS`）抽取 17 MB 裸 `.thd` 流。
- **端到端真机无线链路**：开发机 TX（`orender` + `harletty-dolby-bridge 0.9.0` + 7.1.4 12 声道 VBAP + `WaudioSyncOutput` 4ms PCM24 + K=4 XOR FEC）→ 小米 5GHz 路由器 → 物理机 `192.168.31.37`（AX200 `wlp4s0` 并发运行 **RX-1 `FL` 实驱 PipeWire `ALC269VC` 声卡** + **RX-2 `C` 中置监控**），连续 20 秒共计 10,000 个音频包实测结果：
  - **RX-1（`FL` → 物理机声卡实时播放）**：`rx_pkts=5001`、`lost=0`、**`fec_rec=1`（真实空口丢包被 XOR FEC 瞬间无感恢复）**、`realigns=0`；在共享家用路由器出现 `65.5 ms` RTT 拥塞尖峰（`rtt_jitter=65535us`）时，Min-RTT 滤波器成功免疫，稳态 `phase_err` 保持在 **`-58 μs ~ +57 μs`**（最低 `+6.1 μs`）。
  - **RX-2（`C` → 同链路并发监控）**：`rx_pkts=4999`、`lost=0`、`realigns=0`，稳态 `phase_err` 保持在 **`+32.8 μs ~ +92.5 μs`**。
  - **双节点间稳态同步误差**：实测约 `10 ~ 65 μs`（满足 WAudio `< 0.1 ms` 工程验收目标）。
- **结论**：软件侧从 **TrueHD 软解 → 7.1.4 空间渲染 → WAudio 4ms/FEC 无线传输 → 多 RX 亚 0.1ms 锁相 → 物理声卡真实出声** 已在真实 5GHz Wi-Fi 6 空口上全链路闭环验证成功。

### 2026-12-01 — 独立 5.8GHz AP 音频专网与 ARM64 CoreELEC 真实嵌入式 RX 实测（✅ 已完成）
- **物理机 TX 专用 AP 网络部署**（`192.168.31.37`）：
  - `enp3s0`（有线直连专用 5.8GHz AP 路由器 `waudio_rx`，信道 149 / 5745 MHz）配置静态专网 `10.77.0.1/24`（`never-default yes`，不影响 `wlp4s0` 管理与外网）；
  - 启用仅绑定 `enp3s0` 的 `dnsmasq` DHCP（`10.77.0.100–200`，不下发默认网关/DNS）；
  - 持久化 `waudio-wifi-no-powersave.service` 开机关闭 `wlp4s0` Wi-Fi 节能。
- **`waudio_rx_sim` 无 PipeWire 嵌入式适配与 ARM64 静态交叉编译**：
  - `waudio_rx_sim/Cargo.toml`：将 `pipewire` 改为可选 feature（`default = ["pipewire"]`），支持 `--no-default-features` 零系统库依赖交叉编译；
  - `waudio_rx_sim/src/{playback.rs, main.rs}`：新增 `--stdout-pcm`（按时钟节拍输出 S16LE RAW PCM 到 `stdout`，可直接管道对接 ALSA `aplay`）；
  - 使用 `RUSTFLAGS="-C linker=rust-lld -C linker-flavor=ld.lld"` 构建纯静态 `aarch64-unknown-linux-musl` 二进制（2.9 MB，零外部依赖）部署至 CoreELEC Amlogic ARM64 盒子 `/storage/waudio-rx-sim`。
- **专用 5.8GHz AP 零干扰 TrueHD 真机实测**（物理机 TX `10.77.0.1` `orender` + `harletty-dolby-bridge 0.9.0` 渲染 `test_truehd.thd` → 独立 AP `waudio_rx` 5745 MHz → CoreELEC ARM64 盒子 `10.77.0.175` 并发运行 **RX-1 `FL` 经 `aplay` 直推 HDMI 电视出声** + **RX-2 `C` 中置监控**，22 秒共计 10,998 包）：
  - **空口 RTT 抖动**：由共享家用路由的 `20~65.5 ms` 降至 **`1.2 ~ 2.9 ms`**，零拥塞尖峰；
  - **丢包与重锁**：RX-1 `5499` 包 + RX-2 `5499` 包，**`lost=0`、`fec_rec=0`、`realigns=0`**；
  - **稳态相位误差（t = 14–22 s）**：
    - RX-1（`FL` → HDMI 电视）：**`-34.9 μs ~ +20.1 μs`**（最低 **`+0.8 μs`**）；
    - RX-2（`C` → 监控）：**`-16.6 μs ~ +74.3 μs`**（最低 **`+2.0 μs`**）；
    - **双节点间稳态差**：实测 **`1.2 μs ~ 26.7 μs`**（远优于 WAudio `< 0.1 ms` 工程目标），PI 环路自动锁定物理机与 Amlogic 盒子间真实晶振频偏（`~ -50 ppm`）。
- **结论**：独立 5.8GHz AP + ARM64 无线 RX 的实测表现已全面超越架构设计一阶段验收指标，验证了 WAudio 无线同步方案的工程可行性。

### 2026-12-01 — 交互式混合/无线真机听音测试脚本（`scripts/waudio-lab-test.sh`）
- 新增可执行脚本 `scripts/waudio-lab-test.sh`，一键联动物理机 TX（`192.168.31.37` / `10.77.0.1`）与 CoreELEC ARM64 RX（`192.168.31.240` / `10.77.0.175`）：
  - 支持 `--mode hybrid`（物理机 PipeWire 有线 DAC 作为 Audio Master Clock 输出指定声道 + CoreELEC 电视无线输出）与 `--mode wireless`（纯无线）；
  - 支持自由配置 `--wired-channels`、`--wired-device`、`--rx-channel`、`--rx-extra`（附加监控节点）、`--align-offset-ms`（有线对齐无线延迟微调）、`--jitter-ms`、`--fec-k`、`--input`（自动识别 `.thd`/`.wav` 及 `.mkv`/`.m2ts` 实时 ffmpeg 解封装）与 `--seconds`（含 `Ctrl+C` 双端优雅清理）。
- **真机混合模式冒烟实测**（`--mode hybrid --wired-channels FL,FR --rx-channel FL --seconds 10`）：
  - 物理机 PipeWire 有线 2ch 硬件主时钟 + CoreELEC HDMI 电视无线 `FL` 同步启动，10 秒 `2497` 包 `lost=0`、`realigns=0`，退出自动清理零残留进程。
  - **CoreELEC Amlogic AUGE ALSA 路由踩坑记录**：`AML-AUGESOUND.conf` 中 `hdmi:CARD=AMLAUGESOUND,DEV=0` 指向 `device 0`（`SPDIF-B-dummy`，供直通透传用），而当前 `HDMITX Audio Source Select = Tdm_C` 实际由 `surround71:CARD=AMLAUGESOUND,DEV=0`（`device 3` → `i2s2hdmi`）向电视输出 PCM；已将脚本默认 `--rx-alsa` 修正为 `surround71:CARD=AMLAUGESOUND,DEV=0` 并通过 `dmesg` 确认 `hdmitx_audio_notify_callback` 正常触发。

### 2026-12-01 — 三机联动实测（物理机有线 TX + 两台独立 CoreELEC ARM64 无线 RX）
- **新增第二台物理无线 RX 盒子**：`root@192.168.1.3`（Amlogic `4.9.269 aarch64` 内核），无线 `wlan0` 接入 `waudio_rx` 5.8GHz AP 自动获取 `10.77.0.104/24`（信号 `-27 dBm`，`780/866 Mbps`，`Power save: off`，ping `min=2.47 ms / avg=3.69 ms`），成功部署纯静态 `aarch64-unknown-linux-musl` 版 `/storage/waudio-rx-sim`（跨 4.9 / 5.15 内核零依赖通用）。
- **升级 `scripts/waudio-lab-test.sh` 支持双物理无线 RX 并发联动**：
  - 新增 `--rx2-channel`、`--rx2-ssh`（默认 `root@192.168.1.3`）、`--rx2-ap-ip`（默认 `10.77.0.104`）、`--rx2-alsa`（默认 `hdmi:CARD=AMLAUGESOUND,DEV=0`，3.5mm 模拟口可用 `default:CARD=AMLAUGESOUND`）；
  - 并行打印带 `[RX1:<ch>]` / `[RX2:<ch>]` 前缀的实时同步日志，`Ctrl+C` 一键清理三台主机全部进程。
- **三机真机实测结果**（物理机有线 `FL,FR` + 盒子 1 无线 `FL` + 盒子 2 无线 `FR`，16 秒真实 TrueHD）：
  - RX-1 (`10.77.0.175`, 5.15 内核)：`4000` 包，`lost=0`、`fec_rec=0`、`realigns=0`；
  - RX-2 (`10.77.0.104`, 4.9 内核)：`3995` 包，`lost=0`、`fec_rec=0`、`realigns=0`；
  - 两台完全独立物理无线盒子的跨机稳态相位差低至 **`9.3 ~ 22.9 μs`**（`< 0.1 ms` 验收目标）。

