/**
 * Copyright (C) 2026 AuriType Group <dev@auritype.com>
 * SPDX-License-Identifier: BSD-3-Clause
 *
 * Redistribution and use in source and binary forms, with or without
 * modification, are permitted provided that the following conditions are met:
 *
 * 1. Redistributions of source code must retain the above copyright notice,
 *    this list of conditions and the following disclaimer.
 * 2. Redistributions in binary form must reproduce the above copyright notice,
 *    this list of conditions and the following disclaimer in the documentation
 *    and/or other materials provided with the distribution.
 * 3. Neither the name of the copyright holder nor the names of its contributors
 *    may be used to endorse or promote products derived from this software
 *    without specific prior written permission.
 *
 * @file auri.h
 * @brief Platform Semantic ABI — v5
 * @status FROZEN (September 5, 2026) — Amendment 0002 alignment
 *
 * FFI Bindings for auri universal semantic layer.
 * All representations are strictly tied to the C ABI specifications.
 *
 * 为了确保 C/C++ 宿主环境下的绝对安全性，该头文件包含了：
 * extern "C" 跨语言防御：确保 C++ 编译器不会对其进行名称重整（Name Mangling）。
 * AURI_API 导出/导入宏：兼容 Windows MSVC DLL、Linux/Android/macOS ELF/Mach-O 与静态链接。
 * 定宽类型与对齐填充：严格映射所有 _reserved 与 _pad_tail 字段，杜绝各平台编译器的私有 Padding 注入。
 * 枚举哨兵模式：利用 _FORCE_32BIT 强制所有判别枚举对齐到 32位 宽度，兼容不同编译器。
 *
 */

#ifndef AURI_H
#define AURI_H

#include <stdint.h>
#include <stddef.h>

#if defined(AURI_STATIC)
#  define AURI_API
#elif defined(_WIN32) || defined(__CYGWIN__)
#  if defined(AURI_BUILD_SHARED)
#    define AURI_API __declspec(dllexport)
#  else
#    define AURI_API __declspec(dllimport)
#  endif
#elif defined(__GNUC__) || defined(__clang__)
#  define AURI_API __attribute__((visibility("default")))
#else
#  define AURI_API
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* =============================================================================
 * 0. CONSTANTS & VERSIONING
 * ============================================================================= */

/* AURI_ABI_VERSION 5：Class C，落实 Amendment 0002（架构对齐）。
 * v4 回调表与输出帧前缀仍可按 size 读取；新字段与入口追加在尾部。 */
#define AURI_ABI_VERSION 5u

#define AURI_CAP_MAX_DOMAINS 32

#define AURI_NO_HIGHLIGHT 0xFFFFFFFFu
#define AURI_EXEC_COMPLETE 0u
/* RFC R1: async pump required while a continuation request is in flight. */
#define AURI_EXEC_CONTINUATION_REQUESTING (1u << 15)
/* auri_preedit_t._reserved0 kind (old producers wrote 0). */
#define AURI_PREEDIT_KIND_TEXT 0u
#define AURI_PREEDIT_KIND_CONTINUATION_HOLD 1u
/* auri_preedit_t._reserved1 logical presentation surfaces (ADR-0013 / WI-P2-1d).
 * Bitmask. Old producers wrote 0 → Bridge applies product defaults by kind. */
#define AURI_PREEDIT_SURFACE_HOST              (1u << 0) /* host preedit widget */
#define AURI_PREEDIT_SURFACE_PANEL_COMPOSITION (1u << 1) /* Panel Show.preedit */
#define AURI_PREEDIT_SURFACE_PANEL_AUX         (1u << 2) /* Panel suggestion/aux row */
/* auri_candidate_t._reserved0 match quality (WI-P2-1b). Old producers wrote 0. */
#define AURI_MATCH_QUALITY_EXACT        0u
#define AURI_MATCH_QUALITY_FUZZY        1u
#define AURI_MATCH_QUALITY_CORRECTION   2u
#define AURI_MATCH_QUALITY_ABBREVIATION 3u
#define AURI_MATCH_QUALITY_RAW          4u
#define AURI_PRED_PHRASE  0u
#define AURI_PRED_SUFFIX  1u

/* Axis C — KeyboardContext lock observation on Frame (NOT InputMode / NOT mode bits).
 * Only Known(true) sets a bit; Unknown and Known(false) leave it clear (badge fail-closed). */
#define AURI_LOCK_OBS_CAPS  (1u << 0)

/* Secret Service credential status (not an API key or key fingerprint). */
#define AURI_CREDENTIAL_NOT_CONFIGURED 0u
#define AURI_CREDENTIAL_CONFIGURED     1u
#define AURI_CREDENTIAL_LOCKED         2u

