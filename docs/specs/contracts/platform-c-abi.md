---
metadata-version: "1"
title: AuriType Platform C-ABI Specification
kind: specification
authority: normative
lifecycle: effective
scope:
  - c-abi
  - runtime
document-role: canonical-topic
version: "5.1"
status: normative
owner: platform
---

# Platform C-ABI Specification — v5.0（2026-09-05）

> 本文档定义 AuriType 输入法系统 的 Runtime 与平台适配器之间的 C-ABI 接口规范。涵盖类型系统、内存模型、并发模型、错误处理、版本策略等全部跨 FFI 边界契约。
> 实现过程中注意：C ABI 二进制兼容性、内存布局隐式填充、跨语言 FFI 边界安全及类型完备性。
> 跨平台语义合约：`docs/specs/contracts/platform-semantic.md`；本文只对二进制布局、导出签名、枚举编码与兼容机制具有权威性。
> **C-ABI 头文件**：`deps/libauri/c-abi/include/auri.h`。
> **Rust 侧 ABI 定义**：`deps/libauri/c-abi/src/abi/mod.rs`。
> **导出符号**：一律 `auri_`* / `AURI_*`。规范正文不得再使用 `ime_*` / `IME_*` 作为类型、宏或入口名。

---

## 架构缺陷预防

1. **进程内崩溃隔离**：引擎与宿主应用（如 Chrome、Terminal）运行在同一进程空间，引擎中的任何内存越界或致命错误都会直接导致宿主应用崩溃，丢失用户未保存的数据。输入法崩溃导致用户正在写的文档丢失，是绝对不可接受的。将输入法引擎设计为独立的动态库（`cdylib`），并利用 `no_unwind!` 宏（`catch_unwind` + `AssertUnwindSafe`）确保 Rust panic 绝不跨越 FFI 边界，使崩溃局限在模块内部。
2. **C-ABI 结构体稳定性**：如果在 C 接口结构体中间新增一个字段、或者修改了枚举大小，若没有严格处理 Struct Padding 和版本号，就会瞬间导致严重的内存错乱（Memory Corruption）。所有 ABI 结构体均标注 `#[repr(C)]`，并通过 `assert_offset!` 宏在编译期断言每个字段的偏移量；每个结构体首字段 `uint32_t size` 实现版本化自描述（data_size 前缀模式）。



## 0. 设计约束

1. **语言中立**：全部 `extern "C"` + C 布局（`repr(C)` 等价）。Rust / C / C++ / Go / Python 均可绑定。
2. **UTF-8 唯一索引单位**：字符串 = `(const uint8_t* data, uint32_t len)`，无空终止假设；所有 offset / range 均为 UTF-8 byte offset。
3. **版本化结构体**（data_size 前缀模式）：每个结构体首字段 `uint32_t size = sizeof(struct)`；接收方校验 `size >= 最小必要字段`，后续只在尾部追加。
4. **定宽整数**：跨边界禁止 native `int` / `long` / `size_t`；一律 `stdint.h` 定宽类型。
5. **显式 alignment**：结构体成员按声明顺序排布；对齐差异必须可预测，禁止平台私有打包（`#pragma pack` 等）。
6. **opaque handle**：`auri_runtime_t` 仅暴露指针，禁止暴露内部布局。
7. **无平台类型**：禁止 `IBusProperty` / `TSFContext` / `NSString`* / `InputConnection` 进入本 ABI。

---



## 1. 基础类型

```c
#include <stdint.h>
#include <stddef.h>

typedef struct auri_runtime auri_runtime_t;   /* 不透明 Runtime 实例（opaque handle） */

/* ---- Identity ---- */
typedef uint64_t auri_session_id_t;          /* SessionId：Runtime 签发，独立于宿主焦点，标识一个输入会话 */
typedef uint64_t auri_event_id_t;            /* EventId：会话内唯一幂等键；可用单调计数分配，但 MUST NOT 当 Sequence/跨轴排序；规范三元组为 (sid, frontend_instance_id, event_id) */
typedef uint32_t auri_serial_t;              /* Sequence：同一 Epoch 内局部单调序列号 */

/* ---- Temporal ---- */
typedef uint64_t auri_generation_t;          /* Generation：代次计数器，用于焦点/上下文/组合的 epoch 版本管理 */

/* 定宽布尔：跨边界禁止 C bool/_Bool 或 Windows BOOL（4 字节 int） */
typedef uint8_t  auri_bool_t;                /* 0 / 1 */

/* 复合有效性令牌：禁止裸整数 Epoch，必须绑定会话与代次 */
typedef struct auri_epoch {
    uint32_t         size;                  /* = sizeof(auri_epoch_t) */
    uint32_t         _reserved0;            /* 显式 4 字节对齐填充（64 位 session_uid 对齐），必须为 0 */
    auri_session_id_t session_uid;           /* 会话绑定 */
    auri_generation_t context_generation;    /* Wrapper 签发（上下文代次） */
    auri_generation_t composition_generation;/* Runtime 签发（组合代次） */
    auri_serial_t     monotonic_seq;         /* Runtime 签发，仅上述范围内排序 */
    uint32_t         _reserved1;            /* 尾部对齐填充，必须为 0 */
} auri_epoch_t;

/* ---- Coordinate：边界 = Utf8Offset，禁裸整数 ---- */
typedef uint32_t auri_len_t;                 /* 长度/偏移：UTF-8 byte offset（C-ABI 单态 CoordinateSpace=Utf8Offset；见 Amendment 0003 D1） */

#define AURI_NO_HIGHLIGHT 0xFFFFFFFFu        /* 候选列表「无高亮项」哨兵 */

typedef struct auri_range {
    uint32_t  size;
    auri_len_t start;                        /* 含 */
    auri_len_t end;                          /* 不含 */
} auri_range_t;

/* ---- Geometry：Logical Pixels + Scale Factor，禁物理像素 ---- */
typedef struct auri_rect {
    uint32_t size;
    int32_t  x, y;
    int32_t  width, height;                 /* Logical Pixels（DIP） */
    float    scale;                         /* Scale Factor（异构 DPI 由 Adapter 换算） */
} auri_rect_t;

/* ---- Text：UTF-8 byte length，无空终止假设 ---- */
typedef struct auri_string {
    uint32_t       size;                    /* = sizeof(auri_string_t) */
    uint32_t       _reserved0;              /* 显式对齐填充（与 size 合计 8 字节，使 data 指针满足 8 字节对齐），必须为 0 */
    const uint8_t *data;                    /* UTF-8 字节序列 */
    auri_len_t      len;                     /* byte 长度 */
    uint32_t       _pad_tail;               /* 显式尾部填充（64 位平台总大小 24 字节，32 位平台 20 字节，随指针位宽变化），必须为 0 */
} auri_string_t;

/* ---- 所有权不由字段显式编码，唯一由「谁分配谁持有」的位置约定决定：
        Runtime 产出 → Runtime 持有至 Session 回收；
        宿主 Q 回调产出 → 宿主持有至回调返回，Runtime 无条件深拷贝。 ---- */

/* ---- Failure ---- */
typedef int32_t auri_status_t;
```



### 1.1 语义类型分离（硬约束）

```text
EventId ≠ Sequence ≠ Generation ≠ Epoch ≠ Timestamp
Position ≠ Range
```

即便底层表示相同（如均为 `u64`），原语之间 MUST NOT 互替。每个类型拥有独立的语义作用域，禁止跨类型赋值或比较。

---



## 2. 枚举（enum design：显式判别类型 + 封闭扩展规则）

