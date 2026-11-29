/**
 * @file waudio_proto.h
 * @brief WAudio v1 binary wire protocol — standalone C99/C++11 header for
 *        embedded RX firmware (ESP32-C5, ARM Cortex-M, RISC-V, Linux ARM).
 *
 * License: MIT OR Apache-2.0
 *
 * Wire format conventions:
 *  - All multi-byte integers are Little-Endian.
 *  - Every packet starts with a 16-byte `waudio_common_header_t`.
 *  - Helper functions use `memcpy` for unaligned-safe access on strict-alignment
 *    MCUs (e.g. RISC-V without unaligned load/store support).
 *  - Zero heap allocation, zero OS dependencies.
 */

#ifndef WAUDIO_PROTO_H
#define WAUDIO_PROTO_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ── Protocol constants ───────────────────────────────────────────────── */

#define WAUDIO_MAGIC                ((uint16_t)0x5741u) /* "WA" LE */
#define WAUDIO_PROTOCOL_VERSION     ((uint8_t)1u)

#define WAUDIO_DEFAULT_AUDIO_PORT   ((uint16_t)51000u)
#define WAUDIO_DEFAULT_CLOCK_PORT   ((uint16_t)51001u)
#define WAUDIO_DEFAULT_CONTROL_PORT ((uint16_t)51002u)

#define WAUDIO_LOGICAL_CHANNELS     12u
#define WAUDIO_MAX_FEC_K            16u

#define WAUDIO_COMMON_HEADER_LEN    16u
#define WAUDIO_AUDIO_HEADER_LEN     24u
#define WAUDIO_AUDIO_PKT_HDR_LEN    (WAUDIO_COMMON_HEADER_LEN + WAUDIO_AUDIO_HEADER_LEN)
#define WAUDIO_CLOCK_BEACON_LEN     (WAUDIO_COMMON_HEADER_LEN + 32u)
#define WAUDIO_CLOCK_PING_LEN       (WAUDIO_COMMON_HEADER_LEN + 16u)
#define WAUDIO_CLOCK_PONG_LEN       (WAUDIO_COMMON_HEADER_LEN + 40u)
#define WAUDIO_CTRL_SUBHDR_LEN      12u

/* CommonHeader::flags bitmask */
#define WAUDIO_FLAG_MUTE            ((uint16_t)(1u << 0))
#define WAUDIO_FLAG_STREAM_RESET    ((uint16_t)(1u << 1))
#define WAUDIO_FLAG_ROUTE_CHANGE    ((uint16_t)(1u << 2))
#define WAUDIO_FLAG_KEY_PTS_ENABLE  ((uint16_t)(1u << 3))

/* PacketType discriminator */
typedef enum {
    WAUDIO_PKT_AUDIO        = 1,
    WAUDIO_PKT_AUDIO_FEC    = 2,
    WAUDIO_PKT_CLOCK_BEACON = 3,
    WAUDIO_PKT_CLOCK_PING   = 4,
    WAUDIO_PKT_CLOCK_PONG   = 5,
    WAUDIO_PKT_CONTROL      = 6
} waudio_packet_type_t;

/* LogicalChannel ID (matches layouts/7.1.4.yaml order) */
typedef enum {
    WAUDIO_CH_FL  = 0,
    WAUDIO_CH_FR  = 1,
    WAUDIO_CH_C   = 2,
    WAUDIO_CH_LFE = 3,
    WAUDIO_CH_BL  = 4,  /* SBL */
    WAUDIO_CH_BR  = 5,  /* SBR */
    WAUDIO_CH_SL  = 6,
    WAUDIO_CH_SR  = 7,
    WAUDIO_CH_TFL = 8,
    WAUDIO_CH_TFR = 9,
    WAUDIO_CH_TBL = 10,
    WAUDIO_CH_TBR = 11
} waudio_logical_channel_t;

/* RxOutputMode */
typedef enum {
    WAUDIO_MODE_LINE  = 0,
    WAUDIO_MODE_POWER = 1
} waudio_rx_output_mode_t;

