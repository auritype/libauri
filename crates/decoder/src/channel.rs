//! 贝叶斯信道模型：`log P(O | W)`（非正）。
//!
//! 解码路径分两项：
//! ```text
//! score(W) = language(W) + channel_loglik(O|W)
//! ```
//! - Exact：`channel_loglik = 0`
//! - Fuzzy / Abbrev / Correction：按音位编辑档累加负对数罚分（NLL）
//!
//! 信道项**不参与**长度归一化（见 `DpState::normalized_score`），避免长路径双重扭曲。

use kernel::foundation::fuzzy::{
    classify_syllable_edit, fuzzy_pair_index, fuzzy_pair_key, syllable_edit_pair_index,
    SyllableEditKind, DEFAULT_FUZZY_PAIR_COUNT,
};

/// 路径信道对数似然累加器（≤ 0）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ChannelLogLik(pub f64);

impl ChannelLogLik {
    #[inline]
    pub fn exact() -> Self {
        Self(0.0)
    }

    /// 回退：扁平步数 × 负罚分（优先用 [`PhoneticCostMatrix`]）。
    #[inline]
    pub fn fuzzy_steps(steps: u32, delta_fuzzy: f64) -> Self {
        if steps == 0 {
            return Self::exact();
        }
        Self(delta_fuzzy * f64::from(steps))
    }

    /// 回退：简拼绝对罚分（负值）。
    #[inline]
    pub fn abbrev(delta_abbrev: f64) -> Self {
        Self(delta_abbrev)
    }

    /// 回退：纠错绝对罚分（负值）。
    #[inline]
    pub fn correction(delta_correction: f64) -> Self {
        Self(delta_correction)
    }

    #[inline]
    pub fn add(self, other: Self) -> Self {
        Self(self.0 + other.0)
    }

    /// 正代价（NLL）：`-log P(O|W)`，Exact 为 0。
    #[inline]
    pub fn nll(self) -> f64 {
        -self.0
    }

    #[inline]
    pub fn loglik(self) -> f64 {
        self.0
    }
}

/// 音位信道代价矩阵（正 NLL；打分时取负号）。
///
/// 默认与校准资产 `channel-cost-v1.txt` 对齐。Soft/Hard 经 [`Self::temperature`]
/// 缩放；[`Self::abbrev_nll`] / [`Self::correction_nll`] 为**绝对**代价（不乘温度）。
/// [`Self::pair_nll`] 可覆盖单个模糊对（`None` = 回退 SoftInitial/SoftFinal 档）。
/// [`Self::max_obs_nll`] 钳制路径总 `Cost_obs`（架构 `max_obs_penalty`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhoneticCostMatrix {
    /// 软声母模糊（zh/z、n/l…）单步 NLL
    pub soft_initial_nll: f64,
    /// 软韵母模糊（an/ang…）单步 NLL
    pub soft_final_nll: f64,
    /// 双侧变化 / 非默认对 单步 NLL
    pub hard_step_nll: f64,
    /// 简拼边基税（绝对 NLL；对齐历史 `|δ_abbrev|=3`）
    pub abbrev_nll: f64,
    /// T2：声母→全音节每补全一字节的附加 NLL（`c_abbrev` 填长项）
    pub abbrev_fill_nll: f64,
    /// 纠错边路径税（绝对 NLL；对齐历史 `|δ_correction|=3`）
    pub correction_nll: f64,
    /// QWERTY 替换代价比例；按键欧氏距离平方计入 typo edit NLL
    pub correction_key_distance_scale: f64,
    /// 插入或删除单键的附加 NLL
    pub correction_insertion_deletion_nll: f64,
    /// 相邻按键对调的附加 NLL
    pub correction_transposition_nll: f64,
    /// Soft/Hard 全局温度；`from_legacy_penalty` 用 `|δ| / soft_initial` 标定
    pub temperature: f64,
    /// 路径总信道 NLL 上限；`≤0` 表示不钳制
    pub max_obs_nll: f64,
    /// per-pair 覆盖，下标对齐 [`DEFAULT_FUZZY_PAIR_COUNT`] / `DEFAULT_FUZZY_PAIRS`
    pub pair_nll: [Option<f64>; DEFAULT_FUZZY_PAIR_COUNT],
}