```c
/* 枚举底层类型显式固定（禁止依赖编译器默认 enum 宽度，如 -fshort-enums / 嵌入式 ABI）：
 * 判别类型枚举 → int32_t（FORCE 哨兵 0x7FFFFFFF）；位掩码枚举 → uint32_t（FORCE 哨兵 0xFFFFFFFFu）
 * 零值策略：0 必须为最保守安全值（零初始化/未填充内存不得被误判为高能力/吞噬按键/误断方向） */

/* 事件处置：同步判定，不依赖异步结果。
 * 零值陷阱防御：PASSED_THROUGH = 0，零初始化帧保守直通（不吞噬用户按键）。 */
typedef int32_t auri_disposition_t;
enum auri_disposition_e {
    AURI_DISPO_PASSED_THROUGH = 0,
    AURI_DISPO_CONSUMED       = 1,
    AURI_DISPO_DEFERRED       = 2, /* reserved; MUST NOT be emitted */
    AURI_DISPO_STASHED        = 3, /* reserved; MUST NOT be emitted */
    AURI_DISPO__FORCE_32BIT   = 0x7FFFFFFF,   /* 强制 32-bit signed */
};

/* Host Outcome 状态：零值 = SUBMITTED（已接受，非成功）。仅 OBSERVED 为成功终端。 */
typedef int32_t auri_host_op_state_t;
enum auri_host_op_state_e {
    AURI_HOST_OP_SUBMITTED = 0,
    AURI_HOST_OP_OBSERVED  = 1,
    AURI_HOST_OP_REJECTED  = 2,
    AURI_HOST_OP_UNKNOWN   = 3,
    AURI_HOST_OP__FORCE_32BIT = 0x7FFFFFFF,
};

#define AURI_EXEC_COMPLETE 0u
#define AURI_PRED_PHRASE   0u
#define AURI_PRED_SUFFIX   1u

#if UINTPTR_MAX == 0xFFFFFFFFFFFFFFFFull
#  define AURI_HOST_CALLBACKS_V4_SIZE 96u
#  define AURI_OUTPUT_V4_SIZE 48u
#else
#  define AURI_HOST_CALLBACKS_V4_SIZE 52u
#  define AURI_OUTPUT_V4_SIZE 32u
#endif

/* 文本方向：零值 = AUTO（不断言 LTR/RTL） */
typedef int32_t auri_text_direction_t;
enum auri_text_direction_e { AURI_DIR_AUTO = 0, AURI_DIR_LTR = 1, AURI_DIR_RTL = 2, AURI_DIR__FORCE_32BIT = 0x7FFFFFFF };

/* 变更归因：不可判定 → UNKNOWN；零值 = UNKNOWN（不误断为 IM，防误抑制回声） */
typedef int32_t auri_change_cause_t;
enum auri_change_cause_e { AURI_CAUSE_UNKNOWN = 0, AURI_CAUSE_IM = 1, AURI_CAUSE_HOST = 2, AURI_CAUSE__FORCE_32BIT = 0x7FFFFFFF };

/* 焦点原因 */
typedef int32_t auri_focus_reason_t;
enum auri_focus_reason_e { AURI_FOCUS_ENTER = 0, AURI_FOCUS_LEAVE = 1, AURI_FOCUS_RESYNC = 2, AURI_FOCUS__FORCE_32BIT = 0x7FFFFFFF };

/* 能力级别：UNKNOWN ≠ SUPPORTED。
 * 零值陷阱防御：UNKNOWN = 0，使零初始化/未填充的内存保守解码为「未知」，而非误报 FULL。 */
typedef int32_t auri_cap_level_t;
enum auri_cap_level_e {
    AURI_CAP_UNKNOWN     = 0,
    AURI_CAP_FULL        = 1,
    AURI_CAP_PARTIAL     = 2,
    AURI_CAP_LIMITED     = 3,
    AURI_CAP_UNSUPPORTED = 4,
    AURI_CAP__FORCE_32BIT = 0x7FFFFFFF,
};

/* 能力域：本规范定义 12 个能力域。枚举值全量显式固定，禁止隐式自增；新增域追加到新索引，既有值永久不变。 */
typedef int32_t auri_cap_domain_t;
enum auri_cap_domain_e {
    AURI_CAP_COMMIT           = 0,
    AURI_CAP_SURROUNDING_TEXT = 1,
    AURI_CAP_CARET            = 2,
    AURI_CAP_SELECTION        = 3,
    AURI_CAP_RECONVERSION     = 4,    /* 禁 Delete+Insert 模拟重转换 */
    AURI_CAP_ACK              = 5,
    AURI_CAP_TRANSACTION      = 6,
    AURI_CAP_CONTENT_TYPE     = 7,
    AURI_CAP_REPEAT_INFO      = 8,
    AURI_CAP_CHANGE_CAUSE     = 9,
    AURI_CAP_AVAILABILITY     = 10,
    AURI_CAP_CANDIDATE_POPUP  = 11,
    /* 注：不暴露 AURI_CAP__COUNT 哨兵——能力数量以 levels[] 各索引独立判定（UNKNOWN=未启用），
       避免可变哨兵作为 ABI 边界造成新旧二进制理解偏差。 */
    AURI_CAP_DOMAIN__FORCE_32BIT = 0x7FFFFFFF,
};

/* 输入内容提示：位掩码，定宽 */
typedef uint32_t auri_input_hint_t;
enum auri_input_hint_e {
    AURI_HINT_NONE         = 0,
    AURI_HINT_PASSWORD     = 1u << 0,   /* 密码/敏感输入 */
    AURI_HINT_EMAIL        = 1u << 1,
    AURI_HINT_NUMBER       = 1u << 2,
    AURI_HINT_URL          = 1u << 3,
    AURI_HINT_PHONE        = 1u << 4,
    AURI_HINT_MULTILINE    = 1u << 5,
    AURI_HINT_EXCLUSIVE    = 1u << 6,   /* 游戏/全屏独占捕获；非 Secret，非 InputMode */
    AURI_HINT__FORCE_32BIT = 0xFFFFFFFFu,
};

/* 输入用途：枚举，定宽 */
typedef int32_t auri_input_purpose_t;
enum auri_input_purpose_e {
    AURI_PURPOSE_NORMAL    = 0,
    AURI_PURPOSE_SEARCH    = 1,
    AURI_PURPOSE_TERMINAL  = 2,
    AURI_PURPOSE__FORCE_32BIT = 0x7FFFFFFF,
};

/* 键盘修饰键掩码：定宽位掩码 */
typedef uint32_t auri_modifier_t;
enum auri_modifier_e {
    AURI_MOD_NONE         = 0,
    AURI_MOD_SHIFT        = 1u << 0,
    AURI_MOD_CONTROL      = 1u << 1,
    AURI_MOD_ALT          = 1u << 2,   /* Windows Alt / macOS Option */
    AURI_MOD_META         = 1u << 3,   /* Windows Win / macOS Command / Linux Super */
    AURI_MOD_CAPS_LOCK    = 1u << 4,
    AURI_MOD_NUM_LOCK     = 1u << 5,
    AURI_MOD__FORCE_32BIT = 0xFFFFFFFFu,
};

/* Preedit 渲染样式：判别类型枚举（非位掩码，不可组合） */
typedef int32_t auri_span_style_t;
enum auri_span_style_e {
    AURI_SPAN_STYLE_NONE             = 0,
    AURI_SPAN_STYLE_UNDERLINE_SOLID  = 1,
    AURI_SPAN_STYLE_UNDERLINE_DOTTED = 2,
    AURI_SPAN_STYLE_HIGHLIGHT        = 3,   /* 当前聚焦转换段 */
    AURI_SPAN_STYLE_DIM              = 4,   /* 当前候选没盖住的拼音；单独一条 span，不与下划线合并 */
    AURI_SPAN_STYLE__FORCE_32BIT     = 0x7FFFFFFF,
};

/* Runtime InputMode 投影：活帧只画 NATIVE 或 DIRECT（Amendment 0004/0005）。
 * PASSTHROUGH=0 是空/错误快照，不是中文，也不是 IME engagement。
 * FULL_WIDTH / TRADITIONAL 是输出策略，不是 InputMode。
 * 二进制值不变。 */
typedef uint32_t auri_mode_t;
enum auri_mode_e {
    AURI_MODE_PASSTHROUGH   = 0,         /* 空/错误快照；不是输入模式（Native与Direct），不是 IME engagement */
    AURI_MODE_ALPHANUMERIC  = 1u << 0,   /* 废弃：等同 DIRECT */
    AURI_MODE_NATIVE        = 1u << 1,   /* InputMode::Native 中文（IME 开） */
    AURI_MODE_FULL_WIDTH    = 1u << 2,   /* Direct ASCII 全角（OutputPolicy），非 InputMode */
    AURI_MODE_DIRECT        = 1u << 3,   /* InputMode::Direct 英文（IME 开） */
    AURI_MODE_TRADITIONAL   = 1u << 4,   /* OutputPolicy 繁体，非 InputMode */
    AURI_MODE__FORCE_32BIT  = 0xFFFFFFFFu,
};
```

> **enum 扩展规则**：枚举值全量显式固定（禁止隐式自增）；新增域只追加到新索引，既有值永久不变；不暴露可变 `AURI_CAP__COUNT` 哨兵作为 ABI 边界。

---



## 3. 复合结构体（field design：member ordering + padding 由声明顺序决定）

