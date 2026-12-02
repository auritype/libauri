//! Engine configuration values (`CoreConfig`) — internal defaults + JSON overlay.
//!
//! Planes produce / parse these values. Runtime consumes them and MUST NOT
//! depend on the Configuration Plane implementation.
//!
//! - prune knobs (`max_syllable_beam` / `beam_width`) stay engine-internal
//! - `length_norm_alpha` is JSON-overridable for A/B
//! - missing JSON fields keep defaults (partial overlay)

use serde::{Deserialize, Serialize};

use crate::code_space::TableId;
use crate::neural::{NeuralModelKind, NeuralPolicy};
use crate::snapshots::{InputScheme, ShuangpinScheme};

/// 默认模糊对键（"a-b" 格式，与 foundation fuzzy defaults 对应）
///
/// 经 `CoreConfig::fuzzy_pairs` 暴露，前端可按需裁剪（空列表 = 关闭模糊音）。
pub const DEFAULT_FUZZY_PAIR_KEYS: &[&str] = &[
    "n-l", "f-h", "zh-z", "ch-c", "sh-s", "r-l", "an-ang", "en-eng", "in-ing", "ian-iang",
    "uan-uang",
];

/// ROW2 精确候选每页条数 —— **固定 5**（三行面板：键 1–5；不可配置）。
///
/// 同源消费方：`CoreConfig::default()` 与 serde 缺省回调 `default_page_size()`、
/// kernel `CompositionState::default()`。任何新代码都 MUST NOT 再写死其它字面量。
///
/// 跨语言镜像（无法 `use`，改动时必须同步）：
/// - `bridge/src/auri/preference/user_config.py` → `DEFAULT_PAGE_SIZE`
pub const DEFAULT_PAGE_SIZE: usize = 5;

/// `page_size` 合法下界（含端点）。三行面板冻结后与 [`DEFAULT_PAGE_SIZE`] 相同。
pub const PAGE_SIZE_MIN: usize = 5;

/// `page_size` 合法上界（含端点）。三行面板冻结后与 [`DEFAULT_PAGE_SIZE`] 相同。
pub const PAGE_SIZE_MAX: usize = 5;

/// 输出脚本（简/繁）—— OutputPolicy §4.3-9 协议值类型
///
/// `OutputPolicy` 变更 = 纯 re-render（不修改 CompositionState）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutputScript {
    #[default]
    Simplified,
    Traditional,
}

impl OutputScript {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Simplified => Self::Traditional,
            Self::Traditional => Self::Simplified,
        }
    }
}

/// Direct 模式下的 ASCII 宽度（字母、数字、标点）。
///
/// Native 不读此字段：标点一律走中文标点映射（见 `HALF_TO_CN_PUNCT`），字母数字一律半角。
/// `Full` = Direct 下 Runtime 提交 Unicode 全角 ASCII（U+FF01–U+FF5E）与全角空格。
/// 变更 = OutputOnly（不修改 CompositionState）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PunctWidth {
    #[default]
    Half,
    Full,
}

impl PunctWidth {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Half => Self::Full,
            Self::Full => Self::Half,
        }
    }
}

/// 输出策略配置（Output 域：简繁/宽度/标点/提交风格；变更 = OutputOnly，纯 re-render）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    /// 输出脚本（简/繁）
    pub output_script: OutputScript,
    /// Direct 下的 ASCII 宽度（半/全角；默认 Full）。Native 标点走中文标点表，不读此字段。
    pub punct_width: PunctWidth,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            output_script: OutputScript::Simplified,
            punct_width: PunctWidth::Full,
        }
    }
}

/// 半角 → 中文标点映射（常见中文输入法「中文标点」模式）。
///
/// 这不是「全角 ASCII」映射（后者见 [`ascii_full_width`]）。
/// `@` `#` `%` `&` `*` `-` `=` `+` `|` `` ` `` `/` 等默认不在此表，
/// Direct / 半角透传场景保持半角（不做 Native 内容猜测）。
static HALF_TO_CN_PUNCT: &[(&str, &str)] = &[
    (",", "，"),
    (".", "。"),
    (";", "；"),
    (":", "："),
    ("?", "？"),
    ("!", "！"),
    ("(", "（"),
    (")", "）"),
    ("[", "【"),
    ("]", "】"),
    ("<", "《"),
    (">", "》"),
    ("\\", "、"), // 顿号：常见输入法由反斜杠键产出（逗号仍是 ，）
    ("$", "￥"),  // 中文标点常见映射；美元/代码/URL 场景需半角时走透传或英标点模式
    ("^", "……"),  // 常见 Shift+6
    ("_", "——"),  // 常见 Shift+-
    ("~", "～"),
];

/// 半角透传中通常必须保持半角的符号（刻意不进 [`HALF_TO_CN_PUNCT`]）。
#[cfg(test)]
const KEEP_HALF_WIDTH: &[char] = &['@', '#', '%', '&', '*', '-', '=', '+', '|', '`', '/'];

/// 半角标点 → 中文标点串（无映射返回 None；`……` / `——` 为多字符）。
///
/// 历史名 `punct_full_width` 保留：实际语义是中文标点，不是全角 ASCII。
pub fn punct_to_cn(ch: char) -> Option<&'static str> {
    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    HALF_TO_CN_PUNCT
        .iter()
        .find(|(h, _)| *h == s)
        .map(|(_, cn)| *cn)
}