#if UINTPTR_MAX == 0xFFFFFFFFFFFFFFFFull
#  define AURI_HOST_CALLBACKS_V4_SIZE 96u
#  define AURI_OUTPUT_V4_SIZE 48u
#else
#  define AURI_HOST_CALLBACKS_V4_SIZE 52u
#  define AURI_OUTPUT_V4_SIZE 32u
#endif

/* =============================================================================
 * 1. PRIMITIVE TYPES & OPAQUE HANDLES (§1)
 * ============================================================================= */

/* Opaque Runtime handle (No layout exposed) */
typedef struct auri_runtime auri_runtime_t;

typedef uint64_t auri_session_id_t;
typedef uint64_t auri_event_id_t;
typedef uint32_t auri_serial_t;
typedef uint64_t auri_generation_t;
typedef uint32_t auri_len_t;          /* UTF-8 byte offset/length (monomorphic CoordinateSpace=Utf8Offset) */

/* Boolean: MUST strictly be 0 (false) or 1 (true) across boundaries. */
typedef uint8_t  auri_bool_t;

/* Error Status */
typedef int32_t auri_status_t;
enum auri_status_e {
    AURI_SUCCESS                   =  0,
    AURI_OK                        =  0,
    AURI_ERR_INVALID_SESSION  = -1,
    AURI_ERR_INVALID_ARG      = -2,
    AURI_ERR_UNSUPPORTED      = -3,
    AURI_ERR_INVALID_RANGE    = -4,
    AURI_ERR_TIMEOUT          = -5,
    AURI_ERR_UNAVAILABLE      = -6,
    AURI_ERR_NO_MEMORY        = -7,
    AURI_ERR_INTERNAL         = -8,
    AURI_ERR_BUFFER_TOO_SMALL = -9,
    /* Amendment 0003 Class B append-only (meanings of -1..-9 unchanged) */
    AURI_ERR_STALE            = -10, /* generation/epoch-prefix stale; not InvalidSession */
    AURI_ERR_HOST_REJECTED    = -11, /* Host Mutation terminal Rejected reason (with HOST_OP_REJECTED) */
    AURI_ERR_CANCELLED        = -12, /* operation cancelled before terminal observe */
};

/* =============================================================================
 * 2. ENUMERATIONS (§2)
 * ============================================================================= */

typedef int32_t auri_disposition_t;
enum auri_disposition_e {
    AURI_DISPO_PASSED_THROUGH = 0,
    AURI_DISPO_CONSUMED       = 1,
    AURI_DISPO_DEFERRED       = 2, /* reserved; MUST NOT be emitted */
    AURI_DISPO_STASHED        = 3, /* reserved; MUST NOT be emitted */
    AURI_DISPO__FORCE_32BIT   = 0x7FFFFFFF,
};

typedef int32_t auri_host_op_state_t;
enum auri_host_op_state_e {
    AURI_HOST_OP_SUBMITTED = 0,
    AURI_HOST_OP_OBSERVED  = 1,
    AURI_HOST_OP_REJECTED  = 2,
    AURI_HOST_OP_UNKNOWN   = 3,
    AURI_HOST_OP__FORCE_32BIT = 0x7FFFFFFF,
};

typedef int32_t auri_text_direction_t;
enum auri_text_direction_e { 
    AURI_DIR_AUTO = 0, 
    AURI_DIR_LTR  = 1, 
    AURI_DIR_RTL  = 2, 
    AURI_DIR__FORCE_32BIT = 0x7FFFFFFF 
};

typedef int32_t auri_change_cause_t;
enum auri_change_cause_e { 
    AURI_CAUSE_UNKNOWN = 0, 
    AURI_CAUSE_IM      = 1, 
    AURI_CAUSE_HOST    = 2, 
    AURI_CAUSE__FORCE_32BIT = 0x7FFFFFFF 
};

typedef int32_t auri_focus_reason_t;
enum auri_focus_reason_e { 
    AURI_FOCUS_ENTER  = 0, 
    AURI_FOCUS_LEAVE  = 1, 
    AURI_FOCUS_RESYNC = 2, 
    AURI_FOCUS__FORCE_32BIT = 0x7FFFFFFF 
};

typedef int32_t auri_cap_level_t;
enum auri_cap_level_e {
    AURI_CAP_UNKNOWN     = 0,
    AURI_CAP_FULL        = 1,
    AURI_CAP_PARTIAL     = 2,
    AURI_CAP_LIMITED     = 3,
    AURI_CAP_UNSUPPORTED = 4,
    AURI_CAP__FORCE_32BIT = 0x7FFFFFFF,
};