```c
/* 能力快照：固定容量 ≤ AURI_CAP_MAX_DOMAINS 个能力域，追加不改变 sizeof(auri_caps_t)，避免 ABI 尺寸破坏。 */
#define AURI_CAP_MAX_DOMAINS 32   

typedef struct auri_caps {
    uint32_t        size;
    auri_cap_level_t levels[AURI_CAP_MAX_DOMAINS];   /* 固定尺寸；未启用高索引域必须填 AURI_CAP_UNKNOWN；有效域由各索引 level 独立判定 */
} auri_caps_t;

/* preedit 段标记（展示态 spans） */
typedef struct auri_span {
    uint32_t  size;
    auri_len_t start;                    /* UTF-8 byte offset */
    auri_len_t end;
    auri_span_style_t style;             /* 渲染样式（见 §2 枚举）；渲染层解释，不进 Runtime 语义 */
} auri_span_t;

/* 元素步长基线（v2 首版 sizeof；append-only 下永不变化）。64 位 = 16，32 位 = 16。 */
#define AURI_SPAN_BASELINE_SIZE ((uint32_t)sizeof(auri_span_t))

/* 推测展示帧：展示态与事实态分离，晋升走 commit。
 * spans 按 span_stride 动态步长寻址：版本扩展后旧消费者仍可截断读取已知字段。 */
typedef struct auri_preedit {
    uint32_t     size;
    uint32_t     _reserved0;             /* AURI_PREEDIT_KIND_*（0=TEXT，1=CONTINUATION_HOLD）；旧生产者写 0 */
    auri_string_t text;
    auri_len_t    cursor;                 /* preedit 内光标（UTF-8 byte offset） */
    uint32_t     _reserved1;             /* AURI_PREEDIT_SURFACE_* 位掩码（逻辑呈现面，ADR-0013）；0 = 旧生产者，Bridge 按 kind 套产品默认 */
    const void  *spans;                  /* 可选；按 span_stride 步长寻址 */
    uint32_t     span_stride;            /* 元素步长（双向兼容）：stride >= 期望 sizeof(auri_span_t) → 直接寻址；AURI_SPAN_BASELINE_SIZE <= stride < 期望 → MUST 用 memcpy 拷贝到零初始化本地结构体（严禁强转新版结构体，防 OOB）；stride < AURI_SPAN_BASELINE_SIZE → 保守忽略该可选字段（输出帧无错误返回通道） */
    uint32_t     num_spans;
    uint32_t     _reserved2;             /* 预留（词组分段由 AURI_SPAN_STYLE_HIGHLIGHT span 表达，无独立 segments 数组），必须为 0 */
    uint32_t     _pad_tail;              /* 显式填充，必须为 0 */
    auri_string_t composing;             /* 正在组合的原始拼音。text 是组合区显示。空串表示没有 */
} auri_preedit_t;

/* 提交：一次性晋升，携带 cursor_offset */
typedef struct auri_commit {
    uint32_t     size;
    uint32_t     _reserved0;             /* 显式 4 字节对齐填充（text 8 字节对齐），必须为 0 */
    auri_string_t text;
    int32_t      cursor_offset;         /* 相对提交文本末尾的光标位置：0=光标停在文本末尾；正=从末尾向后 N 字节；负=从末尾向前回退（-len=文本起始）；UTF-8 byte offset */
    uint32_t     _pad_tail;             /* 显式尾部填充（64 位总大小 40 字节，32 位 36 字节），必须为 0 */
} auri_commit_t;

/* 候选 */
typedef struct auri_candidate {
    uint32_t     size;
    uint32_t     _reserved0;             /* 显式 4 字节对齐填充（text 8 字节对齐），必须为 0 */
    auri_string_t text;
    auri_string_t label;                 /* 选择键，可空 */
    auri_string_t reading;               /* 读音（v7 追加）。仅**整词命中**的候选填充；组合路径为空（零长）。
                                          * 与 text/label 同 arena、同借用寿命（有效至下一次 output 帧），宿主 MUST NOT free。
                                          * 模糊/纠错可为内嵌串（如「随(suí)时」）；Bridge 将其嵌进候选 text。
                                          * 紧凑带调拼音不进组合区 hint，也不占用独立读音列。 */
} auri_candidate_t;

/* v5（无 reading）的定型尺寸：56 / 48。消费者可用它识别"旧生产者"。 */
#define AURI_CANDIDATE_V5_SIZE  (sizeof(void*) == 8 ? 56u : 48u)

/* 消费者可接受的**最旧**步长 = v5 尺寸。
 * `baseline <= item_stride < sizeof(auri_candidate_t)` ⇒ 截断拷贝（旧生产者 + 新消费者，reading 视为空）；
 * `item_stride < baseline` ⇒ 保守忽略 items。
 * 注：v7 为同代发布（runtime 与数据包同版本），此容忍仅为纵深防御，不构成兼容承诺。 */
#define AURI_CANDIDATE_BASELINE_SIZE ((uint32_t)AURI_CANDIDATE_V5_SIZE)

/* 候选列表容器：items 按 item_stride 动态步长寻址（同 spans 的版本化安全规则） */
typedef struct auri_candidates {
    uint32_t     size;
    uint32_t     _reserved0;             /* 显式 4 字节对齐填充（items 指针 8 字节对齐），必须为 0 */
    const void  *items;                  /* auri_candidate_t 数组，按 item_stride 寻址 */
    uint32_t     item_stride;            /* 元素步长（双向兼容，同 span_stride 契约；< AURI_CANDIDATE_BASELINE_SIZE → 保守忽略 items） */
    uint32_t     num;
    uint32_t     page;
    uint32_t     highlighted;           /* 高亮索引；AURI_NO_HIGHLIGHT 或 >= num → 无高亮 */
} auri_candidates_t;

typedef struct auri_prediction auri_prediction_t;

/* 输出帧：返回给宿主的一次性结果。帧由 Runtime 持有（Borrow 语义），宿主 MUST NOT 释放。
 * 同步槽指针在下一次同 sid 同步调用前有效；FrameReady 槽仅在回调动态作用域内有效。 */
typedef struct auri_output {
    uint32_t             size;
    auri_disposition_t    disposition;   /* 仅对输入类 I 入口有事件含义；观察类 E 返回帧必须忽略 */
    const auri_preedit_t  *preedit;      /* 可空，Runtime 拥有（随帧级联回收） */
    const auri_candidates_t *candidates; /* 可空，Runtime 拥有（随帧级联回收） */
    const auri_commit_t   *commit;       /* 可空，Runtime 拥有；FrameReady 帧 MUST 为空 */
    const auri_epoch_t   *epoch;         /* 指针化：auri_epoch_t 版本扩展不漂移 mode/error 偏移；Runtime 拥有 */
    auri_mode_t           mode;          /* 工作模式位掩码（见 §2 枚举） */
    auri_status_t         error;         /* 非 AURI_SUCCESS 时=失败诊断 */
    uint64_t             frame_id;      /* v5：会话内不复用；size==AURI_OUTPUT_V4_SIZE 时旧读者忽略此后字段 */
    uint32_t             execution_state; /* AURI_EXEC_COMPLETE=0；非 0=Refining(mask)；与 disposition 正交 */
    uint32_t             lock_obs;      /* Axis C：AURI_LOCK_OBS_*（Caps Known(true)）；非 InputMode */
    const auri_prediction_t *prediction; /* 可选 Ghost；不得改 preedit / Slot 0 / CommitTarget */
} auri_output_t;

struct auri_prediction {
    uint32_t     size;
    uint32_t     _reserved0;
    auri_string_t text;
    uint32_t     accept_mode; /* AURI_PRED_PHRASE | AURI_PRED_SUFFIX */
    uint32_t     _pad;
};

typedef struct auri_session_params {
    uint32_t size;
    uint32_t _reserved0;
    uint64_t frontend_instance_id; /* 非 0；Wrapper 重启必须换新值 */
    uint64_t seat_or_display_id;
} auri_session_params_t;

typedef struct auri_event_meta {
    uint32_t          size;
    uint32_t          _reserved0;
    auri_event_id_t   event_id;
    auri_generation_t context_generation;         /* Wrapper 签发；回退 → AURI_ERR_INVALID_ARG */
    auri_generation_t platform_object_generation;
} auri_event_meta_t;

typedef struct auri_presented_frame {
    uint32_t          size;
    uint32_t          _reserved0;
    auri_event_id_t   event_id;
    uint64_t          frame_id;
    auri_generation_t context_generation;
    auri_generation_t platform_object_generation;
    auri_status_t     evidence; /* 状态码投影，见 §4 映射；不证明 Host Mutation 成功 */
    uint32_t          _pad;
} auri_presented_frame_t;

typedef struct auri_host_outcome {
    uint32_t             size;
    uint32_t             _reserved0;
    auri_event_id_t      event_id;
    auri_serial_t        serial;
    uint32_t             _reserved1;
    auri_generation_t    expected_composition_generation; /* 绑定签发时的 composition_generation；0=不校验；MUST NOT 当作复合 Epoch（Amendment 0003 D2） */
    auri_generation_t    platform_object_generation;
    auri_host_op_state_t state;
    auri_status_t        reason;
} auri_host_outcome_t;
```

