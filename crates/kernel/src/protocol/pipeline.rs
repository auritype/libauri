//! Stage B/C 管道对象协议（§4.2 / §4.3 / §4.7）：CandidateSet · Lattice · ScoreVector ·
//! InferenceResult
//!
//! 数据面：CoreEvent → CoreState → QueryPlan → **CandidateSet → Lattice → ScoreVector →
//! InferenceResult**（每键事件）。
//!
//! 纪律：
//! - `CandidateSet` 按 LexicalKey 有序、未排名；`CandidateRef` **借用，不物化 String**
//!   （Arena 内瞬态；CoreState 禁引用 Arena）。
//! - `Lattice` / `syllable_graph` 是 **transient（单次事件）**，跨事件禁作事实源，不落
//!   CoreState（§4.2 C2）。
//! - **P5（Q5 修订）**：Lattice 物理拓扑严禁跨节点归并；仅「同 span 且同 surface」的并行
//!   假设边可代价合并（保留最优 cost + 置信度聚合）。
//! - 一次事件 = 一次完整转换；中途 Stage 失败 → 返回上一稳定 CoreState + 空 InferenceResult
//!   （不产生半成品，§4.3 不变式 2）。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::protocol::candidate::{CandidateHandle, CandidateSource};
use crate::protocol::query::CorrectionHypothesis;
use crate::protocol::segment::Span;
use crate::protocol::traversal::Q1616;

/// CandidateRef（Stage B scratch：借用，Arena 内瞬态；不物化 String）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CandidateRef {
    /// Arena 内索引（单键瞬态）
    pub arena_idx: u32,
    /// LexicalKey（有序键）
    pub lexical_key: u64,
    /// 候选语义身份
    pub handle: CandidateHandle,
}

/// CandidateSet（§4.2）—— Stage B 输出：按 LexicalKey 有序的候选记录（未排名）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSet {
    pub candidates: SmallVec<[CandidateRef; 32]>,
    /// 预算（G1：semantic_max ≤ inline_capacity）
    pub max_candidates: u32,
}

impl CandidateSet {
    pub fn new(max_candidates: u32) -> Self {
        Self {
            candidates: SmallVec::new(),
            max_candidates,
        }
    }

    pub fn push(&mut self, c: CandidateRef) {
        self.candidates.push(c);
    }

    /// 是否按 lexical_key 有序（未排名；仅有序性校验）
    pub fn is_ordered_by_lexical_key(&self) -> bool {
        self.candidates
            .windows(2)
            .all(|w| w[0].lexical_key <= w[1].lexical_key)
    }

    /// 是否触顶（G1 spill 阶梯的语义检查入口）
    pub fn over_budget(&self) -> bool {
        (self.candidates.len() as u32) > self.max_candidates
    }
}

/// LatticeEdge（§4.2）—— 音节跨度 × 候选边（含 CorrectionHypothesis 边）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatticeEdge {
    /// 音节跨度 [start, end)
    pub span: Span,
    /// 同 surface 键（同 span 同 surface → 可代价合并，P5）
    pub surface_key: u64,
    /// 并行假设候选（代价合并 + 置信度聚合）
    pub candidates: SmallVec<[CandidateRef; 4]>,
    /// 纠错假设边（生成候选路径，非覆盖输入）
    pub correction: Option<CorrectionHypothesis>,
    /// 边 cost（Q16.16 唯一标度）
    pub cost: Q1616,
}

/// Lattice（§4.2）—— 音节跨度 × 候选边的解码图（单次事件 scratch，transient）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lattice {
    pub edges: Vec<LatticeEdge>,
    pub node_count: usize,
}

impl Default for Lattice {
    fn default() -> Self {
        Self {
            edges: Vec::new(),
            node_count: 0,
        }
    }
}

impl Lattice {
    pub fn new() -> Self {
        Self::default()
    }

    /// 加边：**同 span 且同 surface** 的并行假设边 → 代价合并（保留最优 cost）；
    /// 跨节点（不同 span）严禁归并（P5）。
    pub fn add_edge(&mut self, span: Span, surface_key: u64, candidate: CandidateRef, cost: Q1616) {
        if let Some(e) = self
            .edges
            .iter_mut()
            .find(|e| e.span == span && e.surface_key == surface_key)
        {
            e.candidates.push(candidate);
            if cost.0 < e.cost.0 {
                e.cost = cost;
            }
        } else {
            self.edges.push(LatticeEdge {
                span,
                surface_key,
                candidates: SmallVec::from_slice(&[candidate]),
                correction: None,
                cost,
            });
        }
    }

    /// G10.3：generating_path 的 span 在当前 Lattice 中是否存在合法边（边界扫描 O(|path|)）
    pub fn edge_at_span(&self, span: Span) -> Option<&LatticeEdge> {
        self.edges.iter().find(|e| e.span == span)
    }

    /// 是否含纠错假设边
    pub fn has_correction_edges(&self) -> bool {
        self.edges.iter().any(|e| e.correction.is_some())
    }
}

/// ScoreVector（§4.2）—— Stage C 中间产物：分项分数（可观测，用于置信度与调试）
///
/// 贝叶斯分解：`fusion ≈ base_lm − channel_cost + memory + neural`（再经长度归一等）。
/// `channel_cost` 是 `-log P(O|W)`（≥0）；Exact 匹配为 0。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScoreVector {
    /// 语言先验（词频 / bigram / 上下文），不含信道罚分
    pub base_lm: f32,
    /// 信道代价 NLL：`-log P(O|W)`；Exact = 0
    #[serde(default)]
    pub channel_cost: f32,
    pub memory: f32,
    pub neural: f32,
    pub fusion: f32,
    /// 组合置信度
    pub confidence: f32,
}