typedef int32_t auri_cap_domain_t;
enum auri_cap_domain_e {
    AURI_CAP_COMMIT           = 0,
    AURI_CAP_SURROUNDING_TEXT = 1,
    AURI_CAP_CARET            = 2,
    AURI_CAP_SELECTION        = 3,
    AURI_CAP_RECONVERSION     = 4,
    AURI_CAP_ACK              = 5,
    AURI_CAP_TRANSACTION      = 6,
    AURI_CAP_CONTENT_TYPE     = 7,
    AURI_CAP_REPEAT_INFO      = 8,
    AURI_CAP_CHANGE_CAUSE     = 9,
    AURI_CAP_AVAILABILITY     = 10,
    AURI_CAP_CANDIDATE_POPUP  = 11,
    /* RFC R1: host can render visible preedit (IBus PREEDIT_TEXT). */
    AURI_CAP_PREEDIT          = 12,
    AURI_CAP_DOMAIN__FORCE_32BIT = 0x7FFFFFFF,
};

typedef uint32_t auri_input_hint_t;
enum auri_input_hint_e {
    AURI_HINT_NONE         = 0,
    AURI_HINT_PASSWORD     = 1u << 0,
    AURI_HINT_EMAIL        = 1u << 1,
    AURI_HINT_NUMBER       = 1u << 2,
    AURI_HINT_URL          = 1u << 3,
    AURI_HINT_PHONE        = 1u << 4,
    AURI_HINT_MULTILINE    = 1u << 5,
    AURI_HINT_EXCLUSIVE    = 1u << 6,   /* 游戏/全屏独占捕获；非 Secret，非 InputMode */
    AURI_HINT__FORCE_32BIT = 0xFFFFFFFFu,
};

typedef int32_t auri_input_purpose_t;
enum auri_input_purpose_e {
    AURI_PURPOSE_NORMAL    = 0,
    AURI_PURPOSE_SEARCH    = 1,
    AURI_PURPOSE_TERMINAL  = 2,
    AURI_PURPOSE__FORCE_32BIT = 0x7FFFFFFF,
};

typedef uint32_t auri_modifier_t;
enum auri_modifier_e {
    AURI_MOD_NONE         = 0,
    AURI_MOD_SHIFT        = 1u << 0,
    AURI_MOD_CONTROL      = 1u << 1,
    AURI_MOD_ALT          = 1u << 2,
    AURI_MOD_META         = 1u << 3,
    AURI_MOD_CAPS_LOCK    = 1u << 4,
    AURI_MOD_NUM_LOCK     = 1u << 5,
    AURI_MOD__FORCE_32BIT = 0xFFFFFFFFu,
};

typedef int32_t auri_span_style_t;
enum auri_span_style_e {
    AURI_SPAN_STYLE_NONE             = 0,
    AURI_SPAN_STYLE_UNDERLINE_SOLID  = 1,
    AURI_SPAN_STYLE_UNDERLINE_DOTTED = 2,
    AURI_SPAN_STYLE_HIGHLIGHT        = 3,
    AURI_SPAN_STYLE_DIM              = 4,   /* 当前候选没盖住的拼音；单独一条 span，不与下划线合并 */
    AURI_SPAN_STYLE__FORCE_32BIT     = 0x7FFFFFFF,
};

typedef uint32_t auri_mode_t;
enum auri_mode_e {
    AURI_MODE_PASSTHROUGH   = 0,          /* empty/error snapshot; not Chinese; not IME engagement */
    AURI_MODE_NATIVE        = 1u << 1,    /* InputMode Native (IME on) */
    AURI_MODE_FULL_WIDTH    = 1u << 2,    /* Direct ASCII full-width policy, not InputMode */
    AURI_MODE_DIRECT        = 1u << 3,    /* InputMode Direct (IME on, not IME engagement) */
    AURI_MODE_TRADITIONAL   = 1u << 4,    /* OutputPolicy Traditional; not InputMode */
    AURI_MODE__FORCE_32BIT  = 0xFFFFFFFFu,
};

/* =============================================================================
 * 3. COMPOSITE STRUCTS (§3)
 * ============================================================================= */

typedef struct auri_epoch {
    uint32_t         size;
    /* v5 复用原 _reserved0：候选窗每页条数。
     * 与 candidate_total 一起让适配层配出
     * 「num = 本页条数 ∧ page_size = 每页条数」，使 panel 算出正确页数、
     * 画出 ▲/▼ 翻页按钮。0 = 未知。 */
    uint32_t         page_size;
    auri_session_id_t session_uid;
    auri_generation_t context_generation;
    auri_generation_t composition_generation;
    auri_serial_t     monotonic_seq;
    /* v5 复用原 _reserved1：跨页候选总数。
     * auri_candidates_t.num 只是**当前页切片**；适配层据
     * 「candidate_total > num」判定是否还有其它页，从而让宿主画出翻页按钮
     * （GNOME IBus panel 的 ▲/▼）。0 = 无候选 / 未知。 */
    uint32_t         candidate_total;
} auri_epoch_t;