---



## 4. Representation Invariants（无歧义表示，不创造新语义）


| 类型                       | 表示不变式                                                                                                                                                                                                                                                                                                                                                                                                                         |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `auri_epoch_t`           | `session_uid` 标识会话；`context_generation` 标识上下文代次；`composition_generation` 标识组合代次（独立计数，不得复用 Core epoch）；`monotonic_seq` 仅在有效作用域内单调；`_reserved0` / `_reserved1` 必须为 0（显式对齐填充，防信息泄漏）                                                                                                                                                                                                                                              |
| `auri_string_t`          | `data` 为 UTF-8 字节序列；`len` 为 byte 长度；**无空终止假设**；`len == 0` 时 `data` 可为空；`_reserved0` 必须为 0；`_pad_tail` 必须为 0。入站 MUST 为合法 UTF-8 且不得含嵌入 `NUL`（`0x00`）；违规 → `AURI_ERR_INVALID_ARG`；禁止 lossy 替换/静默截断。所有权不由字段编码，唯一由位置约定决定：Runtime 产出 → Runtime 持有至 Session 回收；宿主 Q 回调产出 → 宿主持有至回调返回，Runtime 无条件深拷贝 |
| `auri_range_t`           | `start ≤ end`；两者均为 UTF-8 byte offset（隐式 `CoordinateSpace=Utf8Offset`）；`start > end` → `AURI_ERR_INVALID_ARG`；越界 → 保守失效                                                                                                                                                                                                                                                                                                         |
| `auri_rect_t`            | Logical Pixels + Scale Factor；禁止物理像素；`scale` 必须为有效正数（`scale > 0.0f` 且 `isfinite`），NaN/Inf → Adapter MUST fallback 1.0f                                                                                                                                                                                                                                                                                                        |
| `auri_caps_t`            | `levels[]` 固定容量 `AURI_CAP_MAX_DOMAINS`；每项 ∈ {FULL, PARTIAL, LIMITED, UNSUPPORTED, UNKNOWN}；未启用高索引域必须填 UNKNOWN；有效域由各索引独立判定                                                                                                                                                                                                                                                                                                     |
| `auri_commit_t`          | `cursor_offset` 基准点 = 提交文本**末尾**（End）：`0` = 光标停在末尾；正 = 从末尾向后 N 字节；负 = 从末尾向前回退（`-len` = 文本起始）；UTF-8 byte offset；`_reserved0` / `_pad_tail` 必须为 0                                                                                                                                                                                                                                                                               |
| `auri_preedit_t`         | `cursor` 必须满足 `cursor <= text.len`（UTF-8 byte offset），越界时接收方 MUST 安全回退（置 0 或 `text.len`）；`spans` 按 `span_stride` 动态步长寻址；`>= 期望 sizeof(auri_span_t)` → 直接寻址；`[AURI_SPAN_BASELINE_SIZE, 期望)` → MUST 用 memcpy 拷贝到零初始化本地结构体（严禁强转新版结构体，防 OOB）；`< AURI_SPAN_BASELINE_SIZE` → 保守忽略该可选字段（输出帧由 Runtime 产生，宿主为接收方，无返回错误通道）；`_reserved0` = `AURI_PREEDIT_KIND_*`；`_reserved1` = `AURI_PREEDIT_SURFACE_*` 位掩码（0 = 旧生产者，Bridge 按 kind 套默认）；`_pad_tail` 必须为 0                                                              |
| `auri_candidates_t`      | `items` 按 `item_stride` 动态步长寻址（同 span_stride 契约：`< AURI_CANDIDATE_BASELINE_SIZE` → 保守忽略 items）；`_reserved0` 必须为 0                                                                                                                                                                                                                                                                                                             |
| `auri_span_t`            | `start ≤ end`；两者均为 UTF-8 byte offset；`style` ∈ §2 枚举合法值                                                                                                                                                                                                                                                                                                                                                                       |
| `auri_candidate_t`       | `label` 可空（`label.data == NULL` 或 `label.len == 0` 表示无选择键）；**`reading` 仅整词命中的候选填充，组合路径为零长**（内存与寿命同 `text`/`label`：借用至下一帧，宿主 MUST NOT free）；`_reserved0` 必须为 0                                                                                                                                                                                                                                                                                                                                                 |
| `auri_prediction_t`      | `accept_mode` ∈ {`AURI_PRED_PHRASE`, `AURI_PRED_SUFFIX`}；不得改写同帧 preedit / Slot 0 / CommitTarget                                                                                                                                                                                                                                                                                                                               |
| `auri_session_params_t`  | `frontend_instance_id != 0`；两字段由 Wrapper 显式供给，不得从原生指针推断                                                                                                                                                                                                                                                                                                                                                                       |
| `auri_event_meta_t`      | 硬上下文 E 入站令牌；`context_generation` 由 Wrapper 单调签发，回退拒绝                                                                                                                                                                                                                                                                                                                                                                          |
| `auri_presented_frame_t` | 只推进呈现观察；`evidence` 按状态码映射（下表），不得当作 Host Mutation 成功                                                                                                                                                                                                                                                                                                                                                                           |
| `auri_host_outcome_t`    | `state` ∈ §2 Host Outcome 枚举；`SUBMITTED` / `UNKNOWN` 非终端；仅 `OBSERVED` 为成功终端；`expected_composition_generation` 为 Generation（非 Epoch），`0`=不校验                                                                                                                                                                                                                                                                                 |
| `auri_output_t`          | `preedit` / `candidates` / `commit` / `epoch` / `prediction` 可空且 Runtime 拥有；`error == AURI_SUCCESS` 时帧为语义输出；`error != AURI_SUCCESS` 时 `disposition` 保守置 `AURI_DISPO_PASSED_THROUGH`。`frame_id` 会话内不复用；`execution_state` 与 disposition 正交。平台可发出的 disposition 只可为 `PASSED_THROUGH | CONSUMED`。输入类 I 入口的 disposition 才有事件含义；观察类 E 返回帧上的 disposition 为保守表示值，Wrapper MUST 忽略。FrameReady 帧的 `commit` MUST 为空，且不得触发 H Host Mutation。 |
| 所有结构体                    | 首字段 `uint32_t size`；**生产者 MUST 将** `size` **初始化为自身** `sizeof(struct)`；接收方 MUST 校验 `size ≥ 最小必要字段`，不足 → `AURI_ERR_INVALID_ARG`                                                                                                                                                                                                                                                                                                 |


`size` **字段初始化与接收方校验**：`auri_output_t` 及其内部子对象（preedit/candidates/commit/epoch/prediction）由 Runtime 生产，Runtime 负责初始化 `size`；作为入参或 Q 回调 out 的复合结构体（`auri_caps_t`* / `auri_range_t*` / `auri_rect_t*` / `auri_string_t*` / `auri_session_params_t*` / `auri_event_meta_t*` / `auri_presented_frame_t*` / `auri_host_outcome_t*`）由**调用方**在传入前初始化 `size`（见 §10.1）。接收方禁止依赖 `size` 之外的方式推断结构体版本。