impl Default for PhoneticCostMatrix {
    fn default() -> Self {
        Self {
            soft_initial_nll: 5.5,
            soft_final_nll: 5.5,
            hard_step_nll: 6.0,
            abbrev_nll: 3.0,
            abbrev_fill_nll: 0.25,
            correction_nll: 3.0,
            correction_key_distance_scale: 0.15,
            correction_insertion_deletion_nll: 0.75,
            correction_transposition_nll: 0.75,
            temperature: 1.0,
            max_obs_nll: 12.0,
            pair_nll: [None; DEFAULT_FUZZY_PAIR_COUNT],
        }
    }
}

impl PhoneticCostMatrix {
    /// 由历史扁平 `δ_fuzzy`（负值）标定温度，使软声母单步有效代价 = `|δ|`。
    pub fn from_legacy_penalty(delta_fuzzy: f64) -> Self {
        Self::from_config(delta_fuzzy, 0.0, 0.0, 0.0)
    }

    /// 配置装配：`soft_*` / `hard` 为 0 时用默认基线；`delta_fuzzy` 标定温度。
    pub fn from_config(
        delta_fuzzy: f64,
        soft_initial_nll: f64,
        soft_final_nll: f64,
        hard_step_nll: f64,
    ) -> Self {
        let mut base = Self::default();
        if soft_initial_nll > 0.0 {
            base.soft_initial_nll = soft_initial_nll;
        }
        if soft_final_nll > 0.0 {
            base.soft_final_nll = soft_final_nll;
        }
        if hard_step_nll > 0.0 {
            base.hard_step_nll = hard_step_nll;
        }
        let target = (-delta_fuzzy).max(0.0);
        base.temperature = if base.soft_initial_nll > 1e-12 {
            target / base.soft_initial_nll
        } else {
            1.0
        };
        base
    }

    /// 设置单对覆盖（键如 `zh-z` / `en-eng`）；非法键报错。
    pub fn set_pair_nll(&mut self, key: &str, nll: f64) -> Result<(), String> {
        let (a, b) = key
            .split_once('-')
            .ok_or_else(|| format!("非法 pair 键 {key}"))?;
        let idx = fuzzy_pair_index(a, b).ok_or_else(|| format!("未知模糊对 {key}"))?;
        self.pair_nll[idx] = Some(nll.max(0.0));
        Ok(())
    }

    /// 路径总 `Cost_obs` 钳制：返回 ≤0 的有效 `channel_loglik`。
    ///
    /// `max_obs_nll ≤ 0` 时原样返回（关闭钳制）。
    #[inline]
    pub fn clamp_channel_loglik(&self, loglik: f64) -> f64 {
        if self.max_obs_nll <= 0.0 {
            return loglik.min(0.0);
        }
        let nll = (-loglik).max(0.0).min(self.max_obs_nll);
        -nll
    }

    /// 序列化为校准产物文本（`channel-cost-v1.txt`）。
    pub fn to_asset_text(&self) -> String {
        let mut out = format!(
            "# channel-cost-v1\n\
             soft_initial_nll {:.6}\n\
             soft_final_nll {:.6}\n\
             hard_step_nll {:.6}\n\
             abbrev_nll {:.6}\n\
             abbrev_fill_nll {:.6}\n\
             correction_nll {:.6}\n\
             correction_key_distance_scale {:.6}\n\
             correction_insertion_deletion_nll {:.6}\n\
             correction_transposition_nll {:.6}\n\
             temperature {:.6}\n\
             max_obs_nll {:.6}\n",
            self.soft_initial_nll,
            self.soft_final_nll,
            self.hard_step_nll,
            self.abbrev_nll,
            self.abbrev_fill_nll,
            self.correction_nll,
            self.correction_key_distance_scale,
            self.correction_insertion_deletion_nll,
            self.correction_transposition_nll,
            self.temperature,
            self.max_obs_nll
        );
        for (i, slot) in self.pair_nll.iter().enumerate() {
            if let (Some(nll), Some(key)) = (slot, fuzzy_pair_key(i)) {
                out.push_str(&format!("pair {key} {nll:.6}\n"));
            }
        }
        out
    }