/// [`punct_to_cn`] 的别名（兼容既有调用方）。
pub fn punct_full_width(ch: char) -> Option<&'static str> {
    punct_to_cn(ch)
}

/// 中文标点单字符 → 半角（无映射返回原字符）。
///
/// 多字符序列（`……` / `——`）请用 [`convert_punct_width`]；本函数只处理单码点。
pub fn punct_half_width(ch: char) -> char {
    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    HALF_TO_CN_PUNCT
        .iter()
        .find(|(_, cn)| *cn == s)
        .and_then(|(h, _)| h.chars().next())
        .unwrap_or(ch)
}

/// 标点宽度转换（Native 提交物化）：
/// Full → 半角标点转中文标点（可多字符）；Half → 中文标点归一为半角。
/// 不转换拉丁字母与数字；不在映射表内的符号保持原样。
pub fn convert_punct_width(text: &str, width: PunctWidth) -> String {
    match width {
        PunctWidth::Full => {
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                match punct_to_cn(c) {
                    Some(cn) => out.push_str(cn),
                    None => out.push(c),
                }
            }
            out
        }
        PunctWidth::Half => {
            let mut out = String::with_capacity(text.len());
            let mut rest = text;
            while !rest.is_empty() {
                // 最长前缀优先（…… / —— 为多码点，不能被单码点规则拆开）。
                let mut best: Option<(&str, &str)> = None;
                for &(half, cn) in HALF_TO_CN_PUNCT {
                    if rest.starts_with(cn) && best.map_or(true, |(_, prev)| cn.len() > prev.len())
                    {
                        best = Some((half, cn));
                    }
                }
                if let Some((half, cn)) = best {
                    out.push_str(half);
                    rest = &rest[cn.len()..];
                } else {
                    let mut chars = rest.chars();
                    out.push(chars.next().expect("rest non-empty"));
                    rest = chars.as_str();
                }
            }
            out
        }
    }
}

/// Direct 全角：ASCII 可打印字符 → Unicode 全角形；空格 → U+3000。
/// 无映射（控制符、非 ASCII）返回 `None`。
pub fn ascii_full_width(ch: char) -> Option<char> {
    match ch {
        ' ' => Some('\u{3000}'),
        '\u{0021}'..='\u{007E}' => char::from_u32(u32::from(ch) + 0xFEE0),
        _ => None,
    }
}

fn default_async_role_enabled() -> bool {
    true
}

fn default_lexicon_root() -> String {
    "/usr/share/auritype/lexicons".into()
}

fn default_emoji_dict_path() -> String {
    "/usr/share/auritype/emoji/emoji.bin".into()
}

fn default_page_size() -> usize {
    DEFAULT_PAGE_SIZE
}

fn default_user_learning_enabled() -> bool {
    true
}

fn default_correction_enabled() -> bool {
    true
}

fn default_segment_habit_enabled() -> bool {
    true
}

fn default_replacement_enabled() -> bool {
    true
}

fn default_input_history_enabled() -> bool {
    true
}

fn default_prefix_completion_enabled() -> bool {
    true
}

fn default_user_dict_size_penalty() -> bool {
    true
}

fn default_init_chinese() -> bool {
    true
}

fn default_hotkey_punct_width() -> String {
    "shift+space".into()
}

fn default_max_obs_penalty() -> f64 {
    12.0
}

fn default_score_weight_memory() -> f64 {
    0.15
}

fn default_hotkey_output_script() -> String {
    "ctrl+shift+f".into()
}

/// Z key policy for table schemes.
///
/// `Commercial` is the product default: idle Z repeats the last candidate
/// surface, and Z inside a 1–3 code buffer is a wildcard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ZBehavior {
    Passthrough,
    Repeat,
    Wildcard,
    #[default]
    Commercial,
}

/// Wubi table-scheme configuration (P5 minimum; TOML wiring lands in P7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WubiConfig {
    pub variant: TableId,
    pub auto_commit_unique: bool,
    pub top_commit_on_overflow: bool,
    pub select_keys_enabled: bool,
    pub z_behavior: ZBehavior,
}

impl Default for WubiConfig {
    fn default() -> Self {
        Self {
            variant: TableId::Wubi86,
            auto_commit_unique: true,
            top_commit_on_overflow: true,
            select_keys_enabled: true,
            z_behavior: ZBehavior::Commercial,
        }
    }
}

