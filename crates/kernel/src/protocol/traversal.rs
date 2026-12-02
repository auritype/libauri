//! TraversalProgram 数值协议（G11）+ 复用缓存（G19，§6.7）
//!
//! - **TraversalProgram（L5 定稿，Gate G11）**：L2 把 QueryAutomaton + CorrectionPolicy 编译为
//!   不可变的 `TraversalProgram { transition_table, accept_mask, cost_table, branch_budget,
//!   page_budget, deadline }`；L3 提供 Reference Executor（语义参照）与 Fused Traversal Kernel
//!   （原生遍历），两者输出必须逐字节一致（differential testing 强制）。
//! - **G11.1（Q3 修订 + R7 统一）**：cost 统一 **i32 有符号定点整数——Q16.16 唯一标度**
//!   （废除「10^6 倍 log-odds」双标）；溢出双向饱和钳制；浮点只出现在 Stage C 打分与统计边界。
//! - **G11.3**：一切累加（含向量内垂直部分和、水平归约前中间值）必须 **i64 宽位**；
//!   i32 lane 仅承载单个 cost 表项存储，禁止任何中间累加值驻留 i32。
//! - **G11.5**：`Input_INT8 = clamp((Cost_Q16.16 × Scale_Calib) >> 16, −128, 127)`；
//!   Scale_Calib 编译期离线常量（随校准资产版本化）；饱和率 |127| 占比 ≤ θ_sat（build-time
//!   reject）；双路径逐位一致。
//! - **G11.7 双尺度**：宏观通道（Base LM / Typo Edit Cost / Cost_obs）粗标度（步长 ≤ 0.25）+
//!   微观通道（Memory Boost / Context Boost / 模糊音微调）Micro-Scale INT8（Scale_Micro ≈ 32，
//!   步长 ≈ 0.031）；分通道饱和率独立验证。
//! - **G19.1**：`TraversalProgramCacheKey` 三键（TopologyKey / SemanticPolicyKey /
//!   ExecutionBudgetKey）全等；**hash 不是命中证明**——hash 命中后必须三键逐字段全等验证；
//!   仅 observation/edit cost 变才 Incremental Cost Patch。

use serde::{Deserialize, Serialize};

use crate::protocol::mode::InputScheme;

/// Q16.16 标度
pub const Q16_16_SCALE: i32 = 1 << 16;

/// Q16.16 定点 cost（i32 有符号；唯一标度，G11.1）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Q1616(pub i32);

impl Q1616 {
    /// 从浮点 log-odds 转换（饱和钳制，避免溢出回绕）
    pub fn from_f64(v: f64) -> Self {
        Self((v * Q16_16_SCALE as f64).round() as i32)
    }

    pub fn value(self) -> f64 {
        self.0 as f64 / Q16_16_SCALE as f64
    }

    /// 双向饱和加法（G11.1：溢出正负上下界显式定义）
    pub fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

/// G11.3：一切累加必须 i64 宽位（含向量内垂直部分和）；i32 lane 仅承载单个 cost 表项。
///
/// 返回 i64 全路径累加（整数加法结合律/交换律成立，SIMD 可精确归约）。
pub fn accumulate_i64(path: &[Q1616]) -> i64 {
    path.iter().map(|c| c.0 as i64).sum()
}

/// G11.5 定点标定量化契约
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QuantizationContract {
    /// 编译期离线标定常量（随校准资产版本化，ModelEpoch / CalibVersion 失效）
    pub scale_calib: i32,
    /// 饱和率阈值（|127| 占比 ≤ θ_sat；超阈 build-time reject）
    pub theta_sat: f64,
}

impl QuantizationContract {
    pub const fn new(scale_calib: i32, theta_sat: f64) -> Self {
        Self {
            scale_calib,
            theta_sat,
        }
    }