/* SampleFormat */
typedef enum {
    WAUDIO_FMT_PCM24_LE_PACKED = 1, /* 3 bytes/sample */
    WAUDIO_FMT_PCM32_LE        = 2, /* 4 bytes/sample */
    WAUDIO_FMT_F32_LE          = 3  /* 4 bytes/sample */
} waudio_sample_format_t;

/* Control command IDs */
typedef enum {
    WAUDIO_CMD_REGISTER       = 1,
    WAUDIO_CMD_ASSIGN_CHANNEL = 2,
    WAUDIO_CMD_READY          = 3,
    WAUDIO_CMD_MUTE_CONTROL   = 4,
    WAUDIO_CMD_TELEMETRY      = 5
} waudio_control_cmd_t;

/* ── Packed wire structs (Little-Endian) ──────────────────────────────── */

#if defined(__GNUC__) || defined(__clang__)
#define WAUDIO_PACKED __attribute__((packed))
#else
#define WAUDIO_PACKED
#endif

typedef struct WAUDIO_PACKED {
    uint16_t magic;
    uint8_t  version;
    uint8_t  packet_type;
    uint16_t flags;
    uint16_t payload_len;
    uint64_t session_id;
} waudio_common_header_t;

typedef struct WAUDIO_PACKED {
    uint64_t pts_samples;
    uint32_t seq;
    uint32_t sample_rate;
    uint8_t  logical_ch;
    uint8_t  sample_fmt;
    uint16_t sample_count;
    uint16_t fec_group_id;
    uint8_t  fec_index;
    uint8_t  fec_k;
} waudio_audio_header_t;

typedef struct WAUDIO_PACKED {
    uint64_t base_pts_samples;
    uint32_t base_seq;
    uint32_t sample_rate;
    uint8_t  logical_ch;
    uint8_t  sample_fmt;
    uint16_t sample_count;
    uint16_t fec_group_id;
    uint8_t  fec_k;
    uint8_t  reserved;
} waudio_audio_fec_header_t;

typedef struct WAUDIO_PACKED {
    uint32_t beacon_seq;
    uint32_t sample_rate;
    uint64_t master_sample_pos;
    uint64_t tx_mono_ns;
    uint64_t wifi_tsf_us;
} waudio_clock_beacon_body_t;

typedef struct WAUDIO_PACKED {
    uint32_t ping_seq;
    uint32_t reserved;
    uint64_t rx_tx_time_ns;
} waudio_clock_ping_body_t;

typedef struct WAUDIO_PACKED {
    uint32_t ping_seq;
    uint32_t sample_rate;
    uint64_t rx_tx_time_ns;
    uint64_t tx_rx_time_ns;
    uint64_t tx_tx_time_ns;
    uint64_t tx_master_sample_pos_at_t2;
} waudio_clock_pong_body_t;

typedef struct WAUDIO_PACKED {
    uint8_t  cmd;
    uint8_t  reserved[3];
    uint64_t device_id;
} waudio_control_subheader_t;

typedef struct WAUDIO_PACKED {
    uint32_t fw_ver;
    uint32_t caps_flags;
    uint32_t max_rate;
    uint8_t  supported_modes;
    uint8_t  reserved;
    uint16_t audio_udp_port;
} waudio_ctrl_register_body_t;

typedef struct WAUDIO_PACKED {
    uint8_t  logical_ch;
    uint8_t  output_mode;
    uint16_t target_jitter_ms;
    uint64_t enable_at_pts;
} waudio_ctrl_assign_body_t;

typedef struct WAUDIO_PACKED {
    uint8_t  assigned_ch;
    uint8_t  reserved[3];
    uint32_t buffered_samples;
} waudio_ctrl_ready_body_t;

typedef struct WAUDIO_PACKED {
    uint8_t  mute;
    uint8_t  reserved[3];
    uint64_t at_pts;
} waudio_ctrl_mute_body_t;