/// 引擎内部固化配置
///
/// 通过 JSON overlay 或 Rust 侧 `CoreConfig::default()` 设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoreConfig {
    /// 首字轴开关（全句替换）。
    #[serde(default = "default_replacement_enabled")]
    pub replacement_first_char: bool,
    /// 末词轴开关；关闭时仍可由 `cross` 生成双替换。
    #[serde(default = "default_replacement_enabled")]
    pub replacement_last_word: bool,
    /// 首字 × 末词双替换开关。
    #[serde(default = "default_replacement_enabled")]
    pub replacement_cross: bool,
    /// 首字替代使用统一 BaseScorer 真分（默认 false；系统模板可开启）。
    #[serde(default)]
    pub true_alternative_score: bool,

    /// 最大音节跨度（Syllable Limit，业界标准；默认 12 音节）
    ///
    /// 取代旧的"最大字符数 18"限制 —— 长音节（zhuang=6）与短音节（a=1）
    /// 混排时，18 字符可能只含 2-3 词也可能含 18 字，字符数限制不可靠。
    pub max_syllable_beam: usize,

    /// Viterbi 解码 Beam 宽度（每音节位置保留的最优前序路径数；默认 64）
    pub beam_width: usize,

    /// 长度归一化指数 `LengthNormAlpha`（默认 0.75）
    ///
    /// 评分公式：`Score = (LogProb + UnigramBonus) / (NumChars ^ alpha)`。
    /// 前端可据此 A/B 调参（0.5 ~ 1.0）。
    pub length_norm_alpha: f64,

    /// 短语路径 UI 冻结槽位数（位置锁定，防止闪烁）。
    /// **仅**约束 Phrase；Atomic 完整枚举不经此窗（见 `docs/architecture/atomic-enumeration.md`）。
    pub frozen_slots: usize,

    /// 短语路径最大候选数（经 `NON_SINGLE_*` 收敛）。
    /// **仅**约束 Phrase；Atomic 下 `candidate_count ≤ max_candidates` 不成立（预期）。
    pub max_candidates: usize,

    /// 候选栏每页条数（默认 `DEFAULT_PAGE_SIZE`，区间 `PAGE_SIZE_MIN..=PAGE_SIZE_MAX`）。
    /// 与 `max_candidates`（短语解码池）独立；**只影响展示分页，不参与候选池生成/排序**。
    #[serde(default = "default_page_size")]
    pub page_size: usize,

    /// 新会话 / 空闲启用时的初始输入：true = Native（中文），false = Direct（英文）。
    /// Shift 单击只改当前会话，不写回此项。
    #[serde(default = "default_init_chinese")]
    pub init_chinese: bool,

    /// 拼音方案。Abbreviation 不是用户选项（全拼时由解码侧启用简拼假设）。
    #[serde(default)]
    pub input_scheme: InputScheme,

    /// Wubi table-scheme options (P5 minimum; ignored by phonetic sessions).
    #[serde(default)]
    pub wubi: WubiConfig,

    /// 双拼键位。仅 `input_scheme = Shuangpin` 时参与 Stage A 归一。
    #[serde(default)]
    pub shuangpin_scheme: ShuangpinScheme,

    /// 双拼组合窗显示原始键码（默认 false = 显示 Stage A 归一全拼）。
    /// Presentation only; CoreState.preedit stays the raw keys.
    #[serde(default)]
    pub shuangpin_show_raw: bool,

    /// 列式词典根目录（默认 `/usr/share/auritype/lexicons`）。
    ///
    /// 拼音词库为 `{lexicon_root}/pinyin` 下的 AURILEX 发布（`manifest.json` → 段）。
    ///
    /// 空字符串 / 未设置 → 从环境变量 `AURI_LEXICON_ROOT` 回退。
    #[serde(default = "default_lexicon_root")]
    pub lexicon_root: String,

    /// Emoji 运行时目录（`.bin`，由 `runtime/tools/emoji-pack` 生成）。
    ///
    /// 空字符串 → 装配层使用默认路径；`AURI_EMOJI_PATH` 可覆盖。
    #[serde(default = "default_emoji_dict_path")]
    pub emoji_dict_path: String,

    /// 用户词典持久化路径（WAL + mmap），None = 仅内存
    pub user_dict_path: Option<String>,

    /// 是否从用户明确选择的上屏词汇中继续学习（已有词条保留）
    #[serde(default = "default_user_learning_enabled")]
    pub user_learning_enabled: bool,

    /// 用户词典规模惩罚 F1（\(\lambda_1\ln(N+1)\)）。
    /// 默认 **true**（金标已过，便于真机验证；TOML `[userdict] size_penalty = false` 可关）。
    #[serde(default = "default_user_dict_size_penalty")]
    pub user_dict_size_penalty: bool,

    /// 段习惯（同码候选跨会话重排）。默认 true；见 `user-segment-habit` RFC。
    #[serde(default = "default_segment_habit_enabled")]
    pub segment_habit_enabled: bool,

    /// 段习惯落盘目录（`habit.bin`）。None = 仅内存（测试）。
    #[serde(default)]
    pub segment_habit_path: Option<String>,

    /// 输入历史（用过的说法插队）。默认 true；见 `user-input-history` RFC。
    #[serde(default = "default_input_history_enabled")]
    pub input_history_enabled: bool,

    /// 输入历史落盘目录（`history.bin`）。None = 仅内存（测试）。
    #[serde(default)]
    pub input_history_path: Option<String>,

    /// 是否启用异步 AI 精排
    pub ai_enabled: bool,

    /// Compatibility: previously ΔScore to replace Slot 0. Unused (INV-07).
    pub first_slot_override_threshold: f32,

    /// Compatibility: previously max latency to replace Slot 0. Unused (INV-07).
    pub max_override_latency_ms: u64,

    /// 是否启用模糊音（Fuzzy Pinyin；默认 true）
    pub fuzzy_enabled: bool,

    /// 模糊信道温度标定（负值；默认 -0.4）。
    ///
    /// **仅**在 `channel_cost_path` 为空时生效：经 `PhoneticCostMatrix::from_config`
    /// 使软声母单步有效 NLL = `|fuzzy_penalty|`。生产应加载校准资产，勿靠本字段调参。
    pub fuzzy_penalty: f64,

    /// 路径总 `Cost_obs` 上限（NLL；默认 12）。`≤0` = 不钳制。
    ///
    /// 覆盖资产/矩阵中的 `max_obs_nll`（架构 `max_obs_penalty`）。
    #[serde(default = "default_max_obs_penalty")]
    pub max_obs_penalty: f64,

    /// 信道软声母基线 NLL（>0）；`0` = 用 `PhoneticCostMatrix` 默认 0.4。
    #[serde(default)]
    pub channel_soft_initial_nll: f64,

    /// 信道软韵母基线 NLL（>0）；`0` = 默认 0.5。
    #[serde(default)]
    pub channel_soft_final_nll: f64,

    /// 信道 Hard 档基线 NLL（>0）；`0` = 默认 0.9。
    #[serde(default)]
    pub channel_hard_step_nll: f64,

    /// 启用的模糊对键列表（"a-b" 格式，见 `DEFAULT_FUZZY_PAIR_KEYS`；空 = 全部关闭）
    pub fuzzy_pairs: Vec<String>,

    /// 是否启用拼写纠错边（P4 默认 true；显式 false 可回放 legacy 行为）
    ///
    /// P4：CorrectionHypothesis 边默认发布开启；需要逐字段 legacy 回放时显式关闭。
    #[serde(default = "default_correction_enabled")]
    pub correction_enabled: bool,

    /// 纠错边惩罚分 δ_correction（负分；默认 -3.0）
    ///
    /// 拼写纠错（如 `shang`→`shan` 丢 g）的 Lattice 附加边惩罚，使精确匹配优先。
    pub correction_penalty: f64,

    /// 拼写纠错 Levenshtein 编辑距离上界（默认 1）
    pub correction_max_edit_distance: u8,

    /// 置换预算上界（N3 Bounded Transposition；默认 1）
    pub correction_max_transpositions: u8,

    /// ScoreFusion 评分权重 λ₁（词频对数概率权重；默认 0.6，P3-B λ 运行时化）
    ///
    /// 默认值与 P2 硬编码 const 一致 → λ=默认 时解码逐字段一致（A/B 基线）。
    pub score_weight_freq: f64,

    /// ScoreFusion 评分权重 λ₂（Bigram 条件概率权重；默认 1.2）
    pub score_weight_bigram: f64,

    /// ScoreFusion 评分权重 λ₄（上下文命中奖励；默认 0.8）
    pub score_weight_ctx_bonus: f64,

    /// ScoreFusion 长度归一化分子中的 UnigramBonus 常数（默认 2.0）
    pub score_weight_unigram_bonus: f64,

    /// ScoreFusion 词边界惩罚 λ_word（每多切一词的归一化扣分；默认 0.5）
    pub score_word_boundary_penalty: f64,

    /// 增强投影神经分量权重 λ_neural。缺省 0：没有这项配置时后排保持本地序。
    /// 神经模式关闭时运行时也把这一项当成 0。
    pub score_weight_neural: f64,

    /// 历史 Memory 融合权重 λ_mem（默认 0.15；仅为配置兼容保留）。
    ///
    /// 2026-11-01 起 `auri-memory` 已删除，评分路径不再消费；保留字段避免旧配置反序列化失败。
    #[serde(default = "default_score_weight_memory")]
    pub score_weight_memory: f64,

    /// 神经重排策略（P3-C §6.3；默认 Disabled = 关停 → 退化 N-gram+Memory）
    ///
    /// 两段精排 64→16→8：Opportunistic 时 worker 对本地候选池做 Stage-1 选 16
    /// → 神经重排 → Stage-2 截取 8。Disabled（默认）不运行神经阶段。
    /// 精排只改后排和建议，不改槽 0。
    #[serde(default)]
    pub neural_rerank: NeuralPolicy,

    /// 实验开关：放开神经候选池/4M 自身过滤与 Speculative 准入。
    ///
    /// 默认 false（库默认安全）；系统模板可为真实测试设为 true。为 true 时
    /// `zai → 𠕅` 这类建议可能重新出现，只用于实验/评估，不是生产默认。
    #[serde(default)]
    pub neural_experimental_unfiltered: bool,

    /// Cloud-sentence suggestion role (async neural is cloud-plugin only).
    #[serde(default = "default_async_role_enabled")]
    pub neural_cloud_sentence_enabled: bool,

    /// 历史 M1 键：async admission 已不再删除基础候选（P0-B）。
    /// 当前仅作为同步 4M filter 的 margin 回退值；`0.0` = 不提供回退。
    #[serde(default)]
    pub neural_filter_margin: f32,

    /// 实验：按键同步 4M 过滤模型路径。`None` = 不同步过滤。
    #[serde(default)]
    pub fast_filter_model_path: Option<String>,

    /// v1.0.2 SyncSlot0 default: the synchronous 4M filter may remove a losing
    /// stable family. Set false to restore P0-B protection. This is a display-
    /// slot policy, not a redefinition of DefaultCommitAnchor.
    #[serde(default = "default_async_role_enabled")]
    pub fast_filter_sync_slot0_experiment: bool,

    /// 实验：同步 4M 过滤 margin；`0.0` 回退到 `neural_filter_margin`。
    #[serde(default)]
    pub fast_filter_margin: f32,

    /// 实验：同步 4M 过滤 deadline（µs）；只过滤前 10 条全长多字候选。
    #[serde(default)]
    pub fast_filter_budget_us: u64,

    /// 实验：StableSlot 的同步过滤 margin（比普通候选更严格）。
    #[serde(default)]
    pub fast_filter_stable_margin: f32,

    /// StableSlot 族输给 FirstChar 对手时的阈值。
    #[serde(default)]
    pub fast_filter_stable_first_char_margin: f32,

    /// StableSlot 族输给 Cross 对手时的阈值。
    #[serde(default)]
    pub fast_filter_stable_cross_margin: f32,

    /// StableSlot 族输给 PrefixAnchor 对手时的阈值。
    #[serde(default)]
    pub fast_filter_stable_prefix_margin: f32,

    /// 实验：首字轴替代的同步过滤 margin。
    #[serde(default)]
    pub fast_filter_first_char_margin: f32,

    /// 实验：参照族内弱 LastWord 行的过滤 margin。
    #[serde(default)]
    pub fast_filter_row_margin: f32,

    /// 实验：替换边界的局部单向 log-prob 落差阈值。
    ///
    /// 对 `FirstChar`/`Cross` 变体，比较替换锚点后一字相对槽 0 的条件
    /// log-prob；低于 `-local_margin` 视为局部断裂。`0.0` 关闭。
    #[serde(default)]
    pub fast_filter_local_margin: f32,

    /// 可选：同步 4M 模型文件的 SHA-256。非空且不匹配时禁用过滤（fail-open）。
    #[serde(default)]
    pub fast_filter_model_sha256: Option<String>,

    /// ROW3 拼音前缀补全侧车（完整 ≥2 音节 → 词库更长码 TOP-2）。默认开；关则 arm no-op。
    #[serde(default = "default_prefix_completion_enabled")]
    pub prefix_completion_enabled: bool,

    /// 诊断：解码时保留完整路径词序列（默认 false；生产关闭）。
    #[serde(default)]
    pub capture_words: bool,

    /// 音位信道代价矩阵（`channel-cost-v1.txt`）。空路径 = **兼容回退**：内建默认 +
    /// [`Self::fuzzy_penalty`] 温度标定（非生产推荐）。非空则文件为准。
    #[serde(default)]
    pub channel_cost_path: String,

    /// 云端大模型配置
    #[serde(default)]
    pub llm: LlmConfig,

    /// AI 续写配置（Ghost Text inline completion）
    #[serde(default)]
    pub continuation: AiContinuationConfig,

    /// 降级策略配置（端侧 → 云端 → N-gram）
    #[serde(default)]
    pub fallback: AiFallbackConfig,

    /// 隐私分级配置
    #[serde(default)]
    pub privacy: PrivacyConfig,

    /// 输出策略（OutputPolicy：简繁脚本 / Direct ASCII 宽度；OutputOnly）
    #[serde(default)]
    pub output: OutputConfig,

    /// Extra previous-page hotkeys besides PageUp (e.g. `"-"`).
    /// PageUp / KP_Prior always page; this list is user-configurable.
    #[serde(default)]
    pub page_prev_keys: Vec<String>,

    /// Extra next-page hotkeys besides PageDown (e.g. `"="`).
    /// PageDown / KP_Next always page; this list is user-configurable.
    #[serde(default)]
    pub page_next_keys: Vec<String>,

    /// 全/半角 keyboard binding (`shift+space`). Empty = disabled.
    /// Runtime consumes this; wrapper does not parse it.
    #[serde(default = "default_hotkey_punct_width")]
    pub hotkey_punct_width: String,

    /// 简/繁 keyboard binding (`ctrl+shift+f`). Empty = disabled.
    #[serde(default = "default_hotkey_output_script")]
    pub hotkey_output_script: String,
}