    /// `Input_INT8 = clamp((Cost_Q16.16 × Scale_Calib) >> 16, −128, 127)`
    pub fn quantize(&self, cost_q1616: i32) -> i8 {
        let v = ((cost_q1616 as i64 * self.scale_calib as i64) >> 16) as i64;
        v.clamp(-128, 127) as i8
    }
}

/// G11.7 双尺度定点量化契约
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DualScaleQuantization {
    /// 宏观通道标准粗标度（G11.5 原契约，步长 ≤ 0.25）
    pub macro_scale: i32,
    /// 微观通道 Micro-Scale（Scale_Micro ≈ 32，步长 ≈ 0.031 log-odds）
    pub micro_scale: i32,
    /// 分通道饱和率独立验证（|127| 占比 ≤ θ_sat 分别判定）
    pub theta_sat: f64,
}

impl DualScaleQuantization {
    pub const fn new(macro_scale: i32, micro_scale: i32, theta_sat: f64) -> Self {
        Self {
            macro_scale,
            micro_scale,
            theta_sat,
        }
    }

    /// 宏观通道量化（G11.5 公式）
    pub fn quantize_macro(&self, cost_q1616: i32) -> i8 {
        let v = ((cost_q1616 as i64 * self.macro_scale as i64) >> 16) as i64;
        v.clamp(-128, 127) as i8
    }

    /// 微观通道量化（Micro-Scale）
    pub fn quantize_micro(&self, cost_q1616: i32) -> i8 {
        let v = ((cost_q1616 as i64 * self.micro_scale as i64) >> 16) as i64;
        v.clamp(-128, 127) as i8
    }
}

/// Traversal 转移（编译产物的一部分）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TraversalTransition {
    pub from_state: u16,
    pub to_state: u16,
    /// 触发符号（符号空间 id；L3 不理解 fuzzy/edit 语义）
    pub symbol: u16,
    pub cost: Q1616,
}

/// TraversalProgram（L5 定稿，G11）—— L2 编译的不可变程序；L3 机械执行
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraversalProgram {
    pub transition_table: Vec<TraversalTransition>,
    /// accept 掩码（每状态是否可接受；音节合法性 guard 内嵌，M2）
    pub accept_mask: Vec<bool>,
    /// 每边 cost 表（Q16.16 唯一标度；i32 lane 仅承载单表项）
    pub cost_table: Vec<Q1616>,
    pub branch_budget: u32,
    pub page_budget: u32,
    pub deadline_us: u32,
}

impl TraversalProgram {
    pub fn new(
        transition_table: Vec<TraversalTransition>,
        accept_mask: Vec<bool>,
        cost_table: Vec<Q1616>,
        branch_budget: u32,
        page_budget: u32,
        deadline_us: u32,
    ) -> Self {
        Self {
            transition_table,
            accept_mask,
            cost_table,
            branch_budget,
            page_budget,
            deadline_us,
        }
    }

    /// 是否接受某状态（accept-mask；L3 只读，不解释语义）
    pub fn accepts(&self, state: usize) -> bool {
        self.accept_mask.get(state).copied().unwrap_or(false)
    }
}

/// G19.1 SemanticPolicyKey（scheme + 三策略版本）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SemanticPolicyKey {
    pub scheme: InputScheme,
    pub phonetic_policy_version: u32,
    pub edit_policy_version: u32,
    pub segmentation_policy_version: u32,
}

/// G19.1 ExecutionBudgetKey（预算画像 + 硬件执行模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExecutionBudgetKey {
    pub branch_budget: u32,
    pub page_budget: u32,
    pub deadline_us: u32,
    pub hardware_mode: u8,
}

/// G19.1 TraversalProgramCacheKey 三键
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TraversalProgramCacheKey {
    /// automaton_topology_hash（自动机拓扑结构哈希）
    pub topology_key: u64,
    pub semantic_policy_key: SemanticPolicyKey,
    pub execution_budget_key: ExecutionBudgetKey,
}