typedef struct WAUDIO_PACKED {
    uint32_t seq_lost;
    uint32_t fec_recovered;
    uint16_t jitter_us;
    uint16_t buf_level_samples;
    int16_t  phase_err_us;
    int16_t  drift_ppm_x10;
    int8_t   temp_c;
    uint8_t  amp_fault;
    uint8_t  reserved[2];
} waudio_ctrl_telemetry_body_t;

/* Compile-time ABI size assertions */
#if defined(__cplusplus) && __cplusplus >= 201103L
#define WAUDIO_STATIC_ASSERT(cond, msg) static_assert((cond), msg)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#define WAUDIO_STATIC_ASSERT(cond, msg) _Static_assert((cond), msg)
#else
#define WAUDIO_STATIC_ASSERT(cond, msg)
#endif

WAUDIO_STATIC_ASSERT(sizeof(waudio_common_header_t)      == 16, "common header must be 16 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_audio_header_t)       == 24, "audio header must be 24 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_audio_fec_header_t)   == 24, "audio fec header must be 24 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_clock_beacon_body_t)  == 32, "clock beacon body must be 32 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_clock_ping_body_t)    == 16, "clock ping body must be 16 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_clock_pong_body_t)    == 40, "clock pong body must be 40 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_control_subheader_t)  == 12, "control subheader must be 12 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_ctrl_register_body_t) == 16, "register body must be 16 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_ctrl_assign_body_t)   == 12, "assign body must be 12 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_ctrl_ready_body_t)    == 8,  "ready body must be 8 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_ctrl_mute_body_t)     == 12, "mute body must be 12 bytes");
WAUDIO_STATIC_ASSERT(sizeof(waudio_ctrl_telemetry_body_t)== 20, "telemetry body must be 20 bytes");

/* ── Inline unaligned-safe helpers (Little-Endian hosts) ──────────────── */

static inline size_t waudio_bytes_per_sample(uint8_t fmt) {
    switch (fmt) {
        case WAUDIO_FMT_PCM24_LE_PACKED: return 3u;
        case WAUDIO_FMT_PCM32_LE:        return 4u;
        case WAUDIO_FMT_F32_LE:          return 4u;
        default:                         return 0u;
    }
}

/**
 * Sign-extend one packed 24-bit little-endian sample into a 32-bit signed int
 * (`[-8388608, +8388607]`). For 32-bit I2S MSB-aligned DMA slots, shift left by 8.
 */
static inline int32_t waudio_pcm24_to_i32(const uint8_t p[3]) {
    uint32_t raw = ((uint32_t)p[0])
                 | ((uint32_t)p[1] << 8)
                 | ((uint32_t)p[2] << 16);
    if (raw & 0x00800000u) {
        raw |= 0xFF000000u;
    }
    return (int32_t)raw;
}

static inline int waudio_parse_common_header(
    const uint8_t *buf,
    size_t len,
    waudio_common_header_t *out
) {
    if (len < WAUDIO_COMMON_HEADER_LEN) {
        return -1;
    }
    memcpy(out, buf, sizeof(*out));
    if (out->magic != WAUDIO_MAGIC || out->version != WAUDIO_PROTOCOL_VERSION) {
        return -2;
    }
    return 0;
}

static inline int waudio_parse_audio_packet(
    const uint8_t *buf,
    size_t len,
    waudio_common_header_t *common_out,
    waudio_audio_header_t *hdr_out,
    const uint8_t **payload_out
) {
    if (waudio_parse_common_header(buf, len, common_out) != 0) {
        return -1;
    }
    if (common_out->packet_type != WAUDIO_PKT_AUDIO || len < WAUDIO_AUDIO_PKT_HDR_LEN) {
        return -2;
    }
    memcpy(hdr_out, buf + WAUDIO_COMMON_HEADER_LEN, sizeof(*hdr_out));
    size_t bps = waudio_bytes_per_sample(hdr_out->sample_fmt);
    if (bps == 0u || hdr_out->logical_ch >= WAUDIO_LOGICAL_CHANNELS) {
        return -3;
    }
    size_t expected = (size_t)hdr_out->sample_count * bps;
    if ((size_t)common_out->payload_len != expected ||
        len < WAUDIO_AUDIO_PKT_HDR_LEN + expected) {
        return -4;
    }
    *payload_out = buf + WAUDIO_AUDIO_PKT_HDR_LEN;
    return 0;
}

