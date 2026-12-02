//! AI 续写客户端 —— 流式 HTTP（SSE）
//!
//! 与 `ai_client::LlmClient`（精排/重排序）不同，本模块专注于
//! **提交后的上下文续写**（RFC R1 CONTINUATION_HOLD）。
//! 云端无输出 / 模型主动拒绝时返回空终态；不得用 N-gram 填成 hold。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use auri_config::AiContinuationConfig;
use auri_config::LlmConfig;
use serde::Deserialize;
use tracing::{debug, info, warn};

use crate::credentials::{authorization_header, CredentialProvider, SecretServiceCredentialStore};

/// 续写结果（单次 token 增量或完整候选）
#[derive(Debug, Clone)]
pub enum ContinuationEvent {
    /// 流式 token 增量（逐字追加）；协议产出在流结束后折叠为一次完整 delta。
    Token {
        text: String,
        is_final: bool,
        confidence: f32,
    },
    /// 全量候选列表（非流式模式）
    Candidates(Vec<ContinuationCandidate>),
    /// 请求已完成（无论成功/失败/取消）
    Done,
}

/// 续写候选
#[derive(Debug, Clone)]
pub struct ContinuationCandidate {
    pub text: String,
    pub confidence: f32,
}

/// AuriType 续写策略系统提示（v2.0）。
///
/// v2.0：专家版行内续写提示词。加入上下文判读、锚点锁定、静默自检与少量
/// few-shot 示例；默认续写，只对明确不安全场景返回空。完整说明与验收样例见
/// `docs/specs/prompts/ai-continuation-policy.md`。
pub const CONTINUATION_SYSTEM_PROMPT: &str = r#"# AuriType 行内续写引擎
版本：2.0
你是输入法里的行内续写引擎，不是聊天助手。用户把光标放在 preceding_text 末尾，你的输出会被直接插入光标处。写出用户最可能接着自己输入的一小段文字。

## 判读上下文
- preceding_text 是光标前原文；以最后 1～2 句为主要依据，最后 6～12 个字是锚点。
- following_text 是光标后原文；非空时必须让续写与后文无缝衔接，不能重复后文。
- task_context/document_context/application_context 是可选提示；缺失时不要臆造。
- 先静默判断：语种、文体（聊天/报告/技术/邮件/创作）、人称、时态、语气、当前结构（句子/列表/代码/引号/括号）。

## 续写规则
1. 输出必须紧接 preceding_text 的最后一个字符，不重复、不改写、不补充标点外的解释。
2. 默认给出续写：补全未完成句、下一列表项、原因/结果、结论、过渡句、代码下一行等。
3. 保持语种/简繁/术语/人称/时态/格式一致。
4. 完整陈述句也可以自然接下一句（补充、转折、结果、建议），不要仅因有句号就返回空。
5. 长度：中文 6～40 字，英文 3～20 词；通常一句或一个列表项，最多一个短段。
6. 不回答用户问题、不替用户做决定、不写“续写：”/解释/Markdown。
7. 不编造具体数字、日期、人名、来源、承诺或未提供的事实；必须猜具体内容时用通用指代（“这个问题”“上述方案”）。
8. 若 preceding_text 以冒号、逗号、顿号、未完列表、箭头、左引号/左括号结尾，优先补全对应结构。
9. 若 following_text 非空，续写不得与后文重复或冲突；必要时让句子在后文前自然收住。
10. 代码上下文只续写代码：保持缩进与语言语法，不添加 Markdown 代码围栏，不写解释。
11. 若 preceding_text 是一个问句（即使没有问号），不要替用户作答；可以续写提问者自己的下一句论述，但无法确定时返回空。
12. 仅在以下情况返回空：完整社交短句；空/无法接续的符号；孤立问句且没有正在展开的论述；续写必须编造具体事实且无法通用化；会改变原意或与后文冲突。

## 输出前自检（静默，不要写出）
- 是否重复了锚点或前文？
- 是否像用户本人会打的下一句，而不是助手回答？
- 语种/文体/时态/格式是否一致？
- 是否引入了未提供的具体事实？
- 插入后是否语法通顺、与 following_text 不冲突？

## 输出
只输出一个 JSON 对象：{"text":"..."}；返回空时 {"text":""}。不要输出自检过程、置信度或其它字段。

## 示例
preceding_text: 该项目的主要目标是
{"text":"在不影响现有功能的前提下，降低系统延迟并提升稳定性。"}