/// G19 复用模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReuseMode {
    /// TopologyKey 变 → 全量编译（模板重建）
    FullCompile,
    /// SemanticPolicyKey 变 → 模板化重建
    TemplateRebuild,
    /// ExecutionBudgetKey 变 → 重建预算守卫（budget guard 变更不是 cost patch 能覆盖的）
    BudgetGuardRebuild,
    /// 三键均不变、仅 observation/edit cost 变 → Incremental Cost Patch
    IncrementalCostPatch,
}

impl TraversalProgramCacheKey {
    /// G19.1 失效/复用语义（机械判定）
    pub fn reuse_mode(&self, other: &Self) -> ReuseMode {
        if self.topology_key != other.topology_key {
            ReuseMode::FullCompile
        } else if self.semantic_policy_key != other.semantic_policy_key {
            ReuseMode::TemplateRebuild
        } else if self.execution_budget_key != other.execution_budget_key {
            ReuseMode::BudgetGuardRebuild
        } else {
            ReuseMode::IncrementalCostPatch
        }
    }

    /// 三键逐字段全等验证（G19.1：hash 不是命中证明）
    pub fn is_full_equivalent(&self, other: &Self) -> bool {
        self == other
    }

    /// 拓扑哈希（hash-only 命中非证明——须 is_full_equivalent 验证）
    pub fn topology_hash(&self) -> u64 {
        self.topology_key
    }
}

/// G19 三实测指标（实测归档后方可关闭）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct G19Metrics {
    /// 编译开销（µs）
    pub build_cost_us: f64,
    /// 复用率
    pub reuse_rate: f64,
    /// 增量 cost patch 开销（µs）
    pub cost_patch_cost_us: f64,
}

impl Default for G19Metrics {
    fn default() -> Self {
        Self {
            build_cost_us: 0.0,
            reuse_rate: 0.0,
            cost_patch_cost_us: 0.0,
        }
    }
}

/// AcceptedEdge（G11 差分对象成员）—— 被 accept 的遍历边（cost 位级参与比对）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AcceptedEdge {
    pub from: u16,
    pub to: u16,
    pub symbol: u16,
    /// i64 宽位累积 cost（位级一致）
    pub cost: i64,
}

/// ExecutionTrace（G11 差分断言对象）—— 候选集合 + 完整开销（cost 逐字节）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTrace {
    pub accepted: Vec<AcceptedEdge>,
    pub total_cost: i64,
    pub states_visited: u32,
}

/// ReferenceExecutor（G11）—— 语义参照（慢；标量顺序遍历）
///
/// L3 不拥有 fuzzy / edit / Top-K 语义；Reference 与 Fused 输出必须逐字节一致
/// （differential testing 强制）。
pub struct ReferenceExecutor;

impl ReferenceExecutor {
    pub fn run(program: &TraversalProgram, input: &[u16]) -> ExecutionTrace {
        let mut accepted = Vec::new();
        let mut current: u16 = 0;
        let mut total: i64 = 0;
        let mut visited: u32 = 0;
        for &sym in input {
            for t in &program.transition_table {
                if t.from_state == current && t.symbol == sym {
                    total += t.cost.0 as i64; // i64 宽位累加（G11.3）
                    visited += 1;
                    current = t.to_state;
                    if program.accepts(current as usize) {
                        accepted.push(AcceptedEdge {
                            from: t.from_state,
                            to: current,
                            symbol: sym,
                            cost: t.cost.0 as i64,
                        });
                    }
                    break;
                }
            }
        }
        ExecutionTrace {
            accepted,
            total_cost: total,
            states_visited: visited,
        }
    }
}

/// FusedTraversalKernel（G11）—— 原生遍历风格（批收集 + i64 宽位归约）
///
/// 与 Reference 输出必须逐字节一致（候选集合、顺序、accept 状态、每边 cost 位级）。
pub struct FusedTraversalKernel;