static inline int waudio_parse_audio_fec_packet(
    const uint8_t *buf,
    size_t len,
    waudio_common_header_t *common_out,
    waudio_audio_fec_header_t *hdr_out,
    const uint8_t **xor_payload_out
) {
    if (waudio_parse_common_header(buf, len, common_out) != 0) {
        return -1;
    }
    if (common_out->packet_type != WAUDIO_PKT_AUDIO_FEC || len < WAUDIO_AUDIO_PKT_HDR_LEN) {
        return -2;
    }
    memcpy(hdr_out, buf + WAUDIO_COMMON_HEADER_LEN, sizeof(*hdr_out));
    size_t bps = waudio_bytes_per_sample(hdr_out->sample_fmt);
    if (bps == 0u || hdr_out->logical_ch >= WAUDIO_LOGICAL_CHANNELS ||
        hdr_out->fec_k == 0u || hdr_out->fec_k > WAUDIO_MAX_FEC_K) {
        return -3;
    }
    size_t expected = (size_t)hdr_out->sample_count * bps;
    if ((size_t)common_out->payload_len != expected ||
        len < WAUDIO_AUDIO_PKT_HDR_LEN + expected) {
        return -4;
    }
    *xor_payload_out = buf + WAUDIO_AUDIO_PKT_HDR_LEN;
    return 0;
}

static inline int waudio_parse_clock_beacon(
    const uint8_t *buf,
    size_t len,
    waudio_common_header_t *common_out,
    waudio_clock_beacon_body_t *body_out
) {
    if (waudio_parse_common_header(buf, len, common_out) != 0) {
        return -1;
    }
    if (common_out->packet_type != WAUDIO_PKT_CLOCK_BEACON ||
        common_out->payload_len != sizeof(*body_out) ||
        len < WAUDIO_CLOCK_BEACON_LEN) {
        return -2;
    }
    memcpy(body_out, buf + WAUDIO_COMMON_HEADER_LEN, sizeof(*body_out));
    return 0;
}

static inline size_t waudio_encode_clock_ping(
    uint64_t session_id,
    uint32_t ping_seq,
    uint64_t rx_tx_time_ns,
    uint8_t *dst,
    size_t cap
) {
    if (cap < WAUDIO_CLOCK_PING_LEN) {
        return 0;
    }
    waudio_common_header_t common = {
        WAUDIO_MAGIC,
        WAUDIO_PROTOCOL_VERSION,
        WAUDIO_PKT_CLOCK_PING,
        0,
        (uint16_t)sizeof(waudio_clock_ping_body_t),
        session_id
    };
    waudio_clock_ping_body_t body = { ping_seq, 0, rx_tx_time_ns };
    memcpy(dst, &common, sizeof(common));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN, &body, sizeof(body));
    return WAUDIO_CLOCK_PING_LEN;
}

static inline int waudio_parse_clock_pong(
    const uint8_t *buf,
    size_t len,
    waudio_common_header_t *common_out,
    waudio_clock_pong_body_t *body_out
) {
    if (waudio_parse_common_header(buf, len, common_out) != 0) {
        return -1;
    }
    if (common_out->packet_type != WAUDIO_PKT_CLOCK_PONG ||
        common_out->payload_len != sizeof(*body_out) ||
        len < WAUDIO_CLOCK_PONG_LEN) {
        return -2;
    }
    memcpy(body_out, buf + WAUDIO_COMMON_HEADER_LEN, sizeof(*body_out));
    return 0;
}