**stride 基线（**`AURI_SPAN_BASELINE_SIZE` **/** `AURI_CANDIDATE_BASELINE_SIZE`**）**：基线 = **该元素结构体首个定型版本的 `sizeof`**（`auri_span_t` = 16；`auri_candidate_t` = **`AURI_CANDIDATE_V5_SIZE` = 56 / 48**，即 v7 追加 `reading` 之前的尺寸），为固定历史常量，不随未来版本变化。消费者以自身编译期 `sizeof` 为「期望」；append-only 演进下生产者 MUST 保证 `stride >= 基线`；`stride < 基线` 仅在二进制降级混用或数据损坏时出现，按保守忽略处理。

**PresentedFrame.evidence 映射**（字段保持 `auri_status_t`，不改变 v5 布局）：`AURI_SUCCESS` → `Observed`；`AURI_ERR_TIMEOUT` / `AURI_ERR_UNAVAILABLE` → `Unknown`；`AURI_ERR_STALE` / `AURI_ERR_HOST_REJECTED` / `AURI_ERR_CANCELLED` / 其余 `AURI_ERR_*` → `Rejected`。此观察只证明呈现，不证明 Host Mutation。

**reserved / _pad 字段语义**：`_reserved`* / `_pad_tail` 由**生产者 MUST 置 0**（防信息泄漏）；接收方 MUST NOT 解释或依赖其值，且 MUST NOT 因非 0 值拒绝（防御性容忍——旧生产者可能未按本规范清零）。

**UTF-8 码点边界不变量**：所有跨 FFI 传递的 `auri_len_t` 偏移/长度参数，所指位置 MUST NOT 切断多字节 UTF-8 码点（即所指字节不得为 `10xxxxxx` 延续字节）。违规者由接收方防御性对齐到最近合法码点边界，或返回 `AURI_ERR_INVALID_ARG`。

**布尔不变量（auri_bool_t）**：跨边界传输 MUST 仅为 0（false）或 1（true）；C 宿主调用方传入前 MUST 经 `(val != 0) ? 1 : 0` 标准化；Rust 接收方严禁 `transmute::<u8, bool>`，MUST 显式 `val != 0` 判定（防 UB）。

**候选高亮哨兵**：`auri_candidates_t.highlighted == AURI_NO_HIGHLIGHT` 或 `>= num` 时，均表示无条目高亮（区分「未选中」与「选中第 0 项」）。

**Surrounding Delete Clamping**：`delete_surrounding` 中若 `before`/`after` 请求字节数超出宿主实际文本边界，宿主 MUST 将删除范围截断至文本起始/末尾（Saturating Delete）并返回 `AURI_SUCCESS`；MUST NOT 返回 `AURI_ERR_INVALID_RANGE` 拒绝。

**Keycode 编码不变量**：`keycode` 统一采用 XKB / X11 Keysym 编码；Windows/macOS/Android Adapter MUST 在跨边界前将平台 Native VK/Scancode 转换为规范 Keysym（Space=0x0020，Enter=0xFF0D，Backspace=0xFF08）。

**候选翻页方向不变量**：`auri_e_candidate_page.direction > 0` = 向后翻页（Next）；`< 0` = 向前翻页（Previous）；`== 0` 为非法输入 → `AURI_ERR_INVALID_ARG`。

**E-Surrounding 坐标系**：`auri_e_surrounding_text` 的 `cursor` / `anchor` 同样必须为相对 `text->data[0]` 的局部 UTF-8 byte offset（`0 <= cursor/anchor <= text->len`）。

**输出帧指针不变量（OOM 契约）**：所有返回 `const auri_output_t`* 的入口点的返回规则：

1. 致命分配失败（OOM）→ 返回静态保守错误帧（非 NULL）：`disposition = PASSED_THROUGH`，可选载荷为空，`error = AURI_ERR_NO_MEMORY`；
2. 非致命错误（如 `AURI_ERR_INVALID_RANGE` / `AURI_ERR_INVALID_SESSION`）→ MUST 返回有效指针，诊断经 `out->error` 携带，且 `out->disposition` 保守置 `AURI_DISPO_PASSED_THROUGH`；
3. 调用方统一模式：读取返回帧；同步槽在下一次同 sid 同步调用前有效。FrameReady 使用独立 Enhancement 槽，且该帧 MUST NOT 携带新 commit 或引发 H Host Mutation。宿主 MUST NOT 释放。

> `auri_e_ack` / `auri_e_host_outcome` 返回 `auri_status_t`（完成信号），不受本契约约束。`auri_e_ack` 是缩减剖面：`AURI_SUCCESS` 映射为 `Observed`，其它映射为 `Rejected`。完整证据走 `auri_e_host_outcome`。`SUBMITTED` 与 `UNKNOWN` 不得经缩减剖面伪造为成功。

---



## 5. Encoding Rules

```text
string encoding → UTF-8 为规范编码；UTF-16 / UTF-32 当前不使用
byte order      → little-endian（目标平台约定）；跨平台字节序由绑定层处理，ABI 层不携带多字节序
text unit       → 区分 code point / code unit / grapheme cluster；offset 一律 UTF-8 byte
keycode         → 统一采用 XKB / X11 Keysym 编码；平台 Native VK/Scancode 由 Adapter 在跨边界前转换
serialization   → 跨边界负载为结构体值拷贝（repr(C)），禁止宿主平台私有序列化格式
string passing  → length-prefixed（auri_string_t）；null-terminated 不采用
```

分层：

```text
semantic encoding  → 由上层语义规范决定，ABI 只能编码不能创造语义
mechanical encoding → 由 ABI 规定（UTF-8 字节序列、定宽整数、little-endian）
```

---



## 6. Layout Rules

```text
C ABI layout → 成员顺序 = 声明顺序（repr(C) 等价）；padding 按目标平台 ABI 规则，由编译器确定
fixed width  → 跨边界禁止 native int / long / size_t；一律 stdint.h 定宽
alignment    → 结构体以最大成员对齐；显式 reserved 字段维持 8 字节对齐（如 auri_epoch_t）
padding      → 禁止 #pragma pack 等平台私有打包机制
opaque handle → auri_runtime_t 仅暴露指针，禁止暴露内部布局
```



### 6.1 结构体 sizeof 参考表（用于调试 / 测试 / 版本校验）

> 64 位按指针 8 字节、`uint64_t` 对齐 8 计算；32 位按指针 4 字节、`uint64_t` 对齐 4（System V i386）计算。跨 ABI 唯一权威为编译器 `sizeof`；本表仅供基线校验。


| 结构体                      | 64 位 sizeof | 32 位 sizeof | 对齐（64/32） |
| ------------------------ | ----------- | ----------- | --------- |
| `auri_epoch_t`           | 40          | 40          | 8 / 4     |
| `auri_string_t`          | 24          | 20          | 8 / 4     |
| `auri_range_t`           | 12          | 12          | 4         |
| `auri_rect_t`            | 24          | 24          | 4         |
| `auri_caps_t`            | 132         | 132         | 4         |
| `auri_span_t`            | 16          | 16          | 4         |
| `auri_preedit_t`         | 88          | 76          | 8 / 4     |
| `auri_commit_t`          | 40          | 36          | 8 / 4     |
| `auri_candidate_t`       | 80          | 68          | 8 / 4     |
| `auri_candidates_t`      | 32          | 28          | 8 / 4     |
| `auri_output_t`          | 72          | 52          | 8 / 4     |
| `auri_host_callbacks_t`  | 104         | 56          | 8 / 4     |
| `auri_prediction_t`      | 40          | 36          | 8 / 4     |
| `auri_session_params_t`  | 24          | 24          | 8         |
| `auri_event_meta_t`      | 32          | 32          | 8         |
| `auri_presented_frame_t` | 48          | 48          | 8         |
| `auri_host_outcome_t`    | 48          | 48          | 8         |


---



## 7. Ownership & Lifetime



### 7.1 单一所有权

每块跨 FFI 边界的内存 MUST 有且仅有一个所有者；所有权转移 MUST 显式，禁止隐式转移。

### 7.2 会话绑定借用（谁创建，谁持有）

```text
Rust Runtime 分配的输出帧内存 MUST 由 Rust Runtime 持有并释放（Session 独占所有权）。
返回的 const auri_output_t* 为**借用**（Borrow），生命周期绑定到 Session：
「在下一次同 sid 调用前有效」；宿主 MUST NOT 释放，也不得跨调用持有。
MUST NOT 跨 DLL / SO 边界 free（不同模块可能链接不同 CRT/allocator）。
```

```c
/* 帧由 Runtime 绑定到 Session 持有，下一次同 sid 调用时覆盖；Session 销毁时回收整个帧池（零分配 Arena）。
 * 宿主 MUST NOT 释放，禁止对嵌套字符串单独 free。 */
```

> **Python 封装约束**：返回的 C 指针 MUST 在「借用作用域」内完成读取（用 context manager 界定，如 `safe_auri_output`），**不跨调用持有**；禁止对帧内嵌套字符串单独 free。本模型下泄漏已被 Session 自动回收结构性消除。

> **借用生命周期强约束**：`const auri_output_t`* 仅在下一次**同 sid** 调用前有效；跨调用持有并解引用是未定义行为。**注意 stale read 风险**：帧由 Session 的零分配 Arena **复用**（非释放），越界读取的后果是读到下一帧内容或已重写字节——**静默逻辑错误，非 segfault**，比 use-after-free 更隐蔽。宿主若需跨帧保留字符串，MUST 自行 Deep Copy。

> **零分配 Arena（性能强化，非安全语义变更）**：输出帧及子结构（preedit/commit/epoch/candidates）内联在 Session 绑定的帧池中，候选 items 与字符串字节经 `Vec` 复用（`clear` 保留 capacity）。首次按键惰性分配一次，之后每键边界层零堆分配；帧指针稳定（帧池在堆上）。借用契约不变。



### 7.3 两种许可模型


| 模型                   | 适用                               | 所有权语义            | 释放责任            |
| -------------------- | -------------------------------- | ---------------- | --------------- |
| POD 值语义（OwnedValue）  | 小数据：键码 / 坐标 / 短字符串 / 状态标志        | 值传递，随调用转移        | 接收方自行管理         |
| 不透明租约句柄（OpaqueLease） | 大缓冲区：文档快照 / 上下文快照（**v2 未物化，预留**） | 引用计数或索引，绑定 Epoch | 持有方显式 `release` |




### 7.4 异步内存规则

```text
异步事务 MUST NOT 跨 FFI 传递无法证明生命周期安全的原始借用指针。
  同步调用栈  → MAY 短暂借用（调用返回前指针有效）
  异步回调    → MUST 使用 OwnedValue（或未来 OpaqueLease，v2 预留）