/// AI 续写配置（Ghost Text inline completion）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiContinuationConfig {
    /// 是否启用 AI 续写
    pub enabled: bool,
    /// 静止触发防抖时间（ms）
    pub idle_trigger_ms: u64,
    /// Ghost Text 最低置信度（低于此值不显示）
    pub min_ghost_confidence: f32,
    /// 上下文窗口（字符数，0 = 不限制）。
    ///
    /// 光标前后各自独立截断；800 字约 2～6 句，兼顾长文主题与 token 成本。
    pub context_window_chars: usize,
    /// 是否对上下文脱敏（身份证/银行卡正则替换）
    pub anonymize_context: bool,
    /// 流式输出（true = 逐 token 推送，false = 全量返回）
    pub stream: bool,
}

impl Default for AiContinuationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_trigger_ms: 300,
            min_ghost_confidence: 0.6,
            context_window_chars: 800,
            anonymize_context: true,
            stream: true,
        }
    }
}

/// AI 降级策略配置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiFallbackConfig {
    /// 优先端侧推理（true）/ 直接云端（false）
    pub prefer_local: bool,
    /// 端侧精排模型路径（`auri-rerank-4m` 的 safetensors）
    pub local_model_path: Option<String>,
    /// 端侧模型种类；缺省 `auri-rerank-4m`（本地唯一生产模型）。
    ///
    /// 必须显式写 `auri-rerank-4m`（或兼容别名），不按文件名或体积猜。
    pub local_model_kind: NeuralModelKind,
    /// 端侧推理超时（ms），超时后降级到 L1/L0
    pub local_timeout_ms: u64,
    /// 电量阈值（0.0-1.0）：低于此值禁用云端、仅本地
    pub battery_threshold: f32,
}

