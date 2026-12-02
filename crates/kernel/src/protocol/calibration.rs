//! N2 温度校准（§6.3）—— 每特征温度 + Tiny INT8 校准头（≤2KB）+ 线性链 canonical 回退
//!
//! - 每特征 `T_i`：不同任务（精排 / 续写 / Ghost 预测 / 合成生成）各采样温度。
//! - Tiny INT8 校准头：`offsets: [i8; N]`（每特征温度偏移）+ `scale`（刻度），
//!   总字节 ≤ `CALIBRATION_HEADER_MAX_BYTES`（2048）。
//! - 线性链 canonical 回退：`effective = clamp(base + offset_i × scale, 0.05, 2.0)`；
//!   默认校准头（全 0 偏移）→ `effective == base`（= `LlmConfig.temperature`，P2 一致）。
//! - protocol-preserving 纯值类型（serde）；运行时默认不改变既有行为。

use serde::{Deserialize, Serialize};

/// 校准头上界（Tiny INT8 ≤2KB，§6.3 N2）
pub const CALIBRATION_HEADER_MAX_BYTES: usize = 2048;

/// 温度特征（N2：每特征 T_i）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TemperatureFeature {
    /// 两段精排（64→16→8 Neural Reranker Stage 2）
    Rerank,
    /// Ghost Text 续写（流式）
    Continuation,
    /// Ghost 预测（非流式单发）
    GhostPrediction,
    /// 合成候选生成（Generative）
    SyntheticGeneration,
}

impl TemperatureFeature {
    /// 校准头偏移索引
    pub const fn index(&self) -> usize {
        match self {
            TemperatureFeature::Rerank => 0,
            TemperatureFeature::Continuation => 1,
            TemperatureFeature::GhostPrediction => 2,
            TemperatureFeature::SyntheticGeneration => 3,
        }
    }

    /// 特征总数（校准头固定槽位数）
    pub const fn count() -> usize {
        4
    }
}

/// Tiny INT8 校准头（N2；≤2KB）—— 每特征温度偏移 + 线性链 canonical 回退
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TemperatureCalibration {
    /// 每特征温度偏移（INT8；默认全 0 = 不校准 → effective == base）
    pub offsets: [i8; 4],
    /// 偏移刻度（默认 1.0）
    pub scale: f32,
    /// canonical 回退温度（默认 0.3 = `LlmConfig.temperature` 现值）
    pub canonical: f32,
}

impl Default for TemperatureCalibration {
    fn default() -> Self {
        Self {
            offsets: [0; 4],
            scale: 1.0,
            canonical: 0.3,
        }
    }
}

impl TemperatureCalibration {
    /// 线性链校准：`effective = clamp(base + offset_i × scale, 0.05, 2.0)`。
    /// 默认校准头（全 0 偏移）→ `effective == base`（P2 一致）。
    pub fn effective(&self, base: f32, feature: TemperatureFeature) -> f32 {
        let adjusted = base + self.offsets[feature.index()] as f32 * self.scale;
        adjusted.clamp(0.05, 2.0)
    }

    /// 校准头字节占用估计（≤2KB 契约；offsets 4B + scale 4B + canonical 4B = 12B）
    pub fn size_bytes(&self) -> usize {
        std::mem::size_of::<[i8; 4]>() + std::mem::size_of::<f32>() * 2
    }

    /// 是否处于默认（无校准）态 —— 运行时默认不改变既有行为
    pub fn is_default(&self) -> bool {
        self.offsets == [0; 4] && self.scale == 1.0 && self.canonical == 0.3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_calibration_equals_base() {
        // Gate：默认校准头 → effective == base（P2 一致，无行为变化）
        let h = TemperatureCalibration::default();
        assert!(h.is_default());
        assert_eq!(h.effective(0.3, TemperatureFeature::Rerank), 0.3);
        assert_eq!(h.effective(0.3, TemperatureFeature::Continuation), 0.3);
    }

    #[test]
    fn per_feature_offsets_apply() {
        let mut h = TemperatureCalibration::default();
        // 精排降低温度（-0.1）、续写提高温度（+0.2）
        h.offsets[TemperatureFeature::Rerank.index()] = -1;
        h.offsets[TemperatureFeature::Continuation.index()] = 2;
        h.scale = 0.1;
        assert!((h.effective(0.3, TemperatureFeature::Rerank) - 0.2).abs() < 1e-6);
        assert!((h.effective(0.3, TemperatureFeature::Continuation) - 0.5).abs() < 1e-6);
        // 特征隔离：GhostPrediction 未设偏移 → base
        assert_eq!(h.effective(0.3, TemperatureFeature::GhostPrediction), 0.3);
    }

    #[test]
    fn clamps_to_safe_range() {
        let mut h = TemperatureCalibration::default();
        h.offsets[TemperatureFeature::SyntheticGeneration.index()] = 100;
        h.scale = 1.0;
        assert!(h.effective(0.3, TemperatureFeature::SyntheticGeneration) <= 2.0);
        h.offsets[TemperatureFeature::SyntheticGeneration.index()] = -100;
        assert!(h.effective(0.3, TemperatureFeature::SyntheticGeneration) >= 0.05);
    }

    #[test]
    fn size_within_budget() {
        let h = TemperatureCalibration::default();
        assert!(
            h.size_bytes() <= CALIBRATION_HEADER_MAX_BYTES,
            "校准头 ≤2KB（实际 {}B）",
            h.size_bytes()
        );
    }
}