typedef struct auri_range {
    uint32_t  size;
    auri_len_t start;
    auri_len_t end;
} auri_range_t;

typedef struct auri_rect {
    uint32_t size;
    int32_t  x, y;
    int32_t  width, height;
    float    scale;
} auri_rect_t;

typedef struct auri_string {
    uint32_t       size;
    uint32_t       _reserved0; /* 由 AURI_STR_* flags 剥离而来：所有权唯一由「谁分配谁持有」位置约定决定；生产者 MUST 置 0（兼 8 字节对齐 data） */
    const uint8_t *data;
    auri_len_t      len;
    uint32_t       _pad_tail;
} auri_string_t;

typedef struct auri_caps {
    uint32_t        size;
    auri_cap_level_t levels[AURI_CAP_MAX_DOMAINS];
} auri_caps_t;

typedef struct auri_span {
    uint32_t         size;
    auri_len_t        start;
    auri_len_t        end;
    auri_span_style_t style;
} auri_span_t;

/* Baseline strides for cross-version compatibility */
#define AURI_SPAN_BASELINE_SIZE ((uint32_t)sizeof(auri_span_t))

typedef struct auri_preedit {
    uint32_t     size;
    /* AURI_PREEDIT_KIND_*: 0 = normal composing text, 1 = continuation hold. */
    uint32_t     _reserved0;
    auri_string_t text;
    auri_len_t    cursor;
    /* AURI_PREEDIT_SURFACE_* bitmask (logical presentation surfaces). 0 = legacy. */
    uint32_t     _reserved1;
    const void  *spans;      /* Cast locally to const auri_span_t* if span_stride matches */
    uint32_t     span_stride;
    uint32_t     num_spans;
    uint32_t     _reserved2;
    uint32_t     _pad_tail;
    /* 正在组合的原始拼音。text 是组合区显示（整句汉字或未转换拼音）。
     * 候选窗辅助行用本字段切音节；空串表示没有。 */
    auri_string_t composing;
} auri_preedit_t;

typedef struct auri_commit {
    uint32_t     size;
    uint32_t     _reserved0;
    auri_string_t text;
    int32_t      cursor_offset;
    uint32_t     _pad_tail;
} auri_commit_t;

typedef struct auri_candidate {
    uint32_t     size;
    /* AURI_MATCH_QUALITY_* (WI-P2-1b). Old producers wrote 0 (= Exact). */
    uint32_t     _reserved0;
    auri_string_t text;
    auri_string_t label;
    /* v5 append —— 读音（带调拼音；字节规范 §6.4/§6.5）。
     * 仅**整词命中**的候选填充；组合路径与无码元表产物（UNIT_TABLE = 0）为零长串
     * （len == 0，data 仍指向 frame arena，宿主 MUST NOT 以 data 判空）。
     * 生命周期与 text / label 相同：同 arena、同借用寿命，有效至下一次 output 帧；
     * 宿主 MUST NOT free。旧读者按 AURI_CANDIDATE_V5_SIZE / item_stride 忽略本字段。 */
    auri_string_t reading;
} auri_candidate_t;

/* `reading` 追加之前的历史尺寸（冻结）：item_stride == 本值 ⇒ 该元素无 reading。 */
#if UINTPTR_MAX == 0xFFFFFFFFFFFFFFFFull
#  define AURI_CANDIDATE_V5_SIZE 56u
#else
#  define AURI_CANDIDATE_V5_SIZE 48u
#endif

/* 消费者可接受的**最旧**步长：v5（无 reading）。
 * `baseline <= item_stride < sizeof(auri_candidate_t)` ⇒ 截断拷贝（旧生产者 + 新消费者，reading 视为空）；
 * `item_stride < baseline` ⇒ 保守忽略整表。
 * 注：v7 部署为同代发布（runtime 与数据包同版本），此容忍仅为纵深防御，不构成兼容承诺。 */
#define AURI_CANDIDATE_BASELINE_SIZE ((uint32_t)AURI_CANDIDATE_V5_SIZE)

typedef struct auri_prediction auri_prediction_t;