    /// 从校准产物路径加载；失败返回错误信息。
    pub fn load(path: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("读 {path}: {e}"))?;
        Self::from_asset_text(&text)
    }

    /// 解析校准产物；失败返回错误信息。
    ///
    /// 旧四字段资产（无 abbrev/correction）仍可读，缺省填 3.0。
    /// 可选行：`max_obs_nll`、`pair <a-b> <nll>`。
    pub fn from_asset_text(text: &str) -> Result<Self, String> {
        let mut m = Self::default();
        let mut seen = 0u8;
        for (lineno, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let key = parts
                .next()
                .ok_or_else(|| format!("L{}: 空行", lineno + 1))?;
            if key == "pair" {
                let pair_key = parts
                    .next()
                    .ok_or_else(|| format!("L{}: pair 缺键", lineno + 1))?;
                let val: f64 = parts
                    .next()
                    .ok_or_else(|| format!("L{}: pair 缺少数值", lineno + 1))?
                    .parse()
                    .map_err(|_| format!("L{}: pair 数值非法", lineno + 1))?;
                m.set_pair_nll(pair_key, val)
                    .map_err(|e| format!("L{}: {e}", lineno + 1))?;
                continue;
            }
            let val: f64 = parts
                .next()
                .ok_or_else(|| format!("L{}: 缺少数值", lineno + 1))?
                .parse()
                .map_err(|_| format!("L{}: 数值非法", lineno + 1))?;
            match key {
                "soft_initial_nll" => {
                    m.soft_initial_nll = val;
                    seen |= 1;
                }
                "soft_final_nll" => {
                    m.soft_final_nll = val;
                    seen |= 2;
                }
                "hard_step_nll" => {
                    m.hard_step_nll = val;
                    seen |= 4;
                }
                "abbrev_nll" => {
                    m.abbrev_nll = val;
                    seen |= 16;
                }
                "abbrev_fill_nll" => {
                    m.abbrev_fill_nll = val;
                    seen |= 128;
                }
                "correction_nll" => {
                    m.correction_nll = val;
                    seen |= 32;
                }
                "correction_key_distance_scale" => {
                    m.correction_key_distance_scale = val.max(0.0);
                }
                "correction_insertion_deletion_nll" => {
                    m.correction_insertion_deletion_nll = val.max(0.0);
                }
                "correction_transposition_nll" => {
                    m.correction_transposition_nll = val.max(0.0);
                }
                "temperature" => {
                    m.temperature = val;
                    seen |= 8;
                }
                "max_obs_nll" => {
                    m.max_obs_nll = val;
                    seen |= 64;
                }
                other => return Err(format!("L{}: 未知键 {other}", lineno + 1)),
            }
        }
        if seen & 0b1111 != 0b1111 {
            return Err("校准文件缺少 soft/hard/temperature 四字段".into());
        }
        if seen & 16 == 0 {
            m.abbrev_nll = 3.0;
        }
        if seen & 32 == 0 {
            m.correction_nll = 3.0;
        }
        if seen & 64 == 0 {
            m.max_obs_nll = 12.0;
        }
        if seen & 128 == 0 {
            m.abbrev_fill_nll = 0.25;
        }
        Ok(m)
    }

    #[inline]
    fn scale(&self, nll: f64) -> f64 {
        nll * self.temperature
    }

    /// 按编辑档取对数似然（≤0）。
    pub fn loglik_kind(&self, kind: SyllableEditKind) -> ChannelLogLik {
        let nll = match kind {
            SyllableEditKind::Exact => 0.0,
            SyllableEditKind::SoftInitial => self.soft_initial_nll,
            SyllableEditKind::SoftFinal => self.soft_final_nll,
            SyllableEditKind::Hard => self.hard_step_nll,
        };
        ChannelLogLik(-self.scale(nll))
    }

    /// 简拼边基税（绝对 NLL，不乘温度；无全音节上下文时的回退）。
    #[inline]
    pub fn loglik_abbrev(&self) -> ChannelLogLik {
        ChannelLogLik(-self.abbrev_nll.max(0.0))
    }

    /// T2：`−c_abbrev(initial→full)` = 基税 + 补全字节 × [`Self::abbrev_fill_nll`]。
    ///
    /// `full` 短于 `initial` 时不加填长项（仍收基税）。
    #[inline]
    pub fn loglik_abbrev_expand(&self, initial: &str, full: &str) -> ChannelLogLik {
        let missing = full.len().saturating_sub(initial.len());
        let nll =
            self.abbrev_nll.max(0.0) + self.abbrev_fill_nll.max(0.0) * f64::from(missing as u32);
        ChannelLogLik(-nll)
    }

    /// 混输/整词简拼：基税 + 总补全字节税。
    #[inline]
    pub fn loglik_abbrev_completion(&self, completion_bytes: usize) -> ChannelLogLik {
        let nll = self.abbrev_nll.max(0.0)
            + self.abbrev_fill_nll.max(0.0) * f64::from(completion_bytes as u32);
        ChannelLogLik(-nll)
    }

    /// 纠错边信道对数似然（绝对 NLL，不乘温度；等价于 `edit_cost=1`）。
    #[inline]
    pub fn loglik_correction(&self) -> ChannelLogLik {
        self.loglik_correction_edit(1)
    }

    /// T3：`−c_edit(d)`，`d` 为编辑距离（Typo/Transposition 的 `edit_cost`）。
    ///
    /// `d=0` 视为 1（纠错边至少一步）；不乘温度。
    #[inline]
    pub fn loglik_correction_edit(&self, edit_cost: u8) -> ChannelLogLik {
        let d = u32::from(edit_cost.max(1));
        ChannelLogLik(-(self.correction_nll.max(0.0) * f64::from(d)))
    }

    /// Typo 信道：纠错基准税 + 对齐编辑操作的键盘代价。
    pub fn loglik_typo_correction(
        &self,
        observed: &str,
        target: &str,
        edit_cost: u8,
    ) -> ChannelLogLik {
        let steps = usize::from(edit_cost.max(1));
        let operation_nll = self
            .weighted_edit_nll(observed.as_bytes(), target.as_bytes(), steps)
            .unwrap_or_else(|| self.correction_nll.max(0.0) * steps as f64);
        ChannelLogLik(-(self.correction_nll.max(0.0) + operation_nll))
    }

    /// 相邻对调保留独立信道代价，不与一般替换混为一类。
    #[inline]
    pub fn loglik_transposition(&self) -> ChannelLogLik {
        ChannelLogLik(-(self.correction_nll.max(0.0) + self.correction_transposition_nll.max(0.0)))
    }

    fn weighted_edit_nll(&self, observed: &[u8], target: &[u8], steps: usize) -> Option<f64> {
        let n = observed.len();
        let m = target.len();
        if steps > n + m {
            return None;
        }
        let max_steps = steps.min(n + m);
        let mut dp = vec![vec![vec![f64::INFINITY; max_steps + 1]; m + 1]; n + 1];
        dp[0][0][0] = 0.0;
        for i in 0..=n {
            for j in 0..=m {
                for edits in 0..=max_steps {
                    let cost = dp[i][j][edits];
                    if !cost.is_finite() {
                        continue;
                    }
                    if i < n && j < m && observed[i] == target[j] {
                        dp[i + 1][j + 1][edits] = dp[i + 1][j + 1][edits].min(cost);
                    } else if i < n && j < m && edits < max_steps {
                        let key_cost = qwerty_substitution_nll(
                            observed[i],
                            target[j],
                            self.correction_key_distance_scale.max(0.0),
                        )?;
                        dp[i + 1][j + 1][edits + 1] =
                            dp[i + 1][j + 1][edits + 1].min(cost + key_cost);
                    }
                    if i < n && edits < max_steps {
                        dp[i + 1][j][edits + 1] = dp[i + 1][j][edits + 1]
                            .min(cost + self.correction_insertion_deletion_nll.max(0.0));
                    }
                    if j < m && edits < max_steps {
                        dp[i][j + 1][edits + 1] = dp[i][j + 1][edits + 1]
                            .min(cost + self.correction_insertion_deletion_nll.max(0.0));
                    }
                }
            }
        }
        dp[n][m][steps].is_finite().then_some(dp[n][m][steps])
    }

    /// 单音节：观察串 → 变体目标（优先 per-pair，否则 Soft/Hard 档）。
    pub fn loglik_syllable(&self, observed: &str, target: &str) -> ChannelLogLik {
        if let Some(idx) = syllable_edit_pair_index(observed, target) {
            if let Some(nll) = self.pair_nll[idx] {
                return ChannelLogLik(-self.scale(nll));
            }
        }
        self.loglik_kind(classify_syllable_edit(observed, target))
    }

    /// 仅知替换步数时的回退（按软声母档 × 步数）。
    pub fn loglik_steps(&self, steps: u32) -> ChannelLogLik {
        if steps == 0 {
            return ChannelLogLik::exact();
        }
        ChannelLogLik(-self.scale(self.soft_initial_nll) * f64::from(steps))
    }

    /// 多音节对齐累加。
    pub fn loglik_aligned(
        &self,
        observed: &[impl AsRef<str>],
        target: &[impl AsRef<str>],
    ) -> ChannelLogLik {
        if observed.len() != target.len() {
            return self.loglik_steps(observed.len().max(target.len()) as u32);
        }
        let mut acc = ChannelLogLik::exact();
        for (o, t) in observed.iter().zip(target.iter()) {
            acc = acc.add(self.loglik_syllable(o.as_ref(), t.as_ref()));
        }
        acc
    }
}