static inline size_t waudio_encode_ctrl_register(
    uint64_t session_id,
    uint64_t device_id,
    const waudio_ctrl_register_body_t *body,
    uint8_t *dst,
    size_t cap
) {
    const size_t payload_len = WAUDIO_CTRL_SUBHDR_LEN + sizeof(*body);
    const size_t total = WAUDIO_COMMON_HEADER_LEN + payload_len;
    if (cap < total) {
        return 0;
    }
    waudio_common_header_t common = {
        WAUDIO_MAGIC, WAUDIO_PROTOCOL_VERSION, WAUDIO_PKT_CONTROL, 0,
        (uint16_t)payload_len, session_id
    };
    waudio_control_subheader_t sub = { WAUDIO_CMD_REGISTER, {0, 0, 0}, device_id };
    memcpy(dst, &common, sizeof(common));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN, &sub, sizeof(sub));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN + WAUDIO_CTRL_SUBHDR_LEN, body, sizeof(*body));
    return total;
}

static inline size_t waudio_encode_ctrl_ready(
    uint64_t session_id,
    uint64_t device_id,
    const waudio_ctrl_ready_body_t *body,
    uint8_t *dst,
    size_t cap
) {
    const size_t payload_len = WAUDIO_CTRL_SUBHDR_LEN + sizeof(*body);
    const size_t total = WAUDIO_COMMON_HEADER_LEN + payload_len;
    if (cap < total) {
        return 0;
    }
    waudio_common_header_t common = {
        WAUDIO_MAGIC, WAUDIO_PROTOCOL_VERSION, WAUDIO_PKT_CONTROL, 0,
        (uint16_t)payload_len, session_id
    };
    waudio_control_subheader_t sub = { WAUDIO_CMD_READY, {0, 0, 0}, device_id };
    memcpy(dst, &common, sizeof(common));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN, &sub, sizeof(sub));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN + WAUDIO_CTRL_SUBHDR_LEN, body, sizeof(*body));
    return total;
}

static inline size_t waudio_encode_ctrl_telemetry(
    uint64_t session_id,
    uint64_t device_id,
    const waudio_ctrl_telemetry_body_t *body,
    uint8_t *dst,
    size_t cap
) {
    const size_t payload_len = WAUDIO_CTRL_SUBHDR_LEN + sizeof(*body);
    const size_t total = WAUDIO_COMMON_HEADER_LEN + payload_len;
    if (cap < total) {
        return 0;
    }
    waudio_common_header_t common = {
        WAUDIO_MAGIC, WAUDIO_PROTOCOL_VERSION, WAUDIO_PKT_CONTROL, 0,
        (uint16_t)payload_len, session_id
    };
    waudio_control_subheader_t sub = { WAUDIO_CMD_TELEMETRY, {0, 0, 0}, device_id };
    memcpy(dst, &common, sizeof(common));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN, &sub, sizeof(sub));
    memcpy(dst + WAUDIO_COMMON_HEADER_LEN + WAUDIO_CTRL_SUBHDR_LEN, body, sizeof(*body));
    return total;
}

static inline int waudio_parse_control_header(
    const uint8_t *buf,
    size_t len,
    waudio_common_header_t *common_out,
    waudio_control_subheader_t *sub_out,
    const uint8_t **body_out,
    size_t *body_len_out
) {
    if (waudio_parse_common_header(buf, len, common_out) != 0) {
        return -1;
    }
    if (common_out->packet_type != WAUDIO_PKT_CONTROL ||
        common_out->payload_len < WAUDIO_CTRL_SUBHDR_LEN ||
        len < WAUDIO_COMMON_HEADER_LEN + (size_t)common_out->payload_len) {
        return -2;
    }
    memcpy(sub_out, buf + WAUDIO_COMMON_HEADER_LEN, sizeof(*sub_out));
    *body_out = buf + WAUDIO_COMMON_HEADER_LEN + WAUDIO_CTRL_SUBHDR_LEN;
    *body_len_out = (size_t)common_out->payload_len - WAUDIO_CTRL_SUBHDR_LEN;
    return 0;
}

#ifdef __cplusplus
}
#endif

#endif /* WAUDIO_PROTO_H */