typedef struct auri_candidates {
    uint32_t     size;
    /* NG-8 帧级 provenance（不扩大候选 label）：0=词典 1=AI·本地 2=AI·云端。 */
    uint32_t     _reserved0;
    const void  *items;      /* Cast locally to const auri_candidate_t* if item_stride matches */
    uint32_t     item_stride;
    uint32_t     num;
    uint32_t     page;
    uint32_t     highlighted;
} auri_candidates_t;

typedef struct auri_output {
    uint32_t               size;
    auri_disposition_t      disposition;
    const auri_preedit_t   *preedit;
    const auri_candidates_t *candidates;
    const auri_commit_t    *commit;
    const auri_epoch_t     *epoch;
    auri_mode_t             mode;
    auri_status_t           error;
    /* v5 append — old readers ignore when size == AURI_OUTPUT_V4_SIZE */
    uint64_t               frame_id;
    uint32_t               execution_state; /* 0 = Complete; nonzero = Refining(mask) */
    /* Axis C lock observation (was _reserved_v5). See AURI_LOCK_OBS_*. */
    uint32_t               lock_obs;
    const auri_prediction_t *prediction;
    /* ROW3 SuggestionBank：最多 5 槽；空槽为零长 auri_string_t。旧读者忽略（size 仍可读前缀）。 */
    const auri_string_t   *suggestions;
    auri_len_t             suggestion_count;
    uint32_t               _pad_suggestions;
} auri_output_t;

struct auri_prediction {
    uint32_t     size;
    uint32_t     _reserved0;
    auri_string_t text;
    uint32_t     accept_mode; /* AURI_PRED_PHRASE | AURI_PRED_SUFFIX */
    uint32_t     _pad;
};

/* auri_session_params_t.input_method values. */
#define AURI_INPUT_METHOD_PINYIN 0u
#define AURI_INPUT_METHOD_WUBI 1u

typedef struct auri_session_params {
    uint32_t size;
    uint32_t input_method; /* AURI_INPUT_METHOD_* */
    uint64_t frontend_instance_id;
    uint64_t seat_or_display_id;
} auri_session_params_t;

typedef struct auri_event_meta {
    uint32_t          size;
    uint32_t          _reserved0;
    auri_event_id_t   event_id;
    auri_generation_t context_generation;
    auri_generation_t platform_object_generation;
} auri_event_meta_t;

typedef struct auri_presented_frame {
    uint32_t          size;
    uint32_t          _reserved0;
    auri_event_id_t   event_id;
    uint64_t          frame_id;
    auri_generation_t context_generation;
    auri_generation_t platform_object_generation;
    auri_status_t     evidence;
    uint32_t          _pad;
} auri_presented_frame_t;

typedef struct auri_host_outcome {
    uint32_t             size;
    uint32_t             _reserved0;
    auri_event_id_t      event_id;
    auri_serial_t        serial;
    uint32_t             _reserved1;
    auri_generation_t    expected_composition_generation; /* composition_generation at issue; 0 = skip */
    auri_generation_t    platform_object_generation;
    auri_host_op_state_t state;
    auri_status_t        reason;
} auri_host_outcome_t;

/* =============================================================================
 * 4. CALLBACK ABI (§10)
 * ============================================================================= */

typedef struct auri_host_callbacks {
    uint32_t size;
    uint32_t _reserved0;

    /* H: Host Document Mutation Commands */
    auri_status_t (*delete_surrounding)(void *ctx, auri_session_id_t sid, auri_serial_t serial, auri_len_t before, auri_len_t after);
    auri_status_t (*set_selection)(void *ctx, auri_session_id_t sid, auri_serial_t serial, auri_len_t start, auri_len_t end);
    auri_status_t (*set_composing_region)(void *ctx, auri_session_id_t sid, auri_serial_t serial, auri_len_t start, auri_len_t end);
    /* presentation-only fire-and-forget: no serial, no Outcome Evidence */
    auri_status_t (*set_candidate_window)(void *ctx, auri_session_id_t sid, auri_bool_t show, const auri_rect_t *rect);

    /* Q: Host State Queries */
    auri_status_t (*get_surrounding_text)(void *ctx, auri_session_id_t sid, auri_len_t before, auri_len_t after,
                                         auri_string_t *out_text, auri_len_t *out_cursor, auri_len_t *out_anchor);
    auri_status_t (*get_text_range)(void *ctx, auri_session_id_t sid, auri_range_t *out);
    auri_status_t (*get_caret_bounds)(void *ctx, auri_session_id_t sid, auri_rect_t *out);
    auri_status_t (*get_selection)(void *ctx, auri_session_id_t sid, auri_range_t *out);
    auri_status_t (*get_content_type)(void *ctx, auri_session_id_t sid,
                                     auri_input_hint_t *out_hint, auri_input_purpose_t *out_purpose, auri_text_direction_t *out_dir);
    auri_status_t (*get_capability)(void *ctx, auri_session_id_t sid, auri_caps_t *out);
    auri_status_t (*is_candidate_popup_open)(void *ctx, auri_session_id_t sid, auri_bool_t *out);

    /* v5 append: Enhancement FrameReady; ignored when size < offsetof(frame_ready)+sizeof(ptr) */
    void (*frame_ready)(void *ctx, auri_session_id_t sid, uint64_t frame_id, const auri_output_t *borrowed_frame);
} auri_host_callbacks_t;

