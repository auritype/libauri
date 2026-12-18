//! `auri-rerank-4m` provider（`auri-neural-rerank`；本地唯一生产模型）。
//!
//! 字符级上下文交叉编码器：输入是**已上屏汉字 + 候选汉字**，不读拼音也不读五笔码。
//! 拼音同步过滤与五笔精确词组切片共用；只重排引擎已召回的候选，不生成候选。
//!
//! 这里刻意保留上游的两个门控：
//! - 首选是可信词典整键命中 → 不重排（词典命中携带语料词频，覆盖会掉分）；
//! - 只比较“答满整个键”的候选，且最多 9 个（上游 `COMPARED`）。
//!
//! 两条门控一起保证 `zai` 这类整键词典命中不会被 4M 改序；即使首选不是可信
//! 词典命中，候选池里第 32 位的生僻字也进不了比较集。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use auri_neural_rerank::{ModelInfo, Reranker, SentenceModel};
use auri_protocol::{is_rare_ideograph, NeuralCandidateFacts};

/// 上游参考实现的上限： `COMPARED = 9`。
const COMPARED: usize = 9;

/// 4M 模型 + 跨键前缀/续算缓存。
pub struct FourMProvider {
    reranker: Reranker,
    model_name: &'static str,
    model_sha256: String,
}

impl FourMProvider {
    /// 从 `.safetensors` 加载。权重是不可信二进制；上游 loader 会做 schema 2.1 契约、维度与边界校验。
    pub fn load(path: &Path, model_name: &'static str) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let model_sha256 = sha256_hex(&bytes);
        let model =
            SentenceModel::load(&bytes).map_err(|e| format!("load {}: {e}", path.display()))?;
        Ok(Self {
            reranker: Reranker::new(Arc::new(model)),
            model_name,
            model_sha256,
        })
    }

    /// 进程级共享权重（内容寻址缓存）：单次读取文件并计算 SHA-256，消除双重读盘与 TOCTOU 窗口；
    /// Reranker（前缀/续算缓存）仍按会话独立创建。
    pub fn load_cached(path: &Path, model_name: &'static str) -> Result<Self, String> {
        Self::load_cached_verified(path, model_name, None)
    }

    /// Single-read verified load with content-addressed process cache (keyed by SHA-256).
    ///
    /// A missing/empty `expected_sha256` skips the pin check while still hashing the single read
    /// buffer to key the cache; a mismatch rejects before parsing so the caller fails open instead
    /// of executing unknown weights.
    pub fn load_cached_verified(
        path: &Path,
        model_name: &'static str,
        expected_sha256: Option<&str>,
    ) -> Result<Self, String> {
        const MAX_CACHED_MODELS: usize = 2;
        static MODELS: OnceLock<Mutex<HashMap<String, Arc<SentenceModel>>>> = OnceLock::new();

        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let actual_sha256 = sha256_hex(&bytes);
        if let Some(expected) = expected_sha256.filter(|value| !value.is_empty()) {
            if !actual_sha256.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "model hash mismatch: expected {expected}, got {actual_sha256}"
                ));
            }
        }

        let models = MODELS.get_or_init(|| Mutex::new(HashMap::new()));
        let model = {
            let mut guard = models
                .lock()
                .map_err(|_| "4M model cache poisoned".to_string())?;
            if let Some(cached) = guard.get(&actual_sha256) {
                Arc::clone(cached)
            } else {
                let loaded = Arc::new(
                    SentenceModel::load(&bytes)
                        .map_err(|e| format!("load {}: {e}", path.display()))?,
                );
                while guard.len() >= MAX_CACHED_MODELS {
                    let Some(oldest) = guard.keys().next().cloned() else {
                        break;
                    };
                    guard.remove(&oldest);
                }
                guard.insert(actual_sha256.clone(), Arc::clone(&loaded));
                loaded
            }
        };

        Ok(Self {
            reranker: Reranker::new(model),
            model_name,
            model_sha256: actual_sha256,
        })
    }

    /// 与上游 `best_where` 同语义，但返回完整排序供 Slot 1..N 使用。
    ///
    /// `candidates` 与 `facts` 逐项对齐；返回的索引指向输入切片。
    /// 空 = 本次不重排（首选可信词典命中 / 未答满键 / 可比候选不足 2）。
    pub fn rerank(
        &mut self,
        context: &str,
        candidates: &[(&str, NeuralCandidateFacts)],
        max_candidates: usize,
        experimental_unfiltered: bool,
    ) -> Vec<(usize, f32)> {
        let indices = comparable_indices(candidates, experimental_unfiltered);
        if indices.len() < 2 {
            return Vec::new();
        }
        let texts: Vec<&str> = indices.iter().map(|&i| candidates[i].0).collect();
        let scores = self.reranker.log_probabilities(context, &texts);
        if scores.len() != indices.len() {
            return Vec::new();
        }
        let mut ranked: Vec<(usize, f32)> = indices.into_iter().zip(scores).collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        let limit = if experimental_unfiltered {
            max_candidates.max(1)
        } else {
            max_candidates.max(1).min(COMPARED)
        };
        ranked.truncate(limit);
        ranked
    }

    /// 每条候选的平均每字 log-prob，顺序与输入一致；不做门控。
    pub fn log_probabilities(&mut self, context: &str, texts: &[&str]) -> Vec<f32> {
        self.reranker.log_probabilities(context, texts)
    }

    /// 每条候选在 `at` 位置的条件 log-prob；紧跟在 `log_probabilities`
    /// 之后调用时复用已算过的 run，不再前向。
    pub fn log_probability_at(&mut self, context: &str, texts: &[&str], at: usize) -> Vec<f32> {
        self.reranker.log_probability_at(context, texts, at)
    }

    /// `log_probabilities` 此刻要跑的前向位置数；不计算、不改缓存。
    pub fn planned_positions(&self, context: &str, texts: &[&str]) -> usize {
        self.reranker.planned_positions(context, texts)
    }

    /// True when every character of `text` has a vocabulary id (not `<unk>`).
    pub fn knows_all(&self, text: &str) -> bool {
        text.chars()
            .all(|ch| self.reranker.model().token(ch).is_some())
    }

    pub fn model_info(&self) -> &ModelInfo {
        self.reranker.model().info()
    }

    pub fn model_sha256(&self) -> &str {
        &self.model_sha256
    }

    pub fn name(&self) -> (&'static str, &'static str, &'static str) {
        ("cpu", self.model_name, "char-rerank-lm")
    }
}