```

禁止场景：异步回调持有同步调用栈上的借用指针；Epoch 逐出后访问已释放内存（Use-After-Free）。

### 7.5 Epoch / Sequence Token Rule

凡涉及 `state mutation / context query / cursor operation / async result association` 的 ABI，MUST 携带或返回作用域 Epoch / Sequence Token。MUST NOT 把本应具有作用域的 Epoch 降级为裸全局整数。

**H 回调时机与令牌**：`delete_surrounding` / `set_selection` / `set_composing_region` 由 Runtime 在同步 Base Frame **返回之后**发出（单写者、同线程），携带 `auri_session_id_t` + `auri_serial_t`。回调返回 `AURI_SUCCESS` 只表示 Wrapper 已接受（`Submitted`），不是 Host 已应用。终端证据 MUST 经 `auri_e_host_outcome`；缩减剖面可用 `auri_e_ack`。`set_candidate_window` 是 presentation-only fire-and-forget：无 serial，无 Outcome 路径，返回值不进入证据状态机。

**ACK 令牌**：`auri_e_ack` 的 `serial` 统一使用 `auri_serial_t`（同一 Epoch 内局部单调）；`auri_event_id_t` 由 Wrapper 在 I/E 入站事件上签发（会话内唯一、跨 Epoch 去重），二者 MUST NOT 互替（详见 §1.1 语义类型分离）。

### 7.6 对象分类标注

每个跨边界对象显式归入：`owned / borrowed / immutable view / mutable view / opaque handle / value object`，并标注 `owner / borrower / creation scope / validity scope / release mechanism / thread affinity / mutation permission`。

### 7.7 Runtime 导出函数（Adapter → Runtime：S / I / E 入口点）

```c
/* 实例与回调注册 */
auri_status_t     auri_create(const auri_host_callbacks_t *callbacks, void *ctx, auri_runtime_t **out_rt);
void              auri_destroy(auri_runtime_t *rt);

/* S：会话/生命周期 */
auri_status_t     auri_create_session(auri_runtime_t *rt, auri_session_id_t *out_sid); /* 缩减剖面：合成 frontend_instance_id=1, seat_or_display_id=0；不得主张 AppContextKey 隔离 */
auri_status_t     auri_create_session_ex(auri_runtime_t *rt, const auri_session_params_t *params, auri_session_id_t *out_sid); /* 架构完整路径 */
auri_status_t     auri_destroy_session(auri_runtime_t *rt, auri_session_id_t sid);
auri_status_t      auri_activate(auri_runtime_t *rt, auri_session_id_t sid, const auri_caps_t *caps);
auri_status_t      auri_deactivate(auri_runtime_t *rt, auri_session_id_t sid);
auri_status_t      auri_session_set_cloud_transport_fd(auri_runtime_t *rt, auri_session_id_t sid, int32_t raw_fd); /* ADR-0019 §6：注入已连接 AF_UNIX 流套接字作云 helper transport；raw_fd<0 清除为 Noop；F_DUPFD_CLOEXEC 后 runtime 自持（调用方自行关闭原 fd）；进程级（单 CloudMux 连接），sid 仅校验存活；非 socket→INVALID_ARG；加法导出 */
const auri_output_t* auri_reset(auri_runtime_t *rt, auri_session_id_t sid);  /* 宿主硬重置：必返有效帧；OOM 返回静态保守错误帧，永不 NULL */
const auri_output_t* auri_toggle_punct_width(auri_runtime_t *rt, auri_session_id_t sid); /* Direct ASCII 全/半；Native 忽略；加法导出，不改既有 struct */
const auri_output_t* auri_toggle_output_script(auri_runtime_t *rt, auri_session_id_t sid); /* 简/繁；加法导出 */
const auri_output_t* auri_toggle_input_mode(auri_runtime_t *rt, auri_session_id_t sid); /* Native ↔ Direct；面板中/英；加法导出，非 Shift 模拟 */
const auri_output_t* auri_reload_config(auri_runtime_t *rt, auri_session_id_t sid); /* 重读 overlay 并 set_config；加法导出 */

/* I：输入处理；event_id 为 Wrapper 签发的全局事件去重幂等键（跨 Epoch 唯一）。
 * 返回 Runtime 借出的输出帧，宿主 MUST NOT 释放（见 §7.2 借用语义）。 */
const auri_output_t* auri_process_key(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id,
                                         uint32_t keycode, auri_modifier_t modifiers, auri_bool_t is_press);
/* 直接文本注入（移动端/软键盘/死键组合）：返回输出帧，同 process_key */
const auri_output_t* auri_process_text(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, const auri_string_t *text);

/* I 面仅此二入口。Adapter 只做 keymap / 编码归一；不得把按键先判成
 * InsertText / DeleteBackward / CommitClause 再另开入口。IME 语义由 Runtime
 * 按 CoreState 组成。焦点、周边文本、点选候选、证据走下面的 E，不得塞进 process_key。 */

/* E：宿主事件推送（Adapter → Runtime）——所有入站事件（除 e_ack）返回输出帧，允许上下文破坏时同步输出重置帧；
 * event_id 为 Wrapper 签发的全局去重幂等键（同 I 入口） */
const auri_output_t* auri_e_focus(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, auri_bool_t focused, auri_focus_reason_t reason); /* 不携带 ContextGeneration，不得推进该代次 */
const auri_output_t* auri_e_candidate_selected(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, uint32_t index);
const auri_output_t* auri_e_candidate_page(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, int32_t direction);
const auri_output_t* auri_e_candidate_deleted(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, uint32_t index);
const auri_output_t* auri_e_surrounding_text(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, const auri_string_t *text, auri_len_t cursor, auri_len_t anchor);
const auri_output_t* auri_e_selection(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, auri_len_t start, auri_len_t end);
const auri_output_t* auri_e_content_type_changed(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, auri_input_hint_t hint, auri_input_purpose_t purpose, auri_text_direction_t dir); /* 不携带 ContextGeneration */
const auri_output_t* auri_e_caret_bounds(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, const auri_rect_t *rect);
const auri_output_t* auri_e_capability_changed(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, const auri_caps_t *caps);
const auri_output_t* auri_e_change_cause(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, auri_change_cause_t cause);
const auri_output_t* auri_e_repeat_info(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, uint32_t rate, uint32_t delay);
const auri_output_t* auri_e_available(auri_runtime_t *rt, auri_session_id_t sid, auri_event_id_t event_id, auri_bool_t available);
/* 纯异步完成信号，无状态输出（按 serial 关联，不携带 event_id）。
 * 调用时机：MUST 在触发该异步事务的入口（如 auri_process_key）完全返回后、由宿主在 Runtime 线程序列化调用；
 * MUST NOT 在 H/Q 回调内重入调用（受 §9 Adapter-Stash 重入守卫约束）。 */