/* =============================================================================
 * 5. RUNTIME EXPORT FUNCTIONS (§7.7)
 * ============================================================================= */

/* ── 帧借用契约（AURI_ABI_VERSION 5）──
 * 所有返回 `const auri_output_t*` 的入口（除 auri_e_ack / auri_e_host_outcome 的状态返回）：
 *   1. 返回指针为【借用】，宿主 MUST NOT free；
 *   2. 同步入口的指针有效期为「本次调用返回 → 下一次同 sid 同步调用」；
 *   3. FrameReady 使用独立 Enhancement 槽，不得与同步槽共享可变缓冲；
 *   4. 致命分配失败返回静态保守错误帧（非 NULL）：disposition=PASSED_THROUGH，error=NO_MEMORY；
 *   5. EventId 规范三元组为 (sid, frontend_instance_id, event_id 标量)；标量是会话内唯一幂等键（可用单调计数分配），MUST NOT 当 Sequence/跨轴排序。
 */

/* Version & ABI Governance */
AURI_API uint32_t    auri_abi_version(void);
AURI_API const char* auri_library_version(void);

/* Registration & Lifecycle */
AURI_API auri_status_t auri_create(const auri_host_callbacks_t *callbacks, void *ctx, auri_runtime_t **out_rt);
AURI_API void          auri_destroy(auri_runtime_t *rt);

/* Secret Service operations; independent of auri_runtime_t and safe for settings clients.
 * Provider and secret are UTF-8 byte spans, not NUL-terminated strings. */
AURI_API auri_status_t auri_credential_store(const uint8_t *provider, auri_len_t provider_len,
                                             const uint8_t *secret, auri_len_t secret_len);
AURI_API auri_status_t auri_credential_delete(const uint8_t *provider, auri_len_t provider_len);
AURI_API auri_status_t auri_credential_status(const uint8_t *provider, auri_len_t provider_len,
                                              uint32_t *out_state);
/* Atomically migrates a legacy [llm].api_key from the specified config TOML. */
AURI_API auri_status_t auri_credential_migrate_legacy(const uint8_t *config_path, auri_len_t path_len);

/* S: Session */
AURI_API auri_status_t auri_create_session(auri_runtime_t *rt, auri_session_id_t *out_sid);
AURI_API auri_status_t auri_create_session_ex(auri_runtime_t *rt, const auri_session_params_t *params, auri_session_id_t *out_sid);
AURI_API auri_status_t auri_destroy_session(auri_runtime_t *rt, auri_session_id_t sid);
AURI_API auri_status_t auri_activate(auri_runtime_t *rt, auri_session_id_t sid, const auri_caps_t *caps);
AURI_API auri_status_t auri_deactivate(auri_runtime_t *rt, auri_session_id_t sid);
/* Additive (ADR-0019 §6): inject an already-connected AF_UNIX stream socket as the optional
 * cloud-helper transport. raw_fd < 0 clears the cloud plane to a no-op; otherwise the runtime
 * dups it with F_DUPFD_CLOEXEC and owns the dup (the caller keeps/closes its own fd).
 * Process-wide (one CloudMux connection for all sessions); sid must name a live session.
 * Returns AURI_ERR_INVALID_ARG if raw_fd is not a socket, AURI_ERR_INVALID_SESSION, AURI_ERR_INTERNAL. */
AURI_API auri_status_t auri_session_set_cloud_transport_fd(auri_runtime_t *rt, auri_session_id_t sid, int32_t raw_fd);
AURI_API const auri_output_t* auri_reset(auri_runtime_t *rt, auri_session_id_t sid);
/* Additive: flip Direct ASCII width (punct_width). Native ignores the flag. Returns a paint frame. */
AURI_API const auri_output_t* auri_toggle_punct_width(auri_runtime_t *rt, auri_session_id_t sid);
/* Additive: flip output_script (简/繁). Returns a paint frame. */
AURI_API const auri_output_t* auri_toggle_output_script(auri_runtime_t *rt, auri_session_id_t sid);
/* Additive: flip Native ↔ Direct (panel 中/英). Not a synthetic Shift tap. Returns a paint frame. */
AURI_API const auri_output_t* auri_toggle_input_mode(auri_runtime_t *rt, auri_session_id_t sid);
/* Additive: re-read user/system overlay and inject set_config. Returns a paint frame. */
AURI_API const auri_output_t* auri_reload_config(auri_runtime_t *rt, auri_session_id_t sid);
/* Additive: time-driven advance (host timer wake-up). Resolves a pending Shift Tap
 * deadline and drives reconciliation. Returns a paint frame carrying the current mode;
 * when a Native→Direct transition resolves here the frame also carries the preedit Commit. */