impl Default for AiFallbackConfig {
    fn default() -> Self {
        Self {
            prefer_local: false,
            local_model_path: None,
            local_model_kind: NeuralModelKind::default(),
            local_timeout_ms: 200,
            battery_threshold: 0.15,
        }
    }
}

/// 隐私分级配置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    /// 允许本地推理（N-gram + 端侧 SLM）
    pub allow_local: bool,
    /// 允许云端 API
    pub allow_cloud: bool,
    /// 密码框/PIN 框/Sensitive 域 → 自动禁用 AI
    pub auto_disable_sensitive: bool,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            allow_local: true,
            allow_cloud: true,
            auto_disable_sensitive: true,
        }
    }
}

/// OpenAI-compatible chat/completions endpoint. Provider is a label only.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// 是否启用云端 LLM
    pub enabled: bool,
    /// Label for logs/UI. Engine does not branch on this string.
    pub provider: String,
    /// OpenAI-compatible `.../v1/chat/completions` URL (cloud, local, or other).
    pub api_url: String,
    /// 模型名称
    pub model: String,
    /// 超时时间（秒）
    pub timeout_secs: u64,
    /// 最大返回候选数
    pub max_candidates: usize,
    /// 采样温度（N2；默认 0.3；可由校准头逐特征调整，P3-F）
    pub temperature: f32,
    /// E5-A：最大重试次数（可重试错误：429/5xx/网络/超时；默认 2）
    pub max_retries: u32,
    /// E5-A：重试基础退避（ms；指数退避 + 抖动）
    pub retry_base_backoff_ms: u64,
    /// E5-A：重试退避上限（ms）
    pub retry_max_backoff_ms: u64,
    /// E5-A：限流（每秒请求数；None = 不限；默认 None 保既有行为）
    pub rate_limit_rps: Option<f32>,
    /// E5-A：熔断阈值（连续失败 N 次 → 短路一段窗口；默认 5）
    pub circuit_open_after: u32,
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("api_url", &self.api_url)
            .field("model", &self.model)
            .field("timeout_secs", &self.timeout_secs)
            .field("max_candidates", &self.max_candidates)
            .field("temperature", &self.temperature)
            .field("max_retries", &self.max_retries)
            .field("retry_base_backoff_ms", &self.retry_base_backoff_ms)
            .field("retry_max_backoff_ms", &self.retry_max_backoff_ms)
            .field("rate_limit_rps", &self.rate_limit_rps)
            .field("circuit_open_after", &self.circuit_open_after)
            .finish()
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "deepseek".into(),
            api_url: "https://api.deepseek.com/v1/chat/completions".into(),
            model: "deepseek-chat".into(),
            timeout_secs: 5,
            max_candidates: 3,
            temperature: 0.3,
            max_retries: 2,
            retry_base_backoff_ms: 250,
            retry_max_backoff_ms: 2000,
            rate_limit_rps: None,
            circuit_open_after: 5,
        }
    }
}