auri_status_t      auri_e_ack(auri_runtime_t *rt, auri_session_id_t sid, auri_serial_t serial, auri_status_t result);
const auri_output_t* auri_e_focus_ex(auri_runtime_t *rt, auri_session_id_t sid, const auri_event_meta_t *meta, auri_bool_t focused, auri_focus_reason_t reason);
auri_status_t auri_set_app_identity(auri_runtime_t *rt, auri_session_id_t sid, const auri_string_t *app_id, const auri_string_t *process_name, const auri_string_t *wm_class, const auri_string_t *appimage); /* 不改 focus_ex；不调用则身份为空 */
const auri_output_t* auri_set_mode_scope(auri_runtime_t *rt, auri_session_id_t sid, uint32_t scope); /* 0 共享，1 按应用，2 按上下文 */
auri_status_t auri_reload_app_identity(auri_runtime_t *rt, auri_session_id_t sid); /* 重读 app-identity.d，失败保留上一份 */
const auri_output_t* auri_e_content_type_changed_ex(auri_runtime_t *rt, auri_session_id_t sid, const auri_event_meta_t *meta, auri_input_hint_t hint, auri_input_purpose_t purpose, auri_text_direction_t dir);
const auri_output_t* auri_e_presented_frame(auri_runtime_t *rt, auri_session_id_t sid, const auri_presented_frame_t *obs);
auri_status_t      auri_e_host_outcome(auri_runtime_t *rt, auri_session_id_t sid, const auri_host_outcome_t *outcome);
```

硬上下文 `ContextGeneration` 只经 `auri_event_meta_t` 进入：`auri_e_focus_ex`、`auri_e_content_type_changed_ex`、`auri_e_presented_frame`。无 `_ex` 的观察入口不得推进该代次。观察类 E 返回帧上的 `disposition` 无事件含义，Wrapper MUST 忽略。

---



## 8. Error Model



### 8.1 错误域（`auri_status_t`）

```c
enum {
    AURI_SUCCESS             =  0,
    AURI_OK                  =  0, /* 别名；规范正文以 AURI_SUCCESS 为准 */
    AURI_ERR_INVALID_SESSION = -1,
    AURI_ERR_INVALID_ARG     = -2,
    AURI_ERR_UNSUPPORTED     = -3,
    AURI_ERR_INVALID_RANGE   = -4,
    AURI_ERR_TIMEOUT         = -5,
    AURI_ERR_UNAVAILABLE     = -6,
    AURI_ERR_NO_MEMORY       = -7,
    AURI_ERR_INTERNAL        = -8,
    AURI_ERR_BUFFER_TOO_SMALL = -9,  /* 缓冲区/容量不足，需截断或扩大 */
    /* Amendment 0003 Class B：只追加，不改 -1..-9 含义 */
    AURI_ERR_STALE            = -10, /* 代次/前缀陈旧（≠ InvalidSession） */
    AURI_ERR_HOST_REJECTED    = -11, /* 宿主突变终端拒绝（配合 HOST_OP_REJECTED） */
    AURI_ERR_CANCELLED        = -12, /* 观察前取消 */
};
```



### 8.2 错误分类


| 分类                     | 对应错误码                                                                       | 说明                                               |
| ---------------------- | --------------------------------------------------------------------------- | ------------------------------------------------ |
| invalid caller input   | `AURI_ERR_INVALID_ARG`、`AURI_ERR_INVALID_RANGE`、`AURI_ERR_BUFFER_TOO_SMALL` | 调用方传入参数不合法                                       |
| semantic rejection     | `AURI_ERR_INVALID_RANGE`                                                    | 越界保守放弃                                           |
| stale state            | `AURI_ERR_STALE`                                                            | 代次/前缀过期（会话不存在仍用 `INVALID_SESSION`）            |
| host rejected          | `AURI_ERR_HOST_REJECTED`（常配 `HOST_OP_REJECTED`）                          | 宿主拒绝突变                                           |
| cancelled              | `AURI_ERR_CANCELLED`                                                        | 终端观察前取消                                         |
| unsupported capability | `AURI_ERR_UNSUPPORTED`                                                      | 能力域为 UNSUPPORTED；RECONVERSION 禁 Delete+Insert 模拟 |
| environment failure    | `AURI_ERR_TIMEOUT`、`AURI_ERR_UNAVAILABLE`、`AURI_ERR_NO_MEMORY`              | 运行时环境异常                                          |
| implementation failure | `AURI_ERR_INTERNAL`                                                         | 未分类的内部错误残余                                       |


> Runtime 内部的失败补偿阶梯（L1→L2→L3→L4）在 Runtime 内部完成；跨边界只暴露最终结果：成功或 `AURI_ERR_*` + 诊断。



### 8.3 禁止

MUST NOT 用 `NULL / false / 0 / empty string` 等模糊值隐藏规范错误。

### 8.4 Semantic ErrorCode → ABI 投影（Amendment 0003 D3）

Canonical Semantic Primitives `ErrorCode` 不在 C-ABI 上另开一套枚举；投影如下。平台 errno MUST NOT 穿透本边界。

| Semantic ErrorCode | ABI 投影 |
| --- | --- |
| `Success` | `AURI_SUCCESS` |
| `InvalidArgument` | `AURI_ERR_INVALID_ARG` |
| `InvalidSession` | `AURI_ERR_INVALID_SESSION` |
| `Unsupported` | `AURI_ERR_UNSUPPORTED` |
| `InvalidRange` | `AURI_ERR_INVALID_RANGE` |
| `Timeout` | `AURI_ERR_TIMEOUT` |
| `Unavailable` | `AURI_ERR_UNAVAILABLE` |
| `NoMemory` | `AURI_ERR_NO_MEMORY` |
| `Internal` | `AURI_ERR_INTERNAL` |
| `Stale` | `AURI_ERR_STALE` |
| `HostRejected` | `AURI_ERR_HOST_REJECTED`（通常同时 `host_op_state = REJECTED`） |
| `Cancelled` | `AURI_ERR_CANCELLED` |
| （容量不足） | `AURI_ERR_BUFFER_TOO_SMALL`（ABI 扩展；非原语表条目） |

`InvalidSession` 仅表示会话句柄无效/已销毁。代次回退、前缀不匹配、在途 composition 世代冲突 → `Stale`，不得再折叠进 `INVALID_SESSION`。

独立错误码追加属 Class B，不得改写上表既有码（含 -1..-9）的含义。

---



## 9. Concurrency Model

```yaml
concurrency:
  thread_affinity: runtime-affine    # 所有边界调用与回调在同一线程（单写者排序点）
  thread_safety: single-writer       # 无跨线程共享可观察态
  blocking: MUST_NOT_BLOCK           # 关键路径非阻塞
  reentrancy: FORBIDDEN              # 回调不得重入 Runtime
  reentrancy_guard: adapter-stash    # Adapter 在 H/Q 回调期间启用重入守卫，OS 同步级联事件入队暂存
  callback_context: runtime-thread   # 回调在 Runtime 线程同步执行
  ordering: monotonic-serial         # 单写者排序点，serial 单调
  async_completion: via-outcome      # Host 完成走 auri_e_host_outcome；Enhancement 经 frame_ready 投递