AURI_API const auri_output_t* auri_advance(auri_runtime_t *rt, auri_session_id_t sid, uint64_t now_ms);
/* Additive (RFC R1): input-free async pump for continuation terminals. Drains the
 * Session mailbox; when a CONTINUATION_HOLD becomes Ready it emits FrameReady and
 * returns that frame. Returns NULL when there is nothing to publish. */
AURI_API const auri_output_t* auri_pump_async(auri_runtime_t *rt, auri_session_id_t sid, uint64_t now_ms);
/* Additive diagnostics (RFC R1): read-only continuation gate bitmask. Never
 * contains context or secret material. Low 2 bits: 0 idle, 1 requesting, 2 ready. */
AURI_API auri_status_t auri_continuation_diag(auri_runtime_t *rt, auri_session_id_t sid, uint64_t *out_bits);

/* I: Input Processing */
AURI_API const auri_output_t* auri_process_key(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                               uint32_t keycode, auri_modifier_t modifiers, auri_bool_t is_press);

AURI_API const auri_output_t* auri_process_text(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                const auri_string_t *text);

/* E: Host Events (Pushed by Adapter) */
AURI_API const auri_output_t* auri_e_focus(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                           auri_bool_t focused, auri_focus_reason_t reason);

AURI_API const auri_output_t* auri_e_candidate_selected(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                        uint32_t index);

AURI_API const auri_output_t* auri_e_candidate_page(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                    int32_t direction);

AURI_API const auri_output_t* auri_e_candidate_deleted(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                       uint32_t index);

/* ROW3 建议槽点选（slot_index 0..4 → 键 6/7/8/9/0）；空槽 Consume+No-op。 */
AURI_API const auri_output_t* auri_e_suggestion_selected(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                         uint32_t slot_index);

AURI_API const auri_output_t* auri_e_surrounding_text(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                      const auri_string_t *text, auri_len_t cursor, auri_len_t anchor);

AURI_API const auri_output_t* auri_e_selection(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                               auri_len_t start, auri_len_t end);

AURI_API const auri_output_t* auri_e_content_type_changed(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                          auri_input_hint_t hint, auri_input_purpose_t purpose, auri_text_direction_t dir);

AURI_API const auri_output_t* auri_e_caret_bounds(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                  const auri_rect_t *rect);

AURI_API const auri_output_t* auri_e_capability_changed(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                        const auri_caps_t *caps);

AURI_API const auri_output_t* auri_e_change_cause(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                  auri_change_cause_t cause);

AURI_API const auri_output_t* auri_e_repeat_info(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                                 uint32_t rate, uint32_t delay);

AURI_API const auri_output_t* auri_e_available(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                               auri_bool_t available);

/* E: Async Ack (reduced profile; maps to Observed/Rejected) */
AURI_API auri_status_t auri_e_ack(auri_runtime_t *rt, auri_session_id_t sid, auri_serial_t serial, auri_status_t result);

/* E: Architecture-complete ingress (v5) */
AURI_API const auri_output_t* auri_e_focus_ex(auri_runtime_t *rt, auri_session_id_t sid, const auri_event_meta_t *meta,
                                              auri_bool_t focused, auri_focus_reason_t reason);
/* Optional identity for the next focus. Null fields are absent. Does not change
 * auri_e_focus_ex. Leaving this uncalled keeps an empty identity (one shared mode
 * while the framework policy is shared). */
AURI_API auri_status_t auri_set_app_identity(auri_runtime_t *rt, auri_session_id_t sid,
                                             const auri_string_t *app_id, const auri_string_t *process_name,
                                             const auri_string_t *wm_class, const auri_string_t *appimage);
