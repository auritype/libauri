//! 用户词典规模惩罚（RFC F1 脚手架）。
//!
//! \(\Delta_N = \lambda_1 \ln(N+1)\)，仅减在用户边的**语言分**（频次 unigram 或
//! Bigram/`whole_word_model_ln`），不改 Ctx / 信道 / `unigram_bonus` / 身份 +2，
//! **不写回** `user_weight`。
//!
//! 模型分是 nat，`Δ_N` 是词频通道的 score；统一用 `λ1` 是产品一致性选择，
//! 模型路径的概率解释为近似（RFC §5.3 R5）。
//!
//! `DecodeConfig` 默认关闭（单测隔离）；生产 `CoreConfig` 默认开启。
//! 见 `docs/governance/rfc/user-custom-dictionary.md` §五与 score-audit A2。

/// \(\Delta_N = \lambda_1 \ln(N+1)\)。\(N=0\) ⇒ 0。
#[inline]
pub fn penalty_log(lambda1: f64, n_entries: usize) -> f64 {
    if n_entries == 0 {
        // ln(1)=0；显式短路避免无意义的浮点噪声
        return 0.0;
    }
    lambda1 * ((n_entries as f64) + 1.0).ln()
}

/// 对用户边语言分注入一次规模惩罚；静态边原样返回。
#[inline]
pub fn adjust_language(is_user: bool, language: f64, enabled: bool, delta_n: f64) -> f64 {
    if is_user && enabled {
        language - delta_n
    } else {
        language
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn n_zero_is_identity() {
        assert_eq!(penalty_log(0.6, 0), 0.0);
        assert_eq!(adjust_language(true, -5.0, true, penalty_log(0.6, 0)), -5.0);
    }

    #[test]
    fn disabled_never_subtracts() {
        let d = penalty_log(0.6, 1000);
        assert!(d > 4.0);
        assert_eq!(adjust_language(true, -5.0, false, d), -5.0);
        assert_eq!(adjust_language(false, -5.0, true, d), -5.0);
    }

    #[test]
    fn same_delta_preserves_user_relative_order() {
        let d = penalty_log(0.6, 10);
        let a = adjust_language(true, -3.0, true, d);
        let b = adjust_language(true, -4.0, true, d);
        assert!(a > b);
        assert!((a - b) - (-3.0 - -4.0) < 1e-12);
    }

    #[test]
    fn n_approx_27_near_two_with_default_lambda() {
        // λ₁·ln(N+1)=2 ⇒ N+1 = e^(2/0.6) ⇒ N ≈ 27
        let d = penalty_log(0.6, 27);
        assert!((d - 2.0).abs() < 0.02, "got {d}");
    }
}
