//! N-gram 统计语言模型
//!
//! 提供 Bigram 条件概率 $P(w_i \mid w_{i-1})$ 的存储与查询。
//!
//! # 平滑策略（取代基础 Add-1 / Laplace）
//! - **Interpolated Modified Kneser-Ney (MKN)**（默认）：打折 + 续接概率
//!   $P_{KN}(w_2|w_1) = \frac{\max(C(w_1,w_2)-D(c),0)}{C(w_1)} + \gamma(w_1)\cdot P_{cont}(w_2)$，
//!   $P_{cont}(w_2) = N_{1+}(\cdot w_2)/N_{1+}(\cdot\cdot)$（续接计数，抑制高频词偏置）
//! - **Stupid Backoff**（端侧计算受限时）：$\mathrm{score}(w_2|w_1)=\frac{C(w_1,w_2)}{C(w_1)}$，
//!   缺失时 $\alpha\cdot P(w_2)$（$\alpha=0.4$，非归一化排名分）
//! - **OOV 回退**：$P_{backoff}(w_i|w_{i-1}) = \gamma(w_{i-1})\cdot P(w_i)$；
//!   未登录单字 Prior 赋予绝对下限 `OOV_LN = -13.5`，防止 Log(0) 导致整条路径被剪枝；
//!   词表内合法词的回退分同样以 `OOV_LN` 为底线（不得重于完全未登录词）
//!
//! 回退权重采用互斥频次桶的等价累计展开：
//! $\gamma(w_1) = [D_1 N_{1+} + (D_2-D_1) N_{2+} + (D_3-D_2) N_{3+}] / C(w_1)$，
//! 与总折扣质量 $[D_1\#1 + D_2\#2 + D_3\#_{\ge 3}]/C(w_1)$ 严格相等，保证 $\sum_{w_2} P = 1$。
//!
//! # 数据格式
//! - 内部使用排序数组 + 二分查找
//! - 概率查询返回自然对数（ln）；`log10_prob` 为兼容封装
//! - 计数文件装载路径已移除（从未上线）；测试用 [`BigramModel::from_counts`]

use std::collections::HashMap;

/// 绝对 Log 概率下限（OOV 单字保底 Prior，防 Log(0) 剪枝整条路径）
pub const OOV_LN: f64 = -13.5;

/// 对应 log₁₀ 值（≈ -5.86）
pub const OOV_LOG10: f64 = OOV_LN / std::f64::consts::LN_10;

/// 语言模型平滑方法
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LmMethod {
    /// Interpolated Modified Kneser-Ney（默认，推荐）
    ModifiedKneserNey,
    /// Stupid Backoff（端侧计算受限时）
    StupidBackoff,
}

/// Bigram 语言模型
///
/// 存储 (前词, 当前词) → 计数，查询时按所选平滑方法实时计算对数概率。
#[derive(Clone)]
pub struct BigramModel {
    /// 扁平化存储：[(word1_id, word2_id, count)]
    entries: Vec<BigramEntry>,
    /// 词 → id 映射
    word_to_id: HashMap<String, u32>,
    /// 词汇表大小
    vocab_size: u32,
    /// id → 词反查表（id 连续分布于 0..vocab_size，O(1) 寻址；
    /// predict_next 热路径专用，避免每次调用重建全词表 HashMap）
    id_to_word: Vec<String>,
    /// 平滑方法
    method: LmMethod,
    // ---- MKN ----
    /// C(w1)：每个词作为前词的边际计数
    unigram_count: Vec<u64>,
    /// P_cont(w2)：续接概率 N1+(·w2)/N1+(··)
    unigram_cont: Vec<f64>,
    /// γ(w1)：回退权重
    backoff: Vec<f64>,
    d1: f64,
    d2: f64,
    d3: f64,
    // ---- Stupid Backoff ----
    /// P(w2) = C(w2)/total（未归一化亦可）
    unigram_rel: Vec<f64>,
    /// Stupid Backoff 折扣因子
    alpha: f64,
}