impl Default for ScoreVector {
    fn default() -> Self {
        Self {
            base_lm: 0.0,
            channel_cost: 0.0,
            memory: 0.0,
            neural: 0.0,
            fusion: 0.0,
            confidence: 0.0,
        }
    }
}

impl ScoreVector {
    /// 分项合计（log-odds：语言 + 增强 − 信道代价）
    pub fn components_sum(&self) -> f32 {
        self.base_lm - self.channel_cost + self.memory + self.neural
    }
}

/// RankedCandidate（InferenceResult 成员）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedCandidate {
    pub handle: CandidateHandle,
    pub score: f32,
    pub confidence: f32,
    /// 来源标记（三族 + Multi）
    pub source: CandidateSource,
}

/// InferenceResult（§4.2）—— Stage C 输出：Top-K 排序候选 + 置信度 + 来源标记
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceResult {
    pub candidates: Vec<RankedCandidate>,
    /// 候选代次（写回 CoreState.CandidateState.candidate_generation）
    pub candidate_generation: u64,
}

impl InferenceResult {
    pub fn new(candidate_generation: u64) -> Self {
        Self {
            candidates: Vec::new(),
            candidate_generation,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    pub fn top(&self) -> Option<&RankedCandidate> {
        self.candidates.first()
    }

    pub fn top_k(&self, k: usize) -> &[RankedCandidate] {
        &self.candidates[..self.candidates.len().min(k)]
    }

    /// 是否按分数降序（Top-K 排序不变量）
    pub fn is_sorted_by_score(&self) -> bool {
        self.candidates.windows(2).all(|w| w[0].score >= w[1].score)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crefs() -> (CandidateRef, CandidateRef) {
        (
            CandidateRef {
                arena_idx: 0,
                lexical_key: 1,
                handle: CandidateHandle::LexicalId(10),
            },
            CandidateRef {
                arena_idx: 1,
                lexical_key: 2,
                handle: CandidateHandle::LexicalId(20),
            },
        )
    }

    #[test]
    fn candidate_set_is_ordered_and_bounded() {
        let (a, b) = crefs();
        let mut set = CandidateSet::new(2);
        set.push(a);
        set.push(b);
        assert!(set.is_ordered_by_lexical_key());
        assert!(!set.over_budget());
        set.push(b);
        assert!(set.over_budget()); // G1：触顶 → spill 阶梯入口
    }

    #[test]
    fn lattice_dedups_same_span_same_surface_only() {
        let (a, b) = crefs();
        let mut lat = Lattice::new();
        lat.add_edge(Span::new(0, 2), 7, a, Q1616(5));
        // 同 span 同 surface → 代价合并（并行假设边）
        lat.add_edge(Span::new(0, 2), 7, b, Q1616(3));
        assert_eq!(lat.edges.len(), 1);
        assert_eq!(lat.edges[0].candidates.len(), 2);
        assert_eq!(lat.edges[0].cost, Q1616(3)); // 保留最优 cost

        // 不同 span（跨节点）→ 严禁归并（P5）
        lat.add_edge(Span::new(2, 4), 7, b, Q1616(1));
        assert_eq!(lat.edges.len(), 2);

        // 同 span 不同 surface → 并行边保持
        lat.add_edge(Span::new(0, 2), 8, b, Q1616(1));
        assert_eq!(lat.edges.len(), 3);
    }

    #[test]
    fn lattice_generating_path_span_lookup() {
        let (a, _) = crefs();
        let mut lat = Lattice::new();
        lat.add_edge(Span::new(0, 4), 9, a, Q1616(2));
        // G10.3：generating_path span 存在 → 可注入准入
        assert!(lat.edge_at_span(Span::new(0, 4)).is_some());
        assert!(lat.edge_at_span(Span::new(0, 3)).is_none());
    }

    #[test]
    fn inference_result_top_k_sorted() {
        let mut r = InferenceResult::new(1);
        r.candidates.push(RankedCandidate {
            handle: CandidateHandle::LexicalId(1),
            score: 2.0,
            confidence: 0.9,
            source: CandidateSource::Lexical,
        });
        r.candidates.push(RankedCandidate {
            handle: CandidateHandle::LexicalId(2),
            score: 1.0,
            confidence: 0.7,
            source: CandidateSource::Lexical,
        });
        assert!(r.is_sorted_by_score());
        assert_eq!(r.top().unwrap().handle, CandidateHandle::LexicalId(1));
        assert_eq!(r.top_k(1).len(), 1);
        assert_eq!(r.candidate_generation, 1);
    }

    #[test]
    fn score_vector_components() {
        let sv = ScoreVector {
            base_lm: 0.5,
            channel_cost: 0.1,
            memory: 0.2,
            neural: 0.1,
            fusion: 0.0,
            confidence: 0.0,
        };
        assert!((sv.components_sum() - 0.7).abs() < 1e-6);
    }

    #[test]
    fn pipeline_objects_serde_roundtrip() {
        let (a, _) = crefs();
        let mut lat = Lattice::new();
        lat.add_edge(Span::new(0, 2), 1, a, Q1616(1));
        let json = serde_json::to_string(&lat).unwrap();
        let back: Lattice = serde_json::from_str(&json).unwrap();
        assert_eq!(lat, back);
    }
}