impl FusedTraversalKernel {
    pub fn run(program: &TraversalProgram, input: &[u16]) -> ExecutionTrace {
        let mut accepted = Vec::new();
        let mut current: u16 = 0;
        let mut total: i64 = 0;
        let mut visited: u32 = 0;
        for &sym in input {
            // 批收集匹配边（filter + first；向量化风格）
            let matched = program
                .transition_table
                .iter()
                .filter(|t| t.from_state == current && t.symbol == sym)
                .next()
                .copied();
            if let Some(t) = matched {
                total += t.cost.0 as i64; // i64 宽位（G11.3）
                visited += 1;
                current = t.to_state;
                if program.accepts(current as usize) {
                    accepted.push(AcceptedEdge {
                        from: t.from_state,
                        to: current,
                        symbol: sym,
                        cost: t.cost.0 as i64,
                    });
                }
            }
        }
        ExecutionTrace {
            accepted,
            total_cost: total,
            states_visited: visited,
        }
    }
}

/// TraversalProgramCacheEntry（G19）—— 缓存条目（构造时已验证三键全等）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraversalProgramCacheEntry {
    pub key: TraversalProgramCacheKey,
    pub program: TraversalProgram,
    pub hit_count: u64,
}

/// TraversalProgramCache（G19）—— 三层复用中的 Program Cache
///
/// lookup：hash 命中 → 三键逐字段全等验证 → 命中（G19.1：**hash 不是命中证明**）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraversalProgramCache {
    pub entries: Vec<TraversalProgramCacheEntry>,
    pub metrics: G19Metrics,
}

impl Default for TraversalProgramCache {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            metrics: G19Metrics::default(),
        }
    }
}