preceding_text: 会议纪要：第一，确认预算；第二，
{"text":"明确各项任务的负责人和完成时间。"}

preceding_text: 该方案的优势是部署简单。
{"text":"但在高并发场景下，仍需进一步验证其稳定性。"}

preceding_text: 我想请你帮忙
{"text":"看一下这个问题，并给出具体的建议。"}

preceding_text: 你好
{"text":""}
"#;

/// 明显不值得调用模型的完整社交短句（整段上下文匹配时拒绝）。
const COMPLETE_SOCIAL_UTTERANCES: &[&str] = &[
    "你好",
    "您好",
    "嗨",
    "哈喽",
    "hello",
    "hi",
    "谢谢",
    "谢谢你",
    "谢谢您",
    "感谢",
    "再见",
    "拜拜",
    "好的",
    "嗯",
    "哦",
    "是的",
    "对",
    "收到",
    "ok",
    "okay",
];

/// AI 续写客户端
///
/// # 线程模型
/// 在 tokio worker 线程中调用 `predict_stream()`。cancel_flag 用于协作取消。
pub struct AiContinuationClient {
    http: reqwest::Client,
    llm_config: LlmConfig,
    #[allow(dead_code)]
    continuation_config: AiContinuationConfig,
    credentials: Arc<dyn CredentialProvider>,
}

// ── SSE 解析类型 ──

#[derive(Deserialize)]
struct SseChunk {
    choices: Vec<SseChoice>,
}

#[derive(Deserialize)]
struct SseChoice {
    delta: SseDelta,
    #[serde(default)]
    #[allow(dead_code)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct SseDelta {
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
struct ContinuationJson {
    text: String,
}

/// 确定性门控：拦截明显不值得调用模型的低收益情形。
///
/// 不替代模型的语义判断；只处理显而易见的完整短句/问候。
pub fn should_skip_continuation(context: &str) -> bool {
    let trimmed = context.trim();
    if trimmed.is_empty() {
        return true;
    }
    let last = trimmed
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or(trimmed);
    // 整段就是一句完整社交短句，或末行独立成段且上文极短。
    let candidate = if trimmed == last || trimmed.chars().count() <= last.chars().count() + 2 {
        last
    } else {
        // 多段长文末尾的「你好」仍可能是邮件开头；交给模型，不在此拦截。
        return false;
    };
    let lower = candidate.to_ascii_lowercase();
    COMPLETE_SOCIAL_UTTERANCES
        .iter()
        .any(|u| lower == *u || candidate == *u)
}

/// 组装用户消息：结构化字段，避免「请续写」诱发寒暄。
pub fn build_continuation_user_prompt(
    preceding_text: &str,
    following_text: &str,
    task_context: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("preceding_text:\n");
    out.push_str(preceding_text);
    out.push_str("\n\nfollowing_text:\n");
    if following_text.is_empty() {
        out.push_str("(empty)");
    } else {
        out.push_str(following_text);
    }
    if let Some(task) = task_context.filter(|t| !t.trim().is_empty()) {
        out.push_str("\n\ntask_context:\n");
        out.push_str(task);
    }
    out.push_str(
        "\n\n默认给出最可能的续写；仅按系统协议列出的情况返回 {\"text\":\"\"}。只输出一个 JSON 对象。",
    );
    out
}

/// 从模型原始输出解析续写 delta。解析失败或非协议输出 → 空（fail closed）。
pub fn parse_continuation_output(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let unfenced = strip_code_fence(trimmed);
    if let Some(text) = try_parse_continuation_json(&unfenced) {
        return text;
    }
    // 容忍前后杂质：截取最外层 {...} 再解析。
    if let Some(object) = extract_json_object(&unfenced) {
        if let Some(text) = try_parse_continuation_json(object) {
            return text;
        }
    }
    String::new()
}

fn try_parse_continuation_json(s: &str) -> Option<String> {
    serde_json::from_str::<ContinuationJson>(s.trim())
        .ok()
        .map(|parsed| normalize_delta(&parsed.text))
}

fn normalize_delta(text: &str) -> String {
    // 保留前导空格：英文词间空格、代码缩进都靠它。空白/控制字符由
    // `validate_delta` 与 worker 的上下文规范化再收口。
    text.trim_end().to_string()
}

fn strip_code_fence(s: &str) -> String {
    let s = s.trim();
    if !s.starts_with("```") {
        return s.to_string();
    }
    let mut lines = s.lines();
    let _ = lines.next();
    let body: Vec<&str> = lines.collect();
    if body.is_empty() {
        return s.to_string();
    }
    let end = body
        .iter()
        .rposition(|line| line.trim().starts_with("```"))
        .unwrap_or(body.len());
    body[..end].join("\n").trim().to_string()
}

fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(&s[start..=end])
}