/// 上游门控的纯函数版本：返回可比较候选的原始下标。
///
/// 规则与 `auri_neural_rerank::comparable` 一致：首选可信词典命中或未答满键 → 空；
/// 只取答满键的候选，最多 9 个。
fn comparable_indices(
    candidates: &[(&str, NeuralCandidateFacts)],
    experimental_unfiltered: bool,
) -> Vec<usize> {
    if experimental_unfiltered {
        // 实验模式：不再按可信词典/整键/生僻字/9 候选截断；让模型看到全部候选。
        return (0..candidates.len()).collect();
    }
    let Some((leader_text, leader)) = candidates.first() else {
        return Vec::new();
    };
    if leader.trusted_dictionary_hit
        || !leader.answers_key
        || leader_text.chars().any(is_rare_ideograph)
    {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(COMPARED);
    for (index, (text, facts)) in candidates.iter().enumerate() {
        if facts.answers_key && !text.chars().any(is_rare_ideograph) {
            out.push(index);
            if out.len() == COMPARED {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Product weight is not a sibling of this crate. Tests use `AURI_4M_MODEL`
    /// or the installed path, and skip when neither is present.
    fn four_m_asset() -> Option<std::path::PathBuf> {
        if let Ok(path) = std::env::var("AURI_4M_MODEL") {
            let path = std::path::PathBuf::from(path);
            if path.is_file() {
                return Some(path);
            }
        }
        let installed =
            std::path::PathBuf::from("/usr/share/auritype/models/auri-rerank-4m.safetensors");
        installed.is_file().then_some(installed)
    }

    fn facts(answers_key: bool, trusted: bool) -> NeuralCandidateFacts {
        NeuralCandidateFacts {
            answers_key,
            trusted_dictionary_hit: trusted,
        }
    }

    fn texts(n: usize) -> Vec<&'static str> {
        // 只用于门控测试，不进入模型。
        const POOL: &[&str] = &["载", "在", "再", "灾", "仔", "宰", "栽", "哉", "崽", "𠕅"];
        POOL[..n].to_vec()
    }

    #[test]
    fn trusted_dictionary_leader_declines() {
        let t = texts(4);
        let f = vec![
            facts(true, true),
            facts(true, false),
            facts(true, false),
            facts(true, false),
        ];
        let cands: Vec<(&str, NeuralCandidateFacts)> = t.into_iter().zip(f).collect();
        assert!(comparable_indices(&cands, false).is_empty());
    }

    #[test]
    fn leader_not_answering_key_declines() {
        let t = texts(3);
        let f = vec![facts(false, false), facts(true, false), facts(true, false)];
        let cands: Vec<(&str, NeuralCandidateFacts)> = t.into_iter().zip(f).collect();
        assert!(comparable_indices(&cands, false).is_empty());
    }

    #[test]
    fn rare_ideographs_are_not_comparable() {
        let t = texts(4); // 载/在/再/灾；第 4 个不是 𠕅
        let f = vec![
            facts(true, false),
            facts(true, false),
            facts(true, false),
            facts(true, false),
        ];
        let mut cands: Vec<(&str, NeuralCandidateFacts)> = t.into_iter().zip(f).collect();
        cands.push(("𠕅", facts(true, false)));
        assert_eq!(comparable_indices(&cands, false), vec![0, 1, 2, 3]);
    }

    #[test]
    fn rare_leader_declines() {
        let cands = vec![("𠕅", facts(true, false)), ("在", facts(true, false))];
        assert!(comparable_indices(&cands, false).is_empty());
    }

    #[test]
    fn caps_comparable_set_at_nine() {
        let texts: Vec<String> = (0..20).map(|i| format!("c{i}")).collect();
        let facts = vec![facts(true, false); 20];
        let cands: Vec<(&str, NeuralCandidateFacts)> =
            texts.iter().map(|s| s.as_str()).zip(facts).collect();
        assert_eq!(
            comparable_indices(&cands, false),
            (0..9).collect::<Vec<_>>()
        );
    }

    #[test]
    fn skips_candidates_that_do_not_answer_key() {
        let t = texts(5);
        let f = vec![
            facts(true, false),
            facts(false, false),
            facts(true, false),
            facts(true, false),
            facts(false, false),
        ];
        let cands: Vec<(&str, NeuralCandidateFacts)> = t.into_iter().zip(f).collect();
        assert_eq!(comparable_indices(&cands, false), vec![0, 2, 3]);
    }

    #[test]
    fn experimental_unfiltered_keeps_trusted_and_rare_candidates() {
        let cands = vec![
            ("载", facts(true, true)),
            ("𠕅", facts(true, true)),
            ("中华人民共和国", facts(false, false)),
        ];
        assert_eq!(
            comparable_indices(&cands, true),
            vec![0, 1, 2],
            "实验模式不得再按可信词典/整键/生僻字截断"
        );
    }

    #[test]
    fn real_model_trusted_zai_declines() {
        // 真实资产缺失时 SKIP；不把 CI 变成必须下载 4.5MB。
        let Some(path) = four_m_asset() else {
            eprintln!("SKIP: set AURI_4M_MODEL or install /usr/share/auritype/models/auri-rerank-4m.safetensors");
            return;
        };
        let mut provider = FourMProvider::load(&path, "auri-rerank-4m").expect("load 4M");
        let texts = ["载", "在", "再", "𠕅"];
        let cands: Vec<(&str, NeuralCandidateFacts)> =
            texts.iter().map(|t| (*t, facts(true, true))).collect();
        assert!(
            provider.rerank("", &cands, 16, false).is_empty(),
            "可信词典整键命中时 4M 必须让位"
        );
    }

    #[test]
    fn real_model_table_surface_gaps_match_deadband_calibration() {
        // Pins the gaps behind c-abi `TABLE_SURFACE_DEADBAND = 1.0`.
        const DEADBAND: f32 = 1.0;
        let Some(path) = four_m_asset() else {
            eprintln!("SKIP: set AURI_4M_MODEL or install /usr/share/auritype/models/auri-rerank-4m.safetensors");
            return;
        };
        let mut provider = FourMProvider::load(&path, "auri-rerank-4m").expect("load 4M");
        assert!(provider.knows_all("很好") && provider.knows_all("人民"));
        let weather = provider.log_probabilities("今天天气", &["很坏", "很好"]);
        assert!(
            weather[1] - weather[0] > DEADBAND,
            "clear swap 很坏→很好 delta {} <= {DEADBAND}",
            weather[1] - weather[0]
        );
        let people = provider.log_probabilities("中国", &["人名", "人民"]);
        assert!(
            people[1] - people[0] > DEADBAND,
            "clear swap 人名→人民 delta {} <= {DEADBAND}",
            people[1] - people[0]
        );
        let noise = provider.log_probabilities("他", &["说道", "说话"]);
        assert!(
            noise[1] - noise[0] <= DEADBAND,
            "noise 说道/说话 delta {} must stay inside {DEADBAND}",
            noise[1] - noise[0]
        );
    }

    #[test]
    fn load_cached_verified_enforces_digest_and_exposes_model_info() {
        let Some(path) = four_m_asset() else {
            eprintln!("SKIP: set AURI_4M_MODEL or install /usr/share/auritype/models/auri-rerank-4m.safetensors");
            return;
        };
        let bytes = std::fs::read(&path).expect("read 4M model");
        let digest = sha256_hex(&bytes);
        let provider = FourMProvider::load_cached_verified(&path, "auri-rerank-4m", Some(&digest))
            .expect("matching digest must load");
        assert_eq!(provider.model_sha256(), digest);
        assert_eq!(provider.model_info().format, "char-rerank-lm");
        assert_eq!(provider.model_info().schema_version, "2.1");
        assert!(!provider.model_info().model_version.is_empty());

        let err = FourMProvider::load_cached_verified(
            &path,
            "auri-rerank-4m",
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        )
        .err()
        .expect("mismatched digest must be rejected");
        assert!(
            err.contains("model hash mismatch"),
            "unexpected error: {err}"
        );
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}