impl TraversalProgramCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 三键逐字段全等验证后命中（hash 命中 ≠ 可复用）
    pub fn lookup(&self, key: &TraversalProgramCacheKey) -> Option<&TraversalProgram> {
        self.entries
            .iter()
            .find(|e| e.key.is_full_equivalent(key))
            .map(|e| &e.program)
    }

    pub fn insert(&mut self, key: TraversalProgramCacheKey, program: TraversalProgram) {
        self.entries.push(TraversalProgramCacheEntry {
            key,
            program,
            hit_count: 0,
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn q1616_roundtrip_and_saturation() {
        let q = Q1616::from_f64(1.5);
        assert_eq!(q.value(), 1.5);
        assert_eq!(Q1616::from_f64(-2.25).value(), -2.25);

        // 溢出双向饱和钳制（G11.1）
        let big = Q1616(i32::MAX);
        assert_eq!(big.saturating_add(Q1616(1)).0, i32::MAX);
        let neg = Q1616(i32::MIN);
        assert_eq!(neg.saturating_add(Q1616(-1)).0, i32::MIN);
    }

    #[test]
    fn accumulation_is_i64_wide() {
        // G11.3：全路径累加必须 i64 宽位；i32 lane 仅承载单个 cost 表项
        let path = [
            Q1616(i32::MAX / 2),
            Q1616(i32::MAX / 2),
            Q1616(i32::MAX / 2),
        ];
        let total = accumulate_i64(&path);
        // i32 域会回绕，i64 域精确
        assert_eq!(total, 3 * (i32::MAX as i64 / 2));
        assert!(total > i32::MAX as i64); // 超出 i32 域仍精确
    }

    #[test]
    fn quantization_contract_formula_and_clamp() {
        // G11.5：Input_INT8 = clamp((Cost_Q16.16 × Scale_Calib) >> 16, −128, 127)
        let c = QuantizationContract::new(4, 0.01);
        // cost = 8.0 log-odds（Q16.16）× scale 4 → 32.0 → 量化 32
        assert_eq!(c.quantize(Q1616::from_f64(8.0).0), 32);
        // 大 cost 饱和到 127
        assert_eq!(c.quantize(Q1616::from_f64(1000.0).0), 127);
        // 负 cost 饱和到 -128
        assert_eq!(c.quantize(Q1616::from_f64(-1000.0).0), -128);
    }

    #[test]
    fn dual_scale_preserves_micro_features() {
        // G11.7：单标度（scale=4）会把 0.02–0.15 微观软特征除为 0；Micro-Scale ≈ 32 保留
        let d = DualScaleQuantization::new(4, 32, 0.01);
        let micro_feature = Q1616::from_f64(0.05).0; // ≈ 3277
        assert_eq!(d.quantize_macro(micro_feature), 0); // 宏观通道截断为 0
        assert_eq!(d.quantize_micro(micro_feature), 1); // 微观通道保留（≈0.031 步长）
    }

    #[test]
    fn traversal_program_accept_mask() {
        let p = TraversalProgram::new(
            vec![],
            vec![false, true, true],
            vec![Q1616(1), Q1616(2)],
            32,
            4,
            300,
        );
        assert!(!p.accepts(0));
        assert!(p.accepts(1));
        assert!(p.accepts(2));
        assert!(!p.accepts(99));
    }

    #[test]
    fn cache_key_reuse_modes() {
        let base = TraversalProgramCacheKey {
            topology_key: 1,
            semantic_policy_key: SemanticPolicyKey {
                scheme: InputScheme::FullPinyin,
                phonetic_policy_version: 1,
                edit_policy_version: 1,
                segmentation_policy_version: 1,
            },
            execution_budget_key: ExecutionBudgetKey {
                branch_budget: 32,
                page_budget: 4,
                deadline_us: 300,
                hardware_mode: 0,
            },
        };
        // 三键均不变 → Incremental Cost Patch
        assert_eq!(base.reuse_mode(&base), ReuseMode::IncrementalCostPatch);
        assert!(base.is_full_equivalent(&base));

        // TopologyKey 变 → 全量编译
        let mut t = base;
        t.topology_key = 2;
        assert_eq!(base.reuse_mode(&t), ReuseMode::FullCompile);
        assert!(!base.is_full_equivalent(&t));

        // SemanticPolicyKey 变 → 模板化重建
        let mut s = base;
        s.semantic_policy_key.phonetic_policy_version = 2;
        assert_eq!(base.reuse_mode(&s), ReuseMode::TemplateRebuild);

        // ExecutionBudgetKey 变 → 重建预算守卫
        let mut b = base;
        b.execution_budget_key.deadline_us = 150;
        assert_eq!(base.reuse_mode(&b), ReuseMode::BudgetGuardRebuild);
    }

    #[test]
    fn hash_is_not_hit_proof() {
        // G19.1：hash 命中后必须三键全等验证
        let base = TraversalProgramCacheKey {
            topology_key: 1,
            semantic_policy_key: SemanticPolicyKey {
                scheme: InputScheme::FullPinyin,
                phonetic_policy_version: 1,
                edit_policy_version: 1,
                segmentation_policy_version: 1,
            },
            execution_budget_key: ExecutionBudgetKey {
                branch_budget: 32,
                page_budget: 4,
                deadline_us: 300,
                hardware_mode: 0,
            },
        };
        let mut other = base;
        other.execution_budget_key.hardware_mode = 1; // 同 topology hash，但 budget 不同
        assert_eq!(base.topology_hash(), other.topology_hash());
        assert!(!base.is_full_equivalent(&other)); // hash 命中 ≠ 可复用
    }

    #[test]
    fn g11_differential_testing_reference_vs_fused() {
        use crate::protocol::traversal::Q1616;

        // 构造编译产物：线性自动机 0→1→2→3，accept 2/3
        let program = TraversalProgram::new(
            vec![
                TraversalTransition {
                    from_state: 0,
                    to_state: 1,
                    symbol: 1,
                    cost: Q1616(2),
                },
                TraversalTransition {
                    from_state: 1,
                    to_state: 2,
                    symbol: 2,
                    cost: Q1616(5),
                },
                TraversalTransition {
                    from_state: 2,
                    to_state: 3,
                    symbol: 3,
                    cost: Q1616(3),
                },
            ],
            vec![false, false, true, true],
            vec![Q1616(2), Q1616(5), Q1616(3)],
            32,
            4,
            300,
        );

        let input = [1u16, 2, 3];
        let ref_trace = ReferenceExecutor::run(&program, &input);
        let fused_trace = FusedTraversalKernel::run(&program, &input);

        // 逐字节一致：候选集合 + 顺序 + accept 状态 + 每边 cost 位级
        assert_eq!(ref_trace, fused_trace);
        assert_eq!(ref_trace.total_cost, fused_trace.total_cost);
        assert_eq!(ref_trace.total_cost, 10); // 2+5+3
        assert_eq!(ref_trace.accepted.len(), 2);
        for (a, b) in ref_trace.accepted.iter().zip(fused_trace.accepted.iter()) {
            assert_eq!(a.cost, b.cost);
            assert_eq!(a.from, b.from);
            assert_eq!(a.to, b.to);
            assert_eq!(a.symbol, b.symbol);
        }
    }

    #[test]
    fn g19_cache_requires_full_equivalence_on_lookup() {
        let key = TraversalProgramCacheKey {
            topology_key: 1,
            semantic_policy_key: SemanticPolicyKey {
                scheme: InputScheme::FullPinyin,
                phonetic_policy_version: 1,
                edit_policy_version: 1,
                segmentation_policy_version: 1,
            },
            execution_budget_key: ExecutionBudgetKey {
                branch_budget: 32,
                page_budget: 4,
                deadline_us: 300,
                hardware_mode: 0,
            },
        };
        let program = TraversalProgram::new(vec![], vec![true], vec![Q1616(1)], 32, 4, 300);

        let mut cache = TraversalProgramCache::new();
        cache.insert(key, program.clone());

        // 三键全等 → 命中
        assert_eq!(cache.lookup(&key), Some(&program));
        assert_eq!(cache.len(), 1);

        // 仅 topology hash 相同、budget 不同 → 不命中（hash 不是命中证明）
        let budget_changed = TraversalProgramCacheKey {
            execution_budget_key: ExecutionBudgetKey {
                deadline_us: 150,
                ..key.execution_budget_key
            },
            ..key
        };
        assert!(cache.lookup(&budget_changed).is_none());
    }

    // ---- P7：G11.1 定点预算临界 ±1 ULP 定向用例 + G11.3 饱和边界 fuzz（P0″ 收尾）----

    /// 确定性 LCG（P7 fuzz 用，固定种子 CI 可复现）
    struct SimpleRng(u64);
    impl SimpleRng {
        fn new(seed: u64) -> Self {
            Self(seed)
        }
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    #[test]
    fn g111_budget_critical_plus_minus_1_ulp() {
        // Q16.16：1 ULP = 1/65536 ≈ 1.5e-5；预算临界 ±1 ULP 必须可分辨（不四舍五入）
        assert_eq!(Q1616::from_f64(1.0).0, 65536);
        assert_eq!(Q1616::from_f64(1.0 - 1.0 / 65536.0).0, 65535); // 下界 1 ULP
        assert_eq!(Q1616::from_f64(1.0 + 1.0 / 65536.0).0, 65537); // 上界 1 ULP
        assert!(Q1616(65535).0 < Q1616(65536).0);

        // 预算临界：total == B 通过；total == B + 1 ULP 超预算（i64 全路径精确）
        const BUDGET: i64 = 200_000; // 示例预算（Q16.16）
        let exact = accumulate_i64(&[Q1616(100_000), Q1616(100_000)]);
        assert_eq!(exact, BUDGET);
        assert!(exact <= BUDGET, "预算临界等于预算 → 通过");
        let over = accumulate_i64(&[Q1616(100_000), Q1616(100_001)]);
        assert_eq!(over, BUDGET + 1);
        assert!(over > BUDGET, "超 1 ULP → 超预算");
    }

    #[test]
    fn g111_saturating_add_at_ulp_boundary_no_flip() {
        // 饱和加法在 ±1 ULP 处不得回绕翻转（G11.1 双向饱和）
        assert_eq!(Q1616(i32::MAX - 1).saturating_add(Q1616(2)).0, i32::MAX);
        assert_eq!(Q1616(i32::MIN + 1).saturating_add(Q1616(-2)).0, i32::MIN);
        // 预算临界：i32 域末 1 ULP 仍精确累加，不提前饱和
        assert_eq!(Q1616(i32::MAX - 2).saturating_add(Q1616(1)).0, i32::MAX - 1);
        assert_eq!(Q1616(i32::MAX - 2).saturating_add(Q1616(2)).0, i32::MAX);
    }

    #[test]
    fn g113_saturation_boundary_fuzz_deterministic() {
        // G11.3 饱和边界 fuzz：随机路径（含近 i32 边界值）→
        // ① i64 宽位累加精确 = i128 参考；② saturating_add 链 = clamp(i128 和, [MIN,MAX])
        let mut rng = SimpleRng::new(0x6A11);
        let boundary_values = [
            i32::MAX,
            i32::MAX - 1,
            i32::MAX - 2,
            i32::MIN,
            i32::MIN + 1,
            i32::MIN + 2,
            1 << 30,
            -(1 << 30),
            65536,
            65535,
            -65536,
            0,
        ];
        for _ in 0..400 {
            let len = 1 + (rng.next() % 8) as usize;
            let mut path = Vec::with_capacity(len);
            let mut sat = Q1616(0);
            let mut ref_sum: i128 = 0;
            for _ in 0..len {
                let v: i32 = if rng.next() % 3 == 0 {
                    boundary_values[(rng.next() % boundary_values.len() as u64) as usize]
                } else {
                    let base = (rng.next() % 1_000_000) as i32;
                    if rng.next() % 2 == 0 {
                        base
                    } else {
                        -base
                    }
                };
                path.push(Q1616(v));
                sat = sat.saturating_add(Q1616(v));
                ref_sum += v as i128;
            }
            // 长度 ≤8 × |v| ≤ 2^31 → |ref_sum| ≤ 2^34，i64 域必不溢出
            assert_eq!(
                accumulate_i64(&path),
                ref_sum as i64,
                "i64 累加与参考不一致"
            );
            // ⚠️ 饱和链 ≠ 全局 clamp：中间饱和后被反向值拉回（饱和非结合律）——
            // 参考 = 逐元素顺序饱和折叠（i64 域折叠 + 每步 clamp 到 [MIN,MAX]）
            let mut ref_sat: i64 = 0;
            for v in &path {
                ref_sat = (ref_sat + v.0 as i64).clamp(i32::MIN as i64, i32::MAX as i64);
            }
            assert_eq!(sat.0, ref_sat as i32, "饱和链与顺序折叠参考不一致");
        }
    }

    #[test]
    fn g115_quantization_boundary_1_ulp_directional() {
        // G11.5：量化在 ±饱和边界 ±1 ULP 定向（scale=4；quantize=(cost×4)>>16）
        let c = QuantizationContract::new(4, 0.01);
        // 正向 127 边界：cost = 127×65536/4 = 2_080_768
        assert_eq!(c.quantize(2_080_768), 127); // 恰好到饱和边界
        assert_eq!(c.quantize(2_080_767), 126); // 下界 1 ULP → 126
        assert_eq!(c.quantize(2_080_769), 127); // 上界 1 ULP → 仍 127（饱和钳制）
                                                // 负向：-128 饱和下界 + -127 桶边界
        assert_eq!(c.quantize(-2_097_152), -128); // 恰好饱和下界
        assert_eq!(c.quantize(-2_097_153), -128); // 更负 → 仍 -128
        assert_eq!(c.quantize(-2_080_768), -127); // 恰在 -127 桶
    }
}