/// Fingerprint for `LlmClient` reuse (no secret material).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LlmReuseKey {
    pub enabled: bool,
    pub provider: String,
    pub api_url: String,
    pub model: String,
    pub timeout_secs: u64,
    pub max_candidates: usize,
    pub temperature_bits: u32,
    pub max_retries: u32,
    pub retry_base_backoff_ms: u64,
    pub retry_max_backoff_ms: u64,
    pub rate_limit_rps_bits: Option<u32>,
    pub circuit_open_after: u32,
}

/// 获取预设的 LLM 配置模板
impl LlmConfig {
    /// Identity for reusing `LlmClient` across requests (breaker / rate-limit state).
    /// Includes temperature so calibrated rerank vs other features do not share a wrong temp.
    pub fn reuse_key(&self) -> LlmReuseKey {
        LlmReuseKey {
            enabled: self.enabled,
            provider: self.provider.clone(),
            api_url: self.api_url.clone(),
            model: self.model.clone(),
            timeout_secs: self.timeout_secs,
            max_candidates: self.max_candidates,
            temperature_bits: self.temperature.to_bits(),
            max_retries: self.max_retries,
            retry_base_backoff_ms: self.retry_base_backoff_ms,
            retry_max_backoff_ms: self.retry_max_backoff_ms,
            rate_limit_rps_bits: self.rate_limit_rps.map(f32::to_bits),
            circuit_open_after: self.circuit_open_after,
        }
    }

    /// URL + model are set. Key is optional (local / keyless OpenAI-compat servers).
    pub fn has_endpoint(&self) -> bool {
        !self.api_url.trim().is_empty() && !self.model.trim().is_empty()
    }

    pub fn is_ready(&self) -> bool {
        self.enabled && self.has_endpoint()
    }

    /// DeepSeek 预设
    pub fn deepseek() -> Self {
        Self {
            enabled: false,
            provider: "deepseek".into(),
            api_url: "https://api.deepseek.com/v1/chat/completions".into(),
            model: "deepseek-chat".into(),
            ..Default::default()
        }
    }