#[derive(Debug, Clone, Copy)]
struct BigramEntry {
    w1: u32,
    w2: u32,
    count: u32,
}

impl BigramEntry {
    /// 将 (w1, w2) 合并为排序键
    fn key(w1: u32, w2: u32) -> u64 {
        ((w1 as u64) << 32) | (w2 as u64)
    }

    fn sort_key(&self) -> u64 {
        Self::key(self.w1, self.w2)
    }
}

impl BigramModel {
    /// 从原始频率计数构建模型（默认：Interpolated Modified Kneser-Ney）
    ///
    /// # Arguments
    /// * `bigram_counts` - (前词, 当前词, 出现次数) 列表
    pub fn from_counts(bigram_counts: &[(&str, &str, u32)]) -> Self {
        Self::from_counts_method(bigram_counts, LmMethod::ModifiedKneserNey)
    }

    /// 从原始频率计数构建 Stupid Backoff 模型（端侧计算受限时）
    pub fn from_counts_stupid(bigram_counts: &[(&str, &str, u32)]) -> Self {
        Self::from_counts_method(bigram_counts, LmMethod::StupidBackoff)
    }

    /// 从原始频率计数构建指定平滑方法的模型
    pub fn from_counts_method(bigram_counts: &[(&str, &str, u32)], method: LmMethod) -> Self {
        let mut word_to_id: HashMap<String, u32> = HashMap::new();
        let mut next_id = 0u32;

        let mut get_id = |word: &str| -> u32 {
            *word_to_id.entry(word.to_string()).or_insert_with(|| {
                let id = next_id;
                next_id += 1;
                id
            })
        };

        // 聚合计数 + 边际计数 + 全位置一元计数
        let mut counts: HashMap<(u32, u32), u32> = HashMap::new();
        let mut unigram_count: HashMap<u32, u64> = HashMap::new();
        let mut unigram_total: HashMap<u32, u64> = HashMap::new();
        let mut total: u64 = 0;
        for &(w1, w2, c) in bigram_counts {
            let id1 = get_id(w1);
            let id2 = get_id(w2);
            *counts.entry((id1, id2)).or_default() += c;
            *unigram_count.entry(id1).or_default() += c as u64; // C(w1) 边际
            *unigram_total.entry(id1).or_default() += c as u64;
            *unigram_total.entry(id2).or_default() += c as u64;
            total += c as u64;
        }

        let vocab_size = next_id;
        let n = vocab_size as usize;

        let mut entries: Vec<BigramEntry> = counts
            .iter()
            .map(|(&(w1, w2), &count)| BigramEntry { w1, w2, count })
            .collect();
        entries.sort_by_key(|e| e.sort_key());

        let mut model = Self {
            entries,
            word_to_id,
            vocab_size,
            id_to_word: vec![String::new(); n],
            method,
            unigram_count: vec![0; n],
            unigram_cont: vec![0.0; n],
            backoff: vec![0.0; n],
            d1: 0.0,
            d2: 0.0,
            d3: 0.0,
            unigram_rel: vec![0.0; n],
            alpha: 0.4,
        };

        for (id, c) in unigram_count {
            model.unigram_count[id as usize] = c;
        }
        // Stupid Backoff 一元 P(w2) 用全位置计数；bigram 语料每个 token 对
        // 贡献两个位置 → 归一分母为 2·Σc（评审一.3：旧用 Σc 使 Σ P(w)=2）。
        let pos_total = 2.0 * total as f64;
        for (id, c) in unigram_total {
            if total > 0 {
                model.unigram_rel[id as usize] = c as f64 / pos_total;
            }
        }
        // id 连续，直接建树供 predict_next O(1) 反查
        for (word, &id) in &model.word_to_id {
            model.id_to_word[id as usize] = word.clone();
        }

        if method == LmMethod::ModifiedKneserNey {
            model.compute_mkn(&counts);
        }

        model
    }

