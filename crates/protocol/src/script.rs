//! ScriptMapper —— 简繁转换（§2.3 / §4.3-9 OutputPolicy；L1P Presentation）
//!
//! `OutputPolicy` 变更 = 纯 re-render（不修改 CompositionState）。本模块经
//! **ferrous-opencc**（Apache-2.0）内嵌 OpenCC `s2t` 词典做词组级简→繁，供
//! C-ABI 边界在物化候选 / preedit / 提交文本时应用（`FrameArena`）。
//!
//! 方向约定：输入为简体文本，`OutputScript::Traditional` 时转换为繁体；
//! `Simplified` 为恒等（默认）。加载失败时 Traditional 退回恒等（fail-open）。
//!
//! 第三方：见 `third_party/ferrous-opencc/{LICENSE,NOTICE}`（发行包须随附）。

use std::borrow::Cow;
use std::sync::OnceLock;

use ferrous_opencc::config::BuiltinConfig;
use ferrous_opencc::OpenCC;

use crate::config::OutputScript;

fn s2t_converter() -> Option<&'static OpenCC> {
    static S2T: OnceLock<Option<OpenCC>> = OnceLock::new();
    S2T.get_or_init(|| match OpenCC::from_config(BuiltinConfig::S2t) {
        Ok(cc) => Some(cc),
        Err(err) => {
            eprintln!(
                "auri-protocol: OpenCC S2t unavailable ({err}); Traditional output is identity"
            );
            None
        }
    })
    .as_ref()
}

fn to_traditional(text: &str) -> String {
    match s2t_converter() {
        Some(cc) => cc.convert(text),
        None => text.to_string(),
    }
}

/// 按输出脚本转换文本（Simplified = 恒等；Traditional = OpenCC S2t）
pub fn convert_script(text: &str, script: OutputScript) -> String {
    apply_output_script(text, script).into_owned()
}

/// 把简体原文上的字节区间映射到 [`apply_output_script`] 之后的字符串。
///
/// 简体是恒等。繁体下 OpenCC 可做短语替换并改变长度：对前缀
/// `src[..start]` / `src[..end]` 分别转换，映射边界取结果 UTF-8 长度。
pub fn map_span_bytes(src: &str, script: OutputScript, start: usize, end: usize) -> (usize, usize) {
    let n = src.len();
    let start = start.min(n);
    let end = end.min(n);
    if start > end {
        return (0, 0);
    }
    if script == OutputScript::Simplified {
        return (start, end);
    }
    let start_d = if start == 0 {
        0
    } else {
        let prefix = floor_char_boundary(src, start);
        to_traditional(&src[..prefix]).len()
    };
    let end_d = if end == 0 {
        0
    } else if end >= n {
        to_traditional(src).len()
    } else {
        let prefix = floor_char_boundary(src, end);
        to_traditional(&src[..prefix]).len()
    };
    if start_d <= end_d {
        (start_d, end_d)
    } else {
        (end_d, start_d)
    }
}

fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    if s.is_char_boundary(index) {
        return index;
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Presentation-time script projection. Simplified borrows; Traditional owns.
pub fn apply_output_script<'a>(text: &'a str, script: OutputScript) -> Cow<'a, str> {
    match script {
        OutputScript::Simplified => Cow::Borrowed(text),
        OutputScript::Traditional => Cow::Owned(to_traditional(text)),
    }
}

/// ScriptMapper 门面（持有输出脚本；非热点路径，逐调用转换）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScriptMapper {
    script: OutputScript,
}

impl ScriptMapper {
    pub fn new(script: OutputScript) -> Self {
        Self { script }
    }

    /// 转换文本（Simplified 恒等 / Traditional OpenCC S2t）
    pub fn convert(&self, text: &str) -> String {
        convert_script(text, self.script)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simplified_identity() {
        assert_eq!(
            convert_script("中国 你好", OutputScript::Simplified),
            "中国 你好"
        );
    }

    #[test]
    fn traditional_converts_common() {
        assert_eq!(convert_script("中国", OutputScript::Traditional), "中國");
        assert_eq!(
            convert_script("开门见山", OutputScript::Traditional),
            "開門見山"
        );
        assert_eq!(convert_script("学习", OutputScript::Traditional), "學習");
        assert_eq!(convert_script("随时", OutputScript::Traditional), "隨時");
    }

    #[test]
    fn traditional_converts_inline_fuzzy_reading() {
        assert_eq!(
            convert_script("随(suí)时", OutputScript::Traditional),
            "隨(suí)時"
        );
    }

    #[test]
    fn ascii_and_punctuation_preserved() {
        assert_eq!(
            convert_script("abc 中文，123", OutputScript::Traditional),
            "abc 中文，123"
        );
    }

    #[test]
    fn mapper_facade() {
        let m = ScriptMapper::new(OutputScript::Traditional);
        assert_eq!(m.convert("运动"), "運動");
        let s = ScriptMapper::new(OutputScript::Simplified);
        assert_eq!(s.convert("运动"), "运动");
    }

    #[test]
    fn map_span_bytes_follows_traditional_chars() {
        let src = "中国你好";
        let dst = apply_output_script(src, OutputScript::Traditional);
        assert_eq!(dst, "中國你好");
        let (start, end) = map_span_bytes(src, OutputScript::Traditional, 0, "中国".len());
        assert_eq!(start, 0);
        assert_eq!(&dst[start..end], "中國");
        assert_eq!(
            map_span_bytes(src, OutputScript::Simplified, 0, "中国".len()),
            (0, "中国".len())
        );
    }

    #[test]
    fn apply_output_script_borrows_simplified() {
        let src = "中国";
        match apply_output_script(src, OutputScript::Simplified) {
            Cow::Borrowed(b) => assert_eq!(b, src),
            Cow::Owned(_) => panic!("Simplified must not allocate"),
        }
        assert_eq!(
            apply_output_script(src, OutputScript::Traditional).as_ref(),
            "中國"
        );
    }
}