fn qwerty_position(key: u8) -> Option<(f64, f64)> {
    [
        (b"qwertyuiop".as_slice(), 0.0, 0.0),
        (b"asdfghjkl", 1.0, 0.25),
        (b"zxcvbnm", 2.0, 0.75),
    ]
    .into_iter()
    .find_map(|(keys, row, offset)| {
        keys.iter()
            .position(|&candidate| candidate == key)
            .map(|index| (index as f64 + offset, row))
    })
}

/// Raw ANSI QWERTY key distance. This is deliberately separate from
/// `qwerty_substitution_nll`, which squares/scales the distance for the
/// channel model and must not be used as a geometric cutoff.
pub(crate) fn qwerty_physical_distance(observed: u8, target: u8) -> Option<f64> {
    let (ox, oy) = qwerty_position(observed)?;
    let (tx, ty) = qwerty_position(target)?;
    let dx = ox - tx;
    let dy = oy - ty;
    Some((dx * dx + dy * dy).sqrt())
}

fn qwerty_substitution_nll(observed: u8, target: u8, scale: f64) -> Option<f64> {
    qwerty_physical_distance(observed, target).map(|distance| distance * distance * scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::foundation::fuzzy::SyllableEditKind;

    #[test]
    fn exact_is_zero_tax() {
        assert_eq!(ChannelLogLik::exact().loglik(), 0.0);
        assert_eq!(ChannelLogLik::exact().nll(), 0.0);
        assert_eq!(
            PhoneticCostMatrix::default()
                .loglik_syllable("shi", "shi")
                .loglik(),
            0.0
        );
    }

    #[test]
    fn fuzzy_accumulates_per_step() {
        let c = ChannelLogLik::fuzzy_steps(2, -0.4);
        assert!((c.loglik() - -0.8).abs() < 1e-12);
        assert!((c.nll() - 0.8).abs() < 1e-12);
    }

    #[test]
    fn legacy_penalty_matches_soft_initial() {
        let m = PhoneticCostMatrix::from_legacy_penalty(-0.4);
        let c = m.loglik_kind(SyllableEditKind::SoftInitial);
        assert!((c.loglik() - -0.4).abs() < 1e-12);
        assert!((m.loglik_syllable("shi", "si").loglik() - -0.4).abs() < 1e-12);
    }

    #[test]
    fn final_costs_at_least_initial_and_hard_higher() {
        let m = PhoneticCostMatrix::default();
        let init = m.loglik_syllable("zhang", "zang").nll();
        let fin = m.loglik_syllable("zhang", "zhan").nll();
        let hard = m.loglik_syllable("zhang", "zan").nll();
        assert!((init - 5.5).abs() < 1e-12);
        assert!((fin - 5.5).abs() < 1e-12);
        assert!((hard - 6.0).abs() < 1e-12);
        assert!(fin + 1e-12 >= init && hard > fin);
    }

    #[test]
    fn aligned_sums_edits() {
        let m = PhoneticCostMatrix::default();
        // shi→si (soft init) + xian→xian (exact)
        let c = m.loglik_aligned(&["shi", "xian"], &["si", "xian"]);
        assert!((c.nll() - 5.5).abs() < 1e-12);
    }

    #[test]
    fn asset_text_roundtrip() {
        let mut m = PhoneticCostMatrix {
            soft_initial_nll: 0.41,
            soft_final_nll: 0.52,
            hard_step_nll: 0.93,
            abbrev_nll: 2.5,
            abbrev_fill_nll: 0.3,
            correction_nll: 3.5,
            correction_key_distance_scale: 0.2,
            correction_insertion_deletion_nll: 0.8,
            correction_transposition_nll: 0.9,
            temperature: 1.1,
            max_obs_nll: 9.5,
            pair_nll: [None; DEFAULT_FUZZY_PAIR_COUNT],
        };
        m.set_pair_nll("en-eng", 7.0).unwrap();
        m.set_pair_nll("sh-s", 4.0).unwrap();
        let parsed = PhoneticCostMatrix::from_asset_text(&m.to_asset_text()).unwrap();
        assert_eq!(parsed, m);
    }

    #[test]
    fn max_obs_clamps_path_channel() {
        let m = PhoneticCostMatrix::default();
        assert!((m.clamp_channel_loglik(-5.5) - -5.5).abs() < 1e-12);
        assert!((m.clamp_channel_loglik(-20.0) - -12.0).abs() < 1e-12);
        let open = PhoneticCostMatrix {
            max_obs_nll: 0.0,
            ..PhoneticCostMatrix::default()
        };
        assert!((open.clamp_channel_loglik(-20.0) - -20.0).abs() < 1e-12);
    }

    #[test]
    fn pair_override_beats_soft_tier() {
        let mut m = PhoneticCostMatrix::default();
        // fen→feng 为 en-eng；抬高该对后须大于默认 soft_final
        m.set_pair_nll("en-eng", 9.0).unwrap();
        assert!((m.loglik_syllable("fen", "feng").nll() - 9.0).abs() < 1e-12);
        // 未覆盖的声母对仍走 soft_initial
        assert!((m.loglik_syllable("shi", "si").nll() - 5.5).abs() < 1e-12);
    }

    #[test]
    fn legacy_four_field_asset_defaults_abbrev_correction() {
        let text = "\
# old\n\
soft_initial_nll 5.5\n\
soft_final_nll 5.5\n\
hard_step_nll 6.0\n\
temperature 1.0\n";
        let m = PhoneticCostMatrix::from_asset_text(text).unwrap();
        assert!((m.abbrev_nll - 3.0).abs() < 1e-12);
        assert!((m.abbrev_fill_nll - 0.25).abs() < 1e-12);
        assert!((m.correction_nll - 3.0).abs() < 1e-12);
        assert!((m.correction_key_distance_scale - 0.15).abs() < 1e-12);
        assert!((m.correction_insertion_deletion_nll - 0.75).abs() < 1e-12);
        assert!((m.correction_transposition_nll - 0.75).abs() < 1e-12);
        assert!((m.max_obs_nll - 12.0).abs() < 1e-12);
    }

    #[test]
    fn abbrev_correction_ignore_temperature() {
        let m = PhoneticCostMatrix {
            temperature: 0.1,
            ..PhoneticCostMatrix::default()
        };
        assert!((m.loglik_abbrev().nll() - 3.0).abs() < 1e-12);
        assert!((m.loglik_correction().nll() - 3.0).abs() < 1e-12);
        assert!((m.loglik_kind(SyllableEditKind::SoftInitial).nll() - 0.55).abs() < 1e-12);
    }

    #[test]
    fn abbrev_expand_adds_fill_bytes() {
        let m = PhoneticCostMatrix::default();
        // n→ni：缺 1 字节 → 3 + 0.25
        assert!((m.loglik_abbrev_expand("n", "ni").nll() - 3.25).abs() < 1e-12);
        // zh→zhang：缺 3 → 3 + 0.75
        assert!((m.loglik_abbrev_expand("zh", "zhang").nll() - 3.75).abs() < 1e-12);
        assert!((m.loglik_abbrev_completion(2).nll() - 3.5).abs() < 1e-12);
    }

    #[test]
    fn correction_edit_scales_with_distance() {
        let m = PhoneticCostMatrix::default();
        assert!((m.loglik_correction_edit(1).nll() - 3.0).abs() < 1e-12);
        assert!((m.loglik_correction_edit(2).nll() - 6.0).abs() < 1e-12);
        // d=0 钳到 1，与平坦 correction 兼容
        assert!((m.loglik_correction_edit(0).nll() - 3.0).abs() < 1e-12);
    }

    #[test]
    fn typo_cost_distinguishes_keyboard_distance_and_edit_kind() {
        let m = PhoneticCostMatrix::default();
        let nearby = m.loglik_typo_correction("g", "h", 1).nll();
        let distant = m.loglik_typo_correction("g", "z", 1).nll();
        assert!(nearby < distant, "nearby={nearby}, distant={distant}");
        assert!((nearby - 3.15).abs() < 1e-12);
        assert!((m.loglik_typo_correction("shan", "shang", 1).nll() - 3.75).abs() < 1e-12);
        assert!((m.loglik_transposition().nll() - 3.75).abs() < 1e-12);
        assert!(
            (m.loglik_typo_correction("g", "h", 255).nll() - (3.0 + 255.0 * 3.0)).abs() < 1e-12
        );
    }

    #[test]
    fn load_repo_channel_cost_v1() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/channel-cost-v1.txt"
        );
        let m = PhoneticCostMatrix::load(path).expect("repo channel-cost-v1.txt");
        let d = PhoneticCostMatrix::default();
        assert!((m.soft_initial_nll - d.soft_initial_nll).abs() < 1e-12);
        assert!((m.soft_final_nll - d.soft_final_nll).abs() < 1e-12);
        assert!((m.hard_step_nll - d.hard_step_nll).abs() < 1e-12);
        assert!((m.abbrev_nll - d.abbrev_nll).abs() < 1e-12);
        assert!((m.abbrev_fill_nll - d.abbrev_fill_nll).abs() < 1e-12);
        assert!((m.correction_nll - d.correction_nll).abs() < 1e-12);
        assert!((m.temperature - d.temperature).abs() < 1e-12);
        assert!((m.max_obs_nll - d.max_obs_nll).abs() < 1e-12);
        // 瓶颈对由校准器写入；须高于 Soft 档且 holdout 仍绿
        let sh = fuzzy_pair_index("sh", "s").unwrap();
        let en = fuzzy_pair_index("en", "eng").unwrap();
        assert!(m.pair_nll[sh].unwrap_or(0.0) + 1e-12 >= m.soft_initial_nll);
        assert!(m.pair_nll[en].unwrap_or(0.0) + 1e-12 >= m.soft_final_nll);
    }
}