    /// 计算 MKN 折扣、续接概率与回退权重（Chen & Goodman）
    fn compute_mkn(&mut self, counts: &HashMap<(u32, u32), u32>) {
        let n = self.vocab_size as usize;
        let mut cont_count: Vec<u32> = vec![0; n];
        let mut n1_w1: Vec<u32> = vec![0; n];
        let mut n2_w1: Vec<u32> = vec![0; n];
        let mut n3_w1: Vec<u32> = vec![0; n];
        let (mut n1, mut n2, mut n3, mut n4) = (0u64, 0u64, 0u64, 0u64);

        for (&(w1, w2), &c) in counts.iter() {
            cont_count[w2 as usize] += 1;
            n1_w1[w1 as usize] += 1;
            if c >= 2 {
                n2_w1[w1 as usize] += 1;
            }
            if c >= 3 {
                n3_w1[w1 as usize] += 1;
            }
            match c {
                1 => n1 += 1,
                2 => n2 += 1,
                3 => n3 += 1,
                // count-of-counts：D3 公式里的 n4 是「恰好频次 4」的对数
                // （评审一.2：旧 `_ =>` 把 c≥4 全计入 → n4 虚高 → D3 负化，
                // 高频词对反而被「减负数」加分）。
                4 => n4 += 1,
                _ => {}
            }
        }

        // Modified Kneser-Ney 折扣 D1/D2/D3+；小/稀疏语料下公式可越界，
        // 强制 0≤D1≤D2≤D3≤3（评审二.5：单调性是 KN 折扣的基本约束）。
        let y = n1 as f64 / ((n1 + 2 * n2) as f64).max(1.0);
        self.d1 = if n1 > 0 {
            1.0 - 2.0 * y * (n2 as f64 / n1 as f64)
        } else {
            1.0
        }
        .clamp(0.0, 1.0);
        self.d2 = if n2 > 0 {
            2.0 - 3.0 * y * (n3 as f64 / n2 as f64)
        } else {
            self.d1
        }
        .clamp(self.d1, 2.0);
        self.d3 = if n3 > 0 {
            3.0 - 4.0 * y * (n4 as f64 / n3 as f64)
        } else {
            self.d2
        }
        .clamp(self.d2, 3.0);

        // 续接概率 P_cont(w2) = N1+(·w2) / N1+(··)
        let total_types = counts.len() as f64;
        if total_types > 0.0 {
            for (w2, &c) in cont_count.iter().enumerate() {
                self.unigram_cont[w2] = c as f64 / total_types;
            }
        }

        // 回退权重 γ(w1)：n1_w1/n2_w1/n3_w1 是**累计**桶 N1+/N2+/N3+，必须用
        // 展开式 D1·N1+ + (D2−D1)·N2+ + (D3−D2)·N3+（⇔ 互斥桶 D1·#1+D2·#2+D3·#≥3）。
        // 旧实现直接乘 D1/D2/D3（评审一.1）：c≥3 后继被计 D1+D2+D3，γ 高估
        // 2~3 倍 → Σ_{w2} P(w2|w1) > 1，彻底打破归一化。
        for w1 in 0..n {
            let c1 = self.unigram_count[w1];
            if c1 == 0 {
                continue;
            }
            self.backoff[w1] = (self.d1 * n1_w1[w1] as f64
                + (self.d2 - self.d1) * n2_w1[w1] as f64
                + (self.d3 - self.d2) * n3_w1[w1] as f64)
                / c1 as f64;
        }
    }

    /// 查询 Bigram 自然对数概率 ln P(w₂ | w₁)
    ///
    /// 未命中时按所选方法回退；OOV 时返回绝对下限 `OOV_LN`。
    pub fn ln_prob(&self, word1: &str, word2: &str) -> f64 {
        let id1 = self.word_to_id.get(word1).copied();
        let id2 = self.word_to_id.get(word2).copied();
        match self.method {
            LmMethod::ModifiedKneserNey => self.ln_prob_mkn(id1, id2),
            LmMethod::StupidBackoff => self.ln_prob_stupid(id1, id2),
        }
    }