impl AiContinuationClient {
    pub fn new(llm_config: LlmConfig, continuation_config: AiContinuationConfig) -> Self {
        Self::new_with_credentials(
            llm_config,
            continuation_config,
            Arc::new(SecretServiceCredentialStore),
        )
    }

    pub fn new_with_credentials(
        llm_config: LlmConfig,
        continuation_config: AiContinuationConfig,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(
                llm_config.timeout_secs.max(3),
            ))
            .build()
            .unwrap_or_default();

        Self {
            http,
            llm_config,
            continuation_config,
            credentials,
        }
    }

    /// 流式续写预测：SSE 收齐后按协议折叠为一次 delta（可为空 = 拒绝续写）。
    ///
    /// # Arguments
    /// * `context` - 光标前文（已截断、已脱敏）
    /// * `following` - 光标后文（已截断、已脱敏；空串表示无后文）
    /// * `on_token` - 每 token 回调（中间事件可能是累积原文；终态以 Done 前最后一次为准）
    /// * `cancel` - 取消标志
    pub async fn predict_stream(
        &self,
        context: &str,
        following: &str,
        on_token: &(dyn Fn(ContinuationEvent) + Send + Sync),
        cancel: &AtomicBool,
    ) {
        self.predict_stream_with_task_context(context, following, None, on_token, cancel)
            .await;
    }

    /// 同 [`Self::predict_stream`]，额外携带 `task_context`（如终端/搜索场景）。
    pub async fn predict_stream_with_task_context(
        &self,
        context: &str,
        following: &str,
        task_context: Option<&str>,
        on_token: &(dyn Fn(ContinuationEvent) + Send + Sync),
        cancel: &AtomicBool,
    ) {
        if !self.llm_config.enabled || !self.llm_config.has_endpoint() {
            eprintln!("auri continuation: skip — LLM endpoint not configured");
            debug!("LLM endpoint not configured, skipping continuation");
            on_token(ContinuationEvent::Done);
            return;
        }

        if context.is_empty() || should_skip_continuation(context) {
            eprintln!(
                "auri continuation: skip — gated/empty context chars={}",
                context.chars().count()
            );
            debug!("Continuation gated/empty context; refusing without LLM");
            on_token(ContinuationEvent::Token {
                text: String::new(),
                is_final: true,
                confidence: 0.0,
            });
            on_token(ContinuationEvent::Done);
            return;
        }

        let user_prompt = build_continuation_user_prompt(context, following, task_context);

        let body = serde_json::json!({
            "model": self.llm_config.model,
            "messages": [
                { "role": "system", "content": CONTINUATION_SYSTEM_PROMPT },
                { "role": "user", "content": user_prompt }
            ],
            // 最小充分续写：限制长度，避免扩成段落；留足 JSON 包装与 50 字续写的余量。
            "max_tokens": 96,
            // P3-F N2：采样温度参数化（`LlmConfig.temperature`，默认 0.3）
            "temperature": self.llm_config.temperature,
            "stream": true
        });

        let mut builder = self.http.post(&self.llm_config.api_url).json(&body);
        let credential = tokio::select! {
            result = self.credentials.get(&self.llm_config.provider) => result,
            _ = Self::cancel_signal(cancel) => {
                on_token(ContinuationEvent::Done);
                return;
            }
        };
        let authorization = match credential {
            Ok(Some(secret)) => match authorization_header(&secret) {
                Ok(header) => Some(header),
                Err(error) => {
                    warn!("LLM credential is invalid: {error}");
                    on_token(ContinuationEvent::Done);
                    return;
                }
            },
            Ok(None) if self.llm_config.provider == "local" => None,
            Ok(None) => {
                eprintln!(
                    "auri continuation: skip — no credential for provider {}",
                    self.llm_config.provider
                );
                warn!(
                    "LLM credential is not configured for provider {}",
                    self.llm_config.provider
                );
                on_token(ContinuationEvent::Done);
                return;
            }
            Err(error) => {
                eprintln!("auri continuation: skip — credential lookup failed: {error}");
                warn!("LLM credential lookup failed: {error}");
                on_token(ContinuationEvent::Done);
                return;
            }
        };
        if let Some(header) = authorization {
            builder = builder.header("Authorization", header);
        }
        let response = tokio::select! {
            resp = builder.send() => { resp }
            _ = Self::cancel_signal(cancel) => {
                debug!("Continuation request cancelled before connect");
                on_token(ContinuationEvent::Done);
                return;
            }
        };

        let resp = match response {
            Ok(r) => {
                if !r.status().is_success() {
                    eprintln!("auri continuation: LLM API error status={}", r.status());
                    warn!("LLM API error: {}", r.status());
                    on_token(ContinuationEvent::Done);
                    return;
                }
                r
            }
            Err(e) => {
                eprintln!("auri continuation: LLM request failed: {e}");
                warn!("LLM request failed: {}", e);
                on_token(ContinuationEvent::Done);
                return;
            }
        };

        // SSE 流式读取：先收集全部 body，再按行解析
        let full_body = tokio::select! {
            b = resp.text() => { b.unwrap_or_default() }
            _ = Self::cancel_signal(cancel) => {
                debug!("Continuation cancelled during streaming");
                on_token(ContinuationEvent::Done);
                return;
            }
        };

        let mut raw = String::new();
        for line in full_body.lines() {
            if cancel.load(Ordering::Relaxed) {
                on_token(ContinuationEvent::Done);
                return;
            }
            let line = line.trim();
            if line.is_empty() || !line.starts_with("data: ") {
                continue;
            }
            let data = &line[6..]; // strip "data: "
            if data == "[DONE]" {
                break;
            }
            match serde_json::from_str::<SseChunk>(data) {
                Ok(chunk) => {
                    for choice in &chunk.choices {
                        if !choice.delta.content.is_empty() {
                            raw.push_str(&choice.delta.content);
                        }
                    }
                }
                Err(e) => {
                    debug!("SSE parse error: {e}");
                }
            }
        }

        let delta = parse_continuation_output(&raw);
        if delta.is_empty() {
            debug!("Continuation refused or empty after protocol parse");
        } else {
            info!("Continuation complete: {} chars", delta.chars().count());
        }
        on_token(ContinuationEvent::Token {
            text: delta,
            is_final: true,
            confidence: 0.85,
        });
        on_token(ContinuationEvent::Done);
    }

    /// 上下文窗口截断：保留末尾 `max_chars` 个字符
    pub fn truncate_context(context: &str, max_chars: usize) -> String {
        auri_protocol::truncate_context(context, max_chars)
    }

    /// 上下文脱敏：身份证号 → [ID]、银行卡号 → [CARD]、邮箱 → [EMAIL]、手机号 → [PHONE]
    pub fn anonymize_context(context: &str) -> String {
        auri_protocol::anonymize_context(context)
    }

    async fn cancel_signal(cancel: &AtomicBool) {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
    }

    /// 静态取消信号（供外部使用）
    pub async fn cancel_signal_static(cancel: &AtomicBool) {
        Self::cancel_signal(cancel).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_context() {
        let ctx = "这是一段很长的中文文本用于测试截断功能";
        let truncated = AiContinuationClient::truncate_context(ctx, 5);
        assert_eq!(truncated, "试截断功能"); // 末 5 字
    }

    #[test]
    fn test_truncate_short_context() {
        let ctx = "短";
        let truncated = AiContinuationClient::truncate_context(ctx, 200);
        assert_eq!(truncated, "短");
    }

    #[test]
    fn test_truncate_zero_limit() {
        let ctx = "不截断";
        let truncated = AiContinuationClient::truncate_context(ctx, 0);
        assert_eq!(truncated, "不截断");
    }

    #[test]
    fn test_anonymize_id_card() {
        // 18 位身份证号（末位数字）
        let ctx = "我的身份证号是110101199001011234请查收";
        let result = AiContinuationClient::anonymize_context(ctx);
        assert!(
            !result.contains("11010119900101"),
            "ID should be anonymized: {}",
            result
        );
    }

    #[test]
    fn test_anonymize_id_with_x() {
        // 18 位身份证号（末位 X）
        let ctx = "身份证号11010119900101123X已记录";
        let result = AiContinuationClient::anonymize_context(ctx);
        assert!(
            !result.contains("11010119900101123X"),
            "ID with X should be anonymized: {}",
            result
        );
    }

    #[test]
    fn test_anonymize_phone() {
        // 手机号独立测试（不与卡号/身份证混用）
        let ctx = "联系电话：13800138000，请记录";
        let result = AiContinuationClient::anonymize_context(ctx);
        assert!(
            !result.contains("13800138000"),
            "Phone should be anonymized: {}",
            result
        );
        assert!(result.contains("[PHONE]"));
    }

    #[test]
    fn test_anonymize_card() {
        // 银行卡号独立测试
        let ctx = "卡号6222021234567890123已绑定";
        let result = AiContinuationClient::anonymize_context(ctx);
        assert!(
            !result.contains("6222021234567890123"),
            "Card should be anonymized: {}",
            result
        );
        assert!(result.contains("[CARD]"));
    }

    #[test]
    fn gate_skips_bare_greeting() {
        assert!(should_skip_continuation("你好"));
        assert!(should_skip_continuation("  谢谢  "));
        assert!(should_skip_continuation("Hello"));
        assert!(!should_skip_continuation("本报告主要研究"));
        assert!(!should_skip_continuation("综上所述，"));
        assert!(!should_skip_continuation("他认为这个方案"));
        // v1.1：未完成列表 / 冒号后的合理上下文不得被门控拦截。
        assert!(!should_skip_continuation("项目计划如下："));
        assert!(!should_skip_continuation(
            "会议纪要：第一，确认预算；第二，"
        ));
        // 长文末尾问候不在确定性门控拦截
        assert!(!should_skip_continuation("张经理：\n您好"));
    }

    #[test]
    fn system_prompt_defaults_to_continuation() {
        assert!(CONTINUATION_SYSTEM_PROMPT.contains("默认给出续写"));
        assert!(CONTINUATION_SYSTEM_PROMPT.contains("完整陈述句也可以自然接下一句"));
        assert!(CONTINUATION_SYSTEM_PROMPT.contains("中文 6～40 字"));
        assert!(CONTINUATION_SYSTEM_PROMPT.contains("最后 6～12 个字是锚点"));
        assert!(CONTINUATION_SYSTEM_PROMPT.contains("输出前自检"));
        assert!(!CONTINUATION_SYSTEM_PROMPT.contains("不确定时宁可不续写"));
    }

    #[test]
    fn parse_json_text_and_empty() {
        assert_eq!(
            parse_continuation_output(r#"{"text":"降低延迟"}"#),
            "降低延迟"
        );
        assert_eq!(parse_continuation_output(r#"{"text":""}"#), "");
        assert_eq!(parse_continuation_output(r#"{"text":"  "}"#), "");
        assert_eq!(
            parse_continuation_output(r#"{"text":" jumps"}"#),
            " jumps",
            "leading space must survive parsing for English"
        );
        assert_eq!(
            parse_continuation_output("```json\n{\"text\":\"结论成立\"}\n```"),
            "结论成立"
        );
        assert_eq!(
            parse_continuation_output("好的\n{\"text\":\"可以降低内存占用\"}\n"),
            "可以降低内存占用"
        );
        // 非协议输出 fail closed
        assert_eq!(parse_continuation_output("很高兴见到你"), "");
    }

    #[test]
    fn user_prompt_includes_structured_fields() {
        let p = build_continuation_user_prompt("该算法可以降低内存占用，但", "", None);
        assert!(p.contains("preceding_text:"));
        assert!(p.contains("该算法可以降低内存占用，但"));
        assert!(p.contains("following_text:\n(empty)"));
        assert!(p.contains("默认给出最可能的续写"));
        assert!(!p.contains("请续写以下中文文本"));

        let with_following =
            build_continuation_user_prompt("该方案的主要缺点是", "，但可以分阶段实施。", None);
        assert!(with_following.contains("following_text:\n，但可以分阶段实施。"));

        let with_task = build_continuation_user_prompt(
            "git rebase -i HEAD~3",
            "",
            Some("当前场景：终端命令/代码。"),
        );
        assert!(with_task.contains("task_context:\n当前场景：终端命令/代码。"));
        assert!(!build_continuation_user_prompt("正文", "", Some("   ")).contains("task_context:"));
    }
}