```

> ABI 只编码线程 / 重入 / 阻塞行为，不得重新定义语义。

**Adapter 重入隔离契约（Reentrancy Guard / Stash）**：宿主 Adapter 在执行 H/Q 回调期间 MUST 启用重入守卫；因回调触发的 OS 同步级联事件（如 TSF `OnEndEdit` / macOS `selectionDidChange`）MUST 在 Adapter 内部入队暂存（Stashed），直到当前 `auri_process_key` 调用完全返回后，方可串行派发进入 Runtime。

**Stash 边界（Q 查询豁免）**：Adapter-Stash 仅应用于**入站 E 事件**（`auri_e_`*，**含** `auri_e_ack`）；Q 类只读查询回调（`get_surrounding_text` / `get_caret_bounds` 等）执行期间 MUST NOT 向 Runtime 灌入 E 事件，但允许 Adapter 内部进行平台上下文只读访问（如 TSF `RequestEditSession` 只读 / Cocoa 属性读取），不得因 Stash 导致同步查询死锁或返回 `AURI_ERR_UNAVAILABLE`。`auri_e_ack` 受同一守卫约束：MUST 在触发入口完全返回后调用，MUST NOT 在 H/Q 回调内同步调用。

---



## 10. Callback ABI

回调采用**带生命周期语义的函数表**（禁止裸函数指针作为完整规范）：

```c
typedef struct auri_host_callbacks {
    uint32_t size;       /* = sizeof(auri_host_callbacks_t) */
    uint32_t _reserved0; /* 显式 4 字节对齐填充（64 位首函数指针 8 字节对齐），必须为 0 */

    /* H：帧无法表达的宿主文档突变；serial 供 auri_e_host_outcome / auri_e_ack 终结 */
    auri_status_t (*delete_surrounding)(void *ctx, auri_session_id_t sid, auri_serial_t serial, auri_len_t before, auri_len_t after);
    auri_status_t (*set_selection)(void *ctx, auri_session_id_t sid, auri_serial_t serial, auri_len_t start, auri_len_t end);
    auri_status_t (*set_composing_region)(void *ctx, auri_session_id_t sid, auri_serial_t serial, auri_len_t start, auri_len_t end);
    /* presentation-only fire-and-forget：无 serial、无 Outcome；返回值不进入证据状态机 */
    auri_status_t (*set_candidate_window)(void *ctx, auri_session_id_t sid, auri_bool_t show, const auri_rect_t *rect);

    /* Q：宿主状态查询 */
    auri_status_t (*get_surrounding_text)(void *ctx, auri_session_id_t sid, auri_len_t before, auri_len_t after,
                                         auri_string_t *out_text, auri_len_t *out_cursor, auri_len_t *out_anchor);
    auri_status_t (*get_text_range)(void *ctx, auri_session_id_t sid, auri_range_t *out);
    auri_status_t (*get_caret_bounds)(void *ctx, auri_session_id_t sid, auri_rect_t *out);
    auri_status_t (*get_selection)(void *ctx, auri_session_id_t sid, auri_range_t *out);
    auri_status_t (*get_content_type)(void *ctx, auri_session_id_t sid,
                                     auri_input_hint_t *out_hint, auri_input_purpose_t *out_purpose, auri_text_direction_t *out_dir);
    auri_status_t (*get_capability)(void *ctx, auri_session_id_t sid, auri_caps_t *out);
    auri_status_t (*is_candidate_popup_open)(void *ctx, auri_session_id_t sid, auri_bool_t *out);
    void (*frame_ready)(void *ctx, auri_session_id_t sid, uint64_t frame_id, const auri_output_t *borrowed_frame);
} auri_host_callbacks_t;
```

**输出通道主从分工**：IME 状态输出（preedit / candidates / commit / disposition）**唯一**经 `auri_output_t` 帧返回；带 serial 的 H 回调仅承载帧无法表达的宿主文档突变（`delete_surrounding` / `set_selection` / `set_composing_region`）。`set_candidate_window` 是呈现命令，不是 Host Mutation。MUST NOT 在 `auri_process_key` 内既调用突变回调又在帧中携带相同内容（防 Double-Commit / Double-Render）。FrameReady 帧 MUST NOT 携带新 commit，也 MUST NOT 引发 H Host Mutation。

### 10.1 回调属性

```text
callback identity      → auri_host_callbacks_t 函数表 + void *ctx（Adapter 私有上下文）
argument ownership     → const 入参借用；Q out 参数为宿主借用视图（仅当前同步回调期内有效）；返回非 AURI_SUCCESS 时调用方 MUST NOT 读取任何 out_* 参数
callback lifetime      → 注册于 auri_create，有效至 auri_destroy
invocation thread      → Runtime 线程（与 Runtime API 同线程，同步调用）
reentrancy             → FORBIDDEN（回调 MUST NOT 重入 Runtime）
ordering               → Input Critical 不发 H/Q；H 在 Base Frame 同步返回之后发出；Q 仅来自 Context Acquisition / Reconciliation
cancellation           → 回调不得在取消后调用
completion             → 宿主完成经 auri_e_host_outcome；缩减剖面可用 auri_e_ack
error propagation      → 回调返回 auri_status_t
```

**H 回调与 Outcome Evidence（serial 生命周期）**：

1. H 回调同步返回非 `AURI_SUCCESS` → 签发被拒绝，该 `serial` **即刻** `Rejected`，不进入在途表；宿主 MUST NOT 再为其调用 `auri_e_ack` / `auri_e_host_outcome`。
2. H 回调同步返回 `AURI_SUCCESS` → 仅表示 Wrapper 已接受请求（`Submitted`）。这不是 Host 已应用，也不是 `Observed`。Runtime 将该 serial 登记在途。
3. 终端证据只经 `auri_e_host_outcome`（完整）或 `auri_e_ack`（缩减剖面：`AURI_SUCCESS`→`Observed`，其它→`Rejected`）。TSF/IMK 若在允许的同步编辑会话中已经观察到应用或拒绝，仍 MUST 在当前入口返回后投递对应终端态；不得把回调返回值当成成功。
4. `SUBMITTED` 与 `UNKNOWN` 保持在途；仅 `OBSERVED` / `REJECTED` 终结 serial。超时无终端证据 → `Unknown` 并进入 Reconciliation。
5. `set_candidate_window` 不适用本条。

**Q 类回调 Out 参数契约（版本校验）**：仅适用于具有 `size` 字段的复合结构体指针（`auri_caps_t`* / `auri_range_t*` / `auri_rect_t*` / `auri_string_t*`）——调用方（Runtime）MUST 在传入前将首字段 `size` 初始化为自身 `sizeof(*out)`；宿主实现方 MUST 按 `out->size` 判定可安全写入的最大字段范围。标量指针（`auri_input_hint_t*` / `auri_input_purpose_t*` / `auri_bool_t*` / `auri_len_t*`）仅做非空校验。

**宿主借用视图（Host Borrowed View）**：Q 回调返回的 `out_text->data` 仅在当前同步回调执行期内有效（宿主内存）；Runtime MUST NOT 释放它；Runtime 如需持久化，MUST 在回调返回前将借用字节复制到 Runtime 自有内存（内部复制，不经 FFI）。

**宿主 out_text 缓冲区生命周期**：Q 回调同步执行，`out_text->data` 只需在回调返回前有效。宿主可在栈上 / Session TLS / arena 构造连续 UTF-8 视图，或临时 malloc 并在回调返回前自行释放（Runtime 在回调返回前已完成复制）。ABI 层绝不释放 `out_text->data`。

**回调内禁止重入 Runtime**：H/Q 回调实现方（宿主）MUST NOT 在回调执行期间调用任何 `auri_`* 入口点，仅允许写入宿主提供的 out 缓冲区与进行平台上下文只读访问；任何由回调触发的入站事件 MUST 经 Adapter-Stash 延迟到当前入口完全返回后派发。

**get_surrounding_text 坐标系**：`out_cursor` / `out_anchor` 必须为相对 `out_text->data[0]` 的**局部** UTF-8 byte offset（满足 `0 <= *out_cursor <= out_text->len`）；`out_anchor` 若超出切片边界，MUST clamp 到 0 或 `out_text->len`。

**回调函数表版本扩展调用安全**：

1. `auri_create` 时 MUST 校验 `callbacks->size >= offsetof(auri_host_callbacks_t, is_candidate_popup_open) + sizeof(void*)`（v2/v4 基线成员末尾）；不足 → 返回 `AURI_ERR_INVALID_ARG`（宿主未提供基线回调表）；
2. 调用尾部扩展回调前 MUST 校验 `callbacks->size >= offsetof(auri_host_callbacks_t, <fn>) + sizeof(void*)`；`size` 不足或函数指针为 NULL 时，Runtime MUST 按对应能力的 UNSUPPORTED 降级处理（跳过调用，不返回错误），禁止直接解引用。`size == AURI_HOST_CALLBACKS_V4_SIZE` 为无 FrameReady 的缩减剖面。



### 10.2 回调五问

```text
Who owns callback context?          → Adapter（void *ctx），由 Adapter 创建/销毁
When does callback become invalid?  → auri_destroy 之后
Can callback be invoked after cancellation? → NO
Can callback re-enter runtime?      → NO（reentrancy FORBIDDEN）
Can callback occur after epoch invalidation? → NO（Epoch 逐出后租约确定性失效）
```

---



## 11. Versioning Design



### 11.1 三层版本模型

```text
semantic version            → 语义版本，与 ABI 表示无关
ABI representation version  → AURI_ABI_VERSION（结构体布局破坏性变更时 +1）
binary compatibility version → 结构体 data_size 前缀 + 尾部追加字段保证
```

```c
#define AURI_ABI_VERSION 5u   /* ABI 主版本：v5 = Amendment 0002 架构对齐 */
```



### 11.2 兼容性规则

```text
forward compatibility  → 新字段只在结构体尾部追加；旧消费者忽略未知尾部字段
backward compatibility → 旧符号保留；函数只增不改
struct extension rules → 首字段 uint32_t size；读取方校验 size ≥ 最小必要字段，不足 → AURI_ERR_INVALID_ARG
enum extension rules   → 枚举值全量显式固定（禁止隐式自增）；新增域追加到新索引，既有值不变；能力数量以 levels[] 各索引独立判定（不依赖可变哨兵）
optional field rules   → 可空字段以指针表示，缺失 → 保守默认
feature detection      → `auri_caps_t` 能力快照作为运行时特性探测
version negotiation    → 编译期 `AURI_ABI_VERSION` 宏对齐（头文件/库共享同一宏，主版本不一致由绑定层链接/加载期拒绝）；运行时特性经 `auri_caps_t` 探测；强行混用主版本 → `AURI_ERR_INVALID_SESSION`
```



### 11.3 扩展约束

```text
Old semantics remain valid          — 旧语义保持有效
Old consumers 不观察 invented semantics  — 旧消费者不观察新发明的语义
New fields 不静默改变旧含义           — 新字段不静默改变旧含义
```



### 11.4 变更分类

```text
Class A — 非语义表示变更（alignment / padding 优化）→ 仍需兼容性验证
Class B — ABI 兼容扩展（新增 optional 字段 / 能力 / 版本化入口）→ 不改变既有语义
Class C — ABI 破坏变更（字段含义 / 所有权 / 生命周期 / 错误 / 排序 / 线程 / 回调语义）→ 需要主版本号递增
```



### 11.5 变更历史


| 日期   | 版本 | 分类  | 变更内容 |
| ---------- | ------ | ------- | ---------- |
| 2026-09-28 | v0→v5  | Class C | 基线  |