    /// 词是否在搭配词表里。
    pub fn contains_word(&self, word: &str) -> bool {
        self.word_to_id.contains_key(word)
    }

    /// 序列首词的一元对数概率。计数来自词对两侧的出现次数。
    pub fn ln_unigram(&self, word: &str) -> f64 {
        let Some(&id) = self.word_to_id.get(word) else {
            return OOV_LN;
        };
        let p = self.unigram_rel.get(id as usize).copied().unwrap_or(0.0);
        if p <= 0.0 {
            OOV_LN
        } else {
            p.ln().max(OOV_LN)
        }
    }

    /// True when `(word1, word2)` has a positive co-occurrence count (Seen Bigram).
    /// Backoff / continuation-only scores are not Seen — Stage C τ must not use them.
    pub fn is_seen(&self, word1: &str, word2: &str) -> bool {
        let (Some(id1), Some(id2)) = (
            self.word_to_id.get(word1).copied(),
            self.word_to_id.get(word2).copied(),
        ) else {
            return false;
        };
        let key = BigramEntry::key(id1, id2);
        match self.entries.binary_search_by_key(&key, |e| e.sort_key()) {
            Ok(idx) => self.entries[idx].count > 0,
            Err(_) => false,
        }
    }

    /// P4-A：给定中文上下文，返回 Top-N 后继词（按共现频率降序；分数 = `ln_prob`）。
    ///
    /// 用于 N-gram 回退（断网/超时 → Ghost Text 本地兜底，Prediction Channel 收口）。
    /// 取上下文末尾 1..=4 字中在词汇表内的最长匹配作为前词；未命中 → 空。
    pub fn predict_next(&self, context: &str, top_n: usize) -> Vec<(String, f64)> {
        let chars: Vec<char> = context.chars().collect();
        let n = chars.len();
        let mut last_word: Option<String> = None;
        for len in (1..=4).rev() {
            if len > n {
                continue;
            }
            let suffix: String = chars[n - len..].iter().collect();
            if self.word_to_id.contains_key(suffix.as_str()) {
                last_word = Some(suffix);
                break;
            }
        }
        let last_word = match last_word {
            Some(w) => w,
            None => return Vec::new(),
        };
        let w1 = match self.word_to_id.get(last_word.as_str()) {
            Some(&id) => id,
            None => return Vec::new(),
        };
        // 收集 w1 的所有后继，按共现频率降序。entries 主键 w1 单调有序，
        // 用 partition_point 二分切块（评审三.6：旧全表扫描 O(|E|)）。
        let start = self.entries.partition_point(|e| e.w1 < w1);
        let end = self.entries.partition_point(|e| e.w1 <= w1);
        let mut succ: Vec<(u32, u32)> = self.entries[start..end]
            .iter()
            .map(|e| (e.w2, e.count))
            .collect();
        succ.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        // 反查词表：常驻 id→词 直接寻址（评审三.6：旧实现每次调用重建
        // 全词表 HashMap，交互回退路径上造成数万次堆分配/调用）。
        succ.into_iter()
            .take(top_n)
            .filter_map(|(w2, _)| {
                self.id_to_word
                    .get(w2 as usize)
                    .map(|w| (w.clone(), self.ln_prob(&last_word, w.as_str())))
            })
            .collect()
    }