/* 0 = shared, 1 = per application, 2 = per input context. Returns a paint frame. */
AURI_API const auri_output_t* auri_set_mode_scope(auri_runtime_t *rt, auri_session_id_t sid, uint32_t scope);
/* Re-read app-identity.d. A failed read keeps the previous tables. */
AURI_API auri_status_t auri_reload_app_identity(auri_runtime_t *rt, auri_session_id_t sid);
AURI_API const auri_output_t* auri_e_content_type_changed_ex(auri_runtime_t *rt, auri_session_id_t sid, const auri_event_meta_t *meta,
                                                             auri_input_hint_t hint, auri_input_purpose_t purpose, auri_text_direction_t dir);
AURI_API const auri_output_t* auri_e_presented_frame(auri_runtime_t *rt, auri_session_id_t sid, const auri_presented_frame_t *obs);
AURI_API auri_status_t auri_e_host_outcome(auri_runtime_t *rt, auri_session_id_t sid, const auri_host_outcome_t *outcome);

/* 注：方案 2（Borrow）已废除 auri_output_release——输出帧由 Runtime 绑定到
 * Session 持有，返回值在下次同 sid 调用前有效；宿主 MUST NOT 释放。 */

/* =============================================================================
 * 6. COMPILE-TIME LAYOUT AUDITS (§6.1)
 * ============================================================================= */

#if defined(__cplusplus) && __cplusplus >= 201103L
#  define AURI_STATIC_ASSERT(cond, msg) static_assert(cond, msg)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#  define AURI_STATIC_ASSERT(cond, msg) _Static_assert(cond, msg)
#else
#  define AURI_STATIC_ASSERT(cond, msg) /* pre-C11: no-op */
#endif

/* 平台无关（纯定宽标量） */
AURI_STATIC_ASSERT(sizeof(auri_range_t)  == 12,  "auri_range_t size");
AURI_STATIC_ASSERT(sizeof(auri_rect_t)   == 24,  "auri_rect_t size");
AURI_STATIC_ASSERT(sizeof(auri_caps_t)   == 132, "auri_caps_t size");
AURI_STATIC_ASSERT(sizeof(auri_span_t)   == 16,  "auri_span_t size");

/* 平台相关（指针位宽） */
#if UINTPTR_MAX == 0xFFFFFFFFFFFFFFFFull
/* 64-bit */
AURI_STATIC_ASSERT(sizeof(auri_epoch_t)          == 40, "auri_epoch_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_string_t)         == 24, "auri_string_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_preedit_t)        == 88, "auri_preedit_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_commit_t)         == 40, "auri_commit_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_candidate_t)      == 80, "auri_candidate_t 64-bit size");
AURI_STATIC_ASSERT(AURI_CANDIDATE_V5_SIZE        == 56, "auri_candidate_t v5 baseline (pre-reading)");
AURI_STATIC_ASSERT(sizeof(auri_candidates_t)     == 32, "auri_candidates_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_output_t)         == 88, "auri_output_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_host_callbacks_t) == 104, "auri_host_callbacks_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_prediction_t)     == 40, "auri_prediction_t 64-bit size");
AURI_STATIC_ASSERT(sizeof(auri_session_params_t) == 24, "auri_session_params_t size");
AURI_STATIC_ASSERT(sizeof(auri_event_meta_t)     == 32, "auri_event_meta_t size");
AURI_STATIC_ASSERT(sizeof(auri_presented_frame_t)== 48, "auri_presented_frame_t size");
AURI_STATIC_ASSERT(sizeof(auri_host_outcome_t)   == 48, "auri_host_outcome_t size");
#else
/* 32-bit */
AURI_STATIC_ASSERT(sizeof(auri_epoch_t)          == 40, "auri_epoch_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_string_t)         == 20, "auri_string_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_preedit_t)        == 76, "auri_preedit_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_commit_t)         == 36, "auri_commit_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_candidate_t)      == 68, "auri_candidate_t 32-bit size");
AURI_STATIC_ASSERT(AURI_CANDIDATE_V5_SIZE        == 48, "auri_candidate_t v5 baseline (pre-reading)");
AURI_STATIC_ASSERT(sizeof(auri_candidates_t)     == 28, "auri_candidates_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_output_t)         == 64, "auri_output_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_host_callbacks_t) == 56, "auri_host_callbacks_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_prediction_t)     == 36, "auri_prediction_t 32-bit size");
AURI_STATIC_ASSERT(sizeof(auri_session_params_t) == 24, "auri_session_params_t size");
AURI_STATIC_ASSERT(sizeof(auri_event_meta_t)     == 32, "auri_event_meta_t size");
AURI_STATIC_ASSERT(sizeof(auri_presented_frame_t)== 48, "auri_presented_frame_t size");
AURI_STATIC_ASSERT(sizeof(auri_host_outcome_t)   == 48, "auri_host_outcome_t size");
#endif

#ifdef __cplusplus
}
#endif

#endif /* AURI_H */