    /// 阿里通义千问预设
    pub fn alibaba() -> Self {
        Self {
            enabled: false,
            provider: "alibaba".into(),
            api_url: "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions".into(),
            model: "qwen-plus".into(),
            ..Default::default()
        }
    }

    /// OpenAI ChatGPT 预设
    pub fn openai() -> Self {
        Self {
            enabled: false,
            provider: "openai".into(),
            api_url: "https://api.openai.com/v1/chat/completions".into(),
            model: "gpt-4o-mini".into(),
            ..Default::default()
        }
    }

    /// xAI Grok（OpenAI 兼容 chat/completions）
    pub fn grok() -> Self {
        Self {
            enabled: false,
            provider: "grok".into(),
            api_url: "https://api.x.ai/v1/chat/completions".into(),
            model: "grok-4.6".into(),
            ..Default::default()
        }
    }

    /// Local OpenAI-compat (Ollama default). Key optional.
    pub fn local() -> Self {
        Self {
            enabled: false,
            provider: "local".into(),
            api_url: "http://127.0.0.1:11434/v1/chat/completions".into(),
            model: "llama3".into(),
            ..Default::default()
        }
    }
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            replacement_first_char: true,
            replacement_last_word: true,
            replacement_cross: true,
            true_alternative_score: false,
            max_syllable_beam: 12,
            // 交互预算 ≈16ms：默认 64（原 256 在 jiangsusheng 全量 ≈73ms）。
            beam_width: 64,
            length_norm_alpha: 0.75,
            frozen_slots: 200,
            max_candidates: 200,
            page_size: DEFAULT_PAGE_SIZE,
            init_chinese: true,
            input_scheme: InputScheme::FullPinyin,
            wubi: WubiConfig::default(),
            shuangpin_scheme: ShuangpinScheme::Mspy,
            shuangpin_show_raw: false,
            lexicon_root: default_lexicon_root(),
            emoji_dict_path: default_emoji_dict_path(),
            user_dict_path: None,
            user_learning_enabled: true,
            user_dict_size_penalty: true,
            segment_habit_enabled: true,
            segment_habit_path: None,
            input_history_enabled: true,
            input_history_path: None,
            ai_enabled: true,
            first_slot_override_threshold: 0.5,
            max_override_latency_ms: 50,
            fuzzy_enabled: true,
            fuzzy_penalty: -0.4,
            max_obs_penalty: default_max_obs_penalty(),
            channel_soft_initial_nll: 0.0,
            channel_soft_final_nll: 0.0,
            channel_hard_step_nll: 0.0,
            fuzzy_pairs: DEFAULT_FUZZY_PAIR_KEYS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            correction_enabled: true,
            correction_penalty: -3.0,
            correction_max_edit_distance: 1,
            correction_max_transpositions: 1,
            score_weight_freq: 0.6,
            score_weight_bigram: 1.2,
            score_weight_ctx_bonus: 0.8,
            score_weight_unigram_bonus: 2.0,
            score_word_boundary_penalty: 0.5,
            score_weight_memory: default_score_weight_memory(),
            score_weight_neural: 0.0,
            neural_rerank: NeuralPolicy::default(),
            neural_experimental_unfiltered: false,
            neural_cloud_sentence_enabled: true,
            neural_filter_margin: 0.0,
            fast_filter_model_path: None,
            fast_filter_sync_slot0_experiment: true,
            fast_filter_margin: 0.5,
            fast_filter_budget_us: 20_000,
            fast_filter_stable_margin: 0.4,
            fast_filter_stable_first_char_margin: 0.4,
            fast_filter_stable_cross_margin: 0.4,
            fast_filter_stable_prefix_margin: 0.5,
            fast_filter_first_char_margin: 0.25,
            fast_filter_row_margin: 0.5,
            fast_filter_local_margin: 1.0,
            fast_filter_model_sha256: None,
            prefix_completion_enabled: true,
            capture_words: false,
            channel_cost_path: String::new(),
            llm: LlmConfig::default(),
            continuation: AiContinuationConfig::default(),
            fallback: AiFallbackConfig::default(),
            privacy: PrivacyConfig::default(),
            output: OutputConfig::default(),
            page_prev_keys: vec!["-".into()],
            page_next_keys: vec!["=".into()],
            hotkey_punct_width: default_hotkey_punct_width(),
            hotkey_output_script: default_hotkey_output_script(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_defaults() {
        let cfg = CoreConfig::default();
        assert_eq!(cfg.max_syllable_beam, 12);
        assert_eq!(cfg.beam_width, 64);
        assert!((cfg.length_norm_alpha - 0.75).abs() < 1e-9);
        assert!(cfg.fuzzy_enabled);
        assert!((cfg.fuzzy_penalty - -0.4).abs() < 1e-9);
        assert_eq!(cfg.page_size, DEFAULT_PAGE_SIZE);
        assert!(cfg.init_chinese);
        assert_eq!(cfg.input_scheme, InputScheme::FullPinyin);
        assert_eq!(cfg.shuangpin_scheme, ShuangpinScheme::Mspy);
        assert!(!cfg.shuangpin_show_raw);
        assert_eq!(cfg.fuzzy_pairs.len(), DEFAULT_FUZZY_PAIR_KEYS.len());
        assert_eq!(cfg.output.output_script, OutputScript::Simplified);
        assert_eq!(cfg.output.punct_width, PunctWidth::Full);
        assert_eq!(cfg.page_prev_keys, vec!["-".to_string()]);
        assert_eq!(cfg.page_next_keys, vec!["=".to_string()]);
        assert_eq!(cfg.hotkey_punct_width, "shift+space");
        assert_eq!(cfg.hotkey_output_script, "ctrl+shift+f");
    }


    #[test]
    fn wubi_config_defaults_and_partial_overlay() {
        let cfg = CoreConfig::default();
        assert_eq!(cfg.wubi, WubiConfig::default());
        assert_eq!(cfg.wubi.variant, TableId::Wubi86);
        assert!(cfg.wubi.auto_commit_unique);
        assert_eq!(cfg.wubi.z_behavior, ZBehavior::Commercial);
        let cfg: CoreConfig =
            serde_json::from_str(r#"{"wubi":{"variant":"Wubi98"}}"#).unwrap();
        assert_eq!(cfg.wubi.variant, TableId::Wubi98);
        assert!(cfg.wubi.top_commit_on_overflow);
        assert_eq!(cfg.wubi.z_behavior, ZBehavior::Commercial);
    }

    #[test]
    fn ascii_full_width_maps_letters_digits_punct() {
        assert_eq!(ascii_full_width('a'), Some('ａ'));
        assert_eq!(ascii_full_width('A'), Some('Ａ'));
        assert_eq!(ascii_full_width('0'), Some('０'));
        assert_eq!(ascii_full_width(','), Some('\u{FF0C}'));
        assert_eq!(ascii_full_width(' '), Some('\u{3000}'));
        assert_eq!(ascii_full_width('\n'), None);
    }

    #[test]
    fn legacy_key_is_ignored_by_llm_config_and_serialization() {
        let canary = "synthetic-legacy-config-canary";
        let config: LlmConfig = serde_json::from_str(&format!(
            r#"{{"provider":"deepseek","api_key":"{canary}"}}"#
        ))
        .unwrap();

        assert!(!format!("{config:?}").contains(canary));
        assert!(!serde_json::to_string(&config).unwrap().contains(canary));
        assert!(!format!("{:?}", config.reuse_key()).contains(canary));
    }

    #[test]
    fn llm_endpoint_ready_without_key() {
        let mut llm = LlmConfig::local();
        llm.enabled = true;
        assert!(llm.has_endpoint());
        assert!(llm.is_ready());
        llm.model.clear();
        assert!(!llm.has_endpoint());
        assert!(!llm.is_ready());
    }

    #[test]
    fn llm_grok_preset_is_openai_compat() {
        let grok = LlmConfig::grok();
        assert_eq!(grok.provider, "grok");
        assert!(grok.api_url.ends_with("/v1/chat/completions"));
        assert_eq!(grok.model, "grok-4.6");
    }

    #[test]
    fn native_punct_table_keeps_chinese_typography() {
        assert_eq!(punct_to_cn(','), Some("，"));
        assert_eq!(punct_to_cn('.'), Some("。"));
        assert_eq!(punct_to_cn('\\'), Some("、"));
        assert_eq!(punct_to_cn('^'), Some("……"));
        assert_eq!(punct_to_cn('_'), Some("——"));
        assert_eq!(punct_to_cn('$'), Some("￥"));
        assert_eq!(punct_to_cn('~'), Some("～"));
        assert_eq!(punct_to_cn('a'), None);
        assert_eq!(punct_to_cn('1'), None);
    }

    #[test]
    fn email_url_code_symbols_stay_half_width() {
        for &ch in KEEP_HALF_WIDTH {
            assert_eq!(
                punct_to_cn(ch),
                None,
                "{ch:?} must stay half-width in 中文标点 mode"
            );
        }
        // 邮箱：@ 不得变成 ＠（句号仍按中文标点 → 。；完整邮箱应切英文/半角标点模式）
        assert_eq!(
            convert_punct_width("user@domain", PunctWidth::Full),
            "user@domain"
        );
        assert!(!convert_punct_width("@", PunctWidth::Full).contains('＠'));
        // 路径 / 代码常见半角
        assert_eq!(convert_punct_width("a/b#1", PunctWidth::Full), "a/b#1");
        assert_eq!(convert_punct_width("x&y*z", PunctWidth::Full), "x&y*z");
    }

    #[test]
    fn convert_punct_roundtrips_ellipsis_and_dash() {
        assert_eq!(convert_punct_width("^_", PunctWidth::Full), "……——");
        assert_eq!(convert_punct_width("……——", PunctWidth::Half), "^_");
        assert_eq!(convert_punct_width("，。、", PunctWidth::Half), ",.\\");
    }

    #[test]
    fn punct_width_toggle() {
        assert_eq!(PunctWidth::Half.toggle(), PunctWidth::Full);
        assert_eq!(PunctWidth::Full.toggle(), PunctWidth::Half);
    }

    #[test]
    fn output_script_toggle() {
        assert_eq!(OutputScript::Simplified.toggle(), OutputScript::Traditional);
        assert_eq!(OutputScript::Traditional.toggle(), OutputScript::Simplified);
    }
}