    /// MKN 插值回退：P = max(C12-D,0)/C(w1) + γ(w1)·P_cont(w2)；
    /// w1 未见 → P_cont(w2)；所有返回值以 OOV_LN 为底线——词表内低频
    /// 合法词不得算出比完全未登录词更低的分（评审二.4 倒挂修复）。
    fn ln_prob_mkn(&self, id1: Option<u32>, id2: Option<u32>) -> f64 {
        let i2 = match id2 {
            Some(x) => x as usize,
            None => return OOV_LN,
        };
        if i2 >= self.unigram_cont.len() {
            return OOV_LN;
        }
        let p_cont = self.unigram_cont[i2];
        if p_cont <= 0.0 {
            return OOV_LN;
        }

        let i1 = match id1 {
            Some(x) => x as usize,
            None => return p_cont.ln().max(OOV_LN), // 前词 OOV：退到续接一元
        };
        let c1 = *self.unigram_count.get(i1).unwrap_or(&0);
        if c1 == 0 {
            return p_cont.ln().max(OOV_LN);
        }

        let key = BigramEntry::key(i1 as u32, i2 as u32);
        let (c12, d) = match self.entries.binary_search_by_key(&key, |e| e.sort_key()) {
            Ok(idx) => {
                let c = self.entries[idx].count;
                let d = if c <= 1 {
                    self.d1
                } else if c <= 2 {
                    self.d2
                } else {
                    self.d3
                };
                (c as f64, d)
            }
            Err(_) => (0.0, 0.0),
        };
        let gamma = *self.backoff.get(i1).unwrap_or(&0.0);
        let p = (c12 - d).max(0.0) / c1 as f64 + gamma * p_cont;
        if p <= 0.0 {
            OOV_LN
        } else {
            p.ln().max(OOV_LN)
        }
    }

    /// Stupid Backoff：score = C12/C1；缺失时 α·P(w2)；所有回退分以
    /// OOV_LN 为底线（与 MKN 通道同一保序语义，评审二.4）。
    fn ln_prob_stupid(&self, id1: Option<u32>, id2: Option<u32>) -> f64 {
        let i2 = match id2 {
            Some(x) => x as usize,
            None => return OOV_LN,
        };
        if i2 >= self.unigram_rel.len() {
            return OOV_LN;
        }
        let p2 = self.unigram_rel[i2];
        if p2 <= 0.0 {
            return OOV_LN;
        }

        let i1 = match id1 {
            Some(x) => x as usize,
            None => return (self.alpha * p2).ln().max(OOV_LN),
        };
        let key = BigramEntry::key(i1 as u32, i2 as u32);
        if let Ok(idx) = self.entries.binary_search_by_key(&key, |e| e.sort_key()) {
            let c12 = self.entries[idx].count as f64;
            let c1 = *self.unigram_count.get(i1).unwrap_or(&0) as f64;
            if c1 > 0.0 {
                return (c12 / c1).ln();
            }
        }
        (self.alpha * p2).ln().max(OOV_LN)
    }

    /// 查询 Bigram 对数概率 log₁₀ P(w₂ | w₁)（兼容封装）
    pub fn log10_prob(&self, word1: &str, word2: &str) -> f64 {
        self.ln_prob(word1, word2) / std::f64::consts::LN_10
    }

    /// 当前平滑方法
    pub fn method(&self) -> LmMethod {
        self.method
    }

    /// OOV 保底对数概率（绝对下限）
    pub fn oov_ln(&self) -> f64 {
        OOV_LN
    }

    /// 词汇表大小
    pub fn vocab_size(&self) -> u32 {
        self.vocab_size
    }

    /// Number of observed word-pair transitions (for shadow coverage only).
    pub fn bigram_count(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空模型
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl Default for BigramModel {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            word_to_id: HashMap::new(),
            vocab_size: 0,
            id_to_word: Vec::new(),
            method: LmMethod::ModifiedKneserNey,
            unigram_count: Vec::new(),
            unigram_cont: Vec::new(),
            backoff: Vec::new(),
            d1: 0.0,
            d2: 0.0,
            d3: 0.0,
            unigram_rel: Vec::new(),
            alpha: 0.4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bigram_prob() {
        let counts = vec![("我", "是", 100), ("我", "有", 50)];
        let model = BigramModel::from_counts(&counts);

        // P(是|我) 应该大于 P(有|我)
        let p_shi = model.log10_prob("我", "是");
        let p_you = model.log10_prob("我", "有");
        assert!(p_shi > p_you, "P(是|我) should be > P(有|我)");
    }

    #[test]
    fn test_unseen_backoff() {
        let model = BigramModel::from_counts(&[("我", "是", 100)]);
        // 未见过的 bigram 应返回非零回退概率
        let p = model.ln_prob("量子", "力学");
        assert!(p.is_finite() && p < 0.0);
    }

    #[test]
    fn test_is_seen_excludes_backoff() {
        let counts = vec![("我", "是", 100)];
        let model = BigramModel::from_counts(&counts);
        assert!(model.is_seen("我", "是"));
        assert!(!model.is_seen("我", "有"), "missing pair is not Seen");
        assert!(!model.is_seen("量子", "力学"));
        // Backoff ln_prob may still be finite.
        assert!(model.ln_prob("我", "有").is_finite());
    }

    #[test]
    fn test_self_transition() {
        let model = BigramModel::from_counts(&[("我们", "的", 8500)]);
        let p = model.log10_prob("我们", "的");
        assert!(p > -3.0, "common bigram should have high probability");
    }

    #[test]
    fn test_empty_model() {
        let model = BigramModel::default();
        assert!(model.is_empty());
        let p = model.ln_prob("a", "b");
        assert!(p.is_finite());
    }

    #[test]
    fn test_mkn_backoff_is_gamma_times_cont() {
        // 缺失 bigram 的回退公式：P = γ(w1)·P_cont(w2)
        let counts = vec![("我", "是", 100), ("我", "有", 50), ("你", "好", 10)];
        let m = BigramModel::from_counts(&counts);
        let id1 = m.word_to_id["我"] as usize;
        let id2 = m.word_to_id["好"] as usize;
        // "我"+"好" 未出现 → 应等于 γ(我)·P_cont(好)
        let expected = (m.backoff[id1] * m.unigram_cont[id2]).ln();
        let actual = m.ln_prob("我", "好");
        assert!(
            (actual - expected).abs() < 1e-9,
            "MKN 缺失 bigram 应等于 γ(w1)·P_cont(w2)：actual={} expected={}",
            actual,
            expected
        );
        assert!(
            actual < 0.0 && actual > OOV_LN,
            "回退分应介于 OOV 与 0 之间: {}",
            actual
        );
    }

    /// 评审一.1：γ(w1) 必须用互斥频次桶（或等价的累计展开式
    /// D1·N1+ + (D2−D1)·N2+ + (D3−D2)·N3+）。旧实现拿累计桶直接乘
    /// D1/D2/D3，c≥3 后继被重复打折 → γ 高估、条件概率不归一。
    /// 旧 test_mkn_backoff_is_gamma_times_cont 自循环掩盖了此错，本测试
    /// 用手算闭式值打破自引用（评审七）。
    #[test]
    fn mkn_gamma_matches_closed_form_and_normalizes() {
        // counts: (a,x)=1, (a,y)=3, (b,x)=2
        // count-of-counts: n1=1, n2=1, n3=1, n4=0 → y=1/3
        // D1=1−2/3=1/3, D2=2−1=1, D3=3−0=3
        let counts = vec![("a", "x", 1u32), ("a", "y", 3), ("b", "x", 2)];
        let m = BigramModel::from_counts(&counts);
        let a = m.word_to_id["a"] as usize;
        // C(a)=4；后继桶：N1+=2, N2+=1, N3+=1（累计）⇔ 恰1×1、恰2×0、≥3×1
        // γ(a) = (1/3·1 + 1·0 + 3·1)/4 = 10/3/4 = 5/6 ≈ 0.8333
        // 旧误算：(1/3·2 + 1·1 + 3·1)/4 = 7/6 ≈ 1.1667 > 1（打折质量超总概率）
        assert!(
            (m.backoff[a] - 5.0 / 6.0).abs() < 1e-9,
            "γ(a) 闭式值应为 5/6，got {}",
            m.backoff[a]
        );
        // 归一性：对有续接的 w2（P_cont>0），Σ P(w2|a) ≤ 1（P_cont 已全词表
        // 归一时等号成立）。无续接词（如 "a"/"b" 从未做过 w2）另走 OOV
        // 地板（exp(-13.5)≈1.4e-6 的设计内保底质量），不得计入归一断言。
        let sum_p: f64 = ["x", "y"].iter().map(|w2| m.ln_prob("a", w2).exp()).sum();
        assert!(sum_p <= 1.0 + 1e-9, "条件概率应归一，Σ P(w2|a) = {}", sum_p);
    }

    /// 评审一.2 + 二.5：n4 必须统计「恰好频次 4」（count-of-counts），
    /// 旧 `_ =>` 把 c≥4 全计入使高频长尾语料下 D3 负化（减负数变加分）；
    /// 并需边界校验 0≤D1≤D2≤D3≤3 作为极端小语料的兜底。
    #[test]
    fn mkn_discounts_stay_in_valid_range() {
        // 10 对高频 (c=100) + 一对其余桶：n1=n2=n3=1, n4(恰 4)=0
        // 旧实现 n4=10 → D3 = 3 − 4·(1/3)·10 ≈ −10.3 < 0
        let names: Vec<String> = (0..10).map(|i| format!("h{i}")).collect();
        let mut counts: Vec<(&str, &str, u32)> = Vec::new();
        for nm in &names {
            counts.push((nm.as_str(), "t", 100));
        }
        counts.push(("p", "q3", 3));
        counts.push(("p", "q2", 2));
        counts.push(("p", "q1", 1));
        let m = BigramModel::from_counts(&counts);
        assert!(
            (0.0..=1.0).contains(&m.d1) && m.d1 <= m.d2 && m.d2 <= m.d3 && m.d3 <= 3.0,
            "折扣应满足 0≤D1≤D2≤D3≤3，got d1={} d2={} d3={}",
            m.d1,
            m.d2,
            m.d3
        );
        // 高频对不得反向加分：P(t|h0) ≤ 1
        assert!(m.ln_prob("h0", "t") <= 1e-9, "命中分不得超过 ln(1)");
    }

    /// 评审一.3：Stupid Backoff 一元分布应归一（Σ P(w)=1）。
    /// 旧实现分子双位置计数、分母只用 Σc → Σ P = 2。
    #[test]
    fn stupid_backoff_unigram_is_normalized() {
        let counts = vec![("我", "是", 100u32), ("我", "有", 50)];
        let m = BigramModel::from_counts_stupid(&counts);
        let sum: f64 = m.unigram_rel.iter().sum();
        assert!(sum <= 1.0 + 1e-9, "一元分布应归一，got Σ P(w) = {sum}");
    }

    /// 评审二.4：词表内合法词的回退分不得低于 OOV 底线（否则解码器
    /// 选乱码优于选真实低频词）。百万级词表才能自然触发，这里白盒
    /// 注入长尾续接分布模拟。
    #[test]
    fn mkn_in_vocab_score_never_below_oov_floor() {
        let counts = vec![("a", "x", 5u32), ("b", "y", 1)];
        let mut m = BigramModel::from_counts(&counts);
        let y = m.word_to_id["y"] as usize;
        let a = m.word_to_id["a"] as usize;
        m.unigram_cont[y] = 1e-9; // 大词表长尾后继的续接概率
        m.backoff[a] = 0.5;
        // (a,y) 未见 → P = γ·P_cont = 5e-10 → ln ≈ −21.4，旧实现直接返回
        assert!(
            m.ln_prob("a", "y") >= OOV_LN - 1e-9,
            "词表内低频合法词不得重于完全未登录词：got {}",
            m.ln_prob("a", "y")
        );
    }

    #[test]
    fn test_oov_floor() {
        let counts = vec![("我", "是", 100), ("我", "有", 50)];
        let m = BigramModel::from_counts(&counts);
        // 完全未登录 → 绝对下限 -13.5（防 Log(0) 剪枝）
        assert_eq!(m.ln_prob("量子", "力学"), OOV_LN);
        assert!((m.log10_prob("量子", "力学") - OOV_LOG10).abs() < 1e-6);
    }

    #[test]
    fn test_mkn_continuation_prefers_diverse() {
        // 出现在更多上下文之后的词，续接概率更高（抑制高频词偏置）
        let counts = vec![
            ("a", "X", 1000),
            ("b", "X", 1000),
            ("c", "X", 1000),
            ("d", "X", 1000),
            ("a", "Y", 2000),
        ];
        let m = BigramModel::from_counts(&counts);
        let id_x = m.word_to_id["X"] as usize;
        let id_y = m.word_to_id["Y"] as usize;
        // X 有 4 个不同上下文，Y 只有 1 个 → P_cont(X) > P_cont(Y)
        assert!(
            m.unigram_cont[id_x] > m.unigram_cont[id_y],
            "P_cont(X)={} 应大于 P_cont(Y)={}",
            m.unigram_cont[id_x],
            m.unigram_cont[id_y]
        );
    }

    #[test]
    fn test_stupid_backoff_mode() {
        let counts = vec![("我", "是", 100), ("我", "有", 50)];
        let m = BigramModel::from_counts_stupid(&counts);
        assert_eq!(m.method(), LmMethod::StupidBackoff);
        // 命中：score = C12/C1 = 100/150
        assert!((m.ln_prob("我", "是") - (100.0_f64 / 150.0).ln()).abs() < 1e-9);
        // 缺失：α·P(是) = 0.4 × (100/300)——一元分布按全位置 2·Σc 归一
        // （评审一.3 修正：旧期望 100/150 隐含 Σ P(w)=2 的 bug，随之更正）
        let expected = (0.4_f64 * (100.0 / 300.0)).ln();
        assert!(
            (m.ln_prob("你", "是") - expected).abs() < 1e-9,
            "Stupid Backoff 缺失应 = α·P(w2)：actual={} expected={}",
            m.ln_prob("你", "是"),
            expected
        );
        // OOV 保底
        assert_eq!(m.ln_prob("量子", "力学"), OOV_LN);
    }

    #[test]
    fn test_mkn_default_method() {
        let counts = [("我", "是", 100)];
        let m = BigramModel::from_counts(&counts);
        assert_eq!(m.method(), LmMethod::ModifiedKneserNey);
        let s = BigramModel::from_counts_stupid(&counts);
        assert_eq!(s.method(), LmMethod::StupidBackoff);
    }

    #[test]
    fn test_predict_next_top_successors() {
        // P4-A：N-gram 回退预测（Prediction Channel 收口）
        let counts = vec![
            ("我", "是", 100u32),
            ("我", "爱", 50),
            ("我", "想", 30),
            ("你", "好", 40),
            ("是", "谁", 20),
        ];
        let m = BigramModel::from_counts(&counts);
        // 上下文末词 "我" → 后继按共现频率降序：是(100) > 爱(50) > 想(30)
        let preds = m.predict_next("今天我", 3);
        assert_eq!(preds.len(), 3);
        assert_eq!(preds[0].0, "是", "最高频后继居首");
        assert_eq!(preds[1].0, "爱");
        assert_eq!(preds[2].0, "想");
        // 分数 = ln_prob（负值）
        assert!(preds[0].1 < 0.0, "分数为对数概率");
        // 空上下文 / 未知前词 → 空
        assert!(m.predict_next("", 3).is_empty());
        assert!(m.predict_next("量子", 3).is_empty());
    }
}
