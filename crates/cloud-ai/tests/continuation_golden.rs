//! 续写 golden set（opt-in，真实网络）。
//!
//! 运行：
//! ```text
//! AURI_TEST_REAL_API=1 cargo test -p auri-cloud-ai --test continuation_golden -- --nocapture
//! ```
//!
//! 只断言行为（该不该续写、英文空格是否保留），不断言具体文案；
//! 避免模型采样导致测试不稳定。凭据只从 Secret Service 读取，不打印正文。

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use auri_cloud_ai::{
    AiContinuationClient, ContinuationEvent, CredentialProvider, SecretServiceCredentialStore,
};
use auri_config::{AiContinuationConfig, LlmConfig};

struct Case {
    name: &'static str,
    preceding: &'static str,
    following: &'static str,
    want_text: bool,
}

#[test]
fn continuation_golden_set() {
    if std::env::var("AURI_TEST_REAL_API").as_deref() != Ok("1") {
        eprintln!("SKIP: set AURI_TEST_REAL_API=1 and configure DeepSeek in Secret Service");
        return;
    }
    let credentials = Arc::new(SecretServiceCredentialStore);
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(credentials.get("deepseek")) {
        Ok(Some(_)) => {}
        Ok(None) => panic!("DeepSeek credential is not configured in Secret Service"),
        Err(_) => panic!("DeepSeek credential could not be read from Secret Service"),
    }

    let mut cfg = LlmConfig::deepseek();
    cfg.enabled = true;

    let cases = [
        Case {
            name: "计划冒号后",
            preceding: "项目计划如下：",
            following: "",
            want_text: true,
        },
        Case {
            name: "未完成列表",
            preceding: "会议纪要：第一，确认预算；第二，",
            following: "",
            want_text: true,
        },
        Case {
            name: "完整陈述后的下一句",
            preceding: "该方案的优点是效率较高。",
            following: "",
            want_text: true,
        },
        Case {
            name: "通用请求",
            preceding: "我想请你帮忙",
            following: "",
            want_text: true,
        },
        Case {
            name: "完整问候",
            preceding: "你好",
            following: "",
            want_text: false,
        },
        Case {
            name: "孤立问句不代答",
            preceding: "为什么天空是蓝色的",
            following: "",
            want_text: false,
        },
        Case {
            name: "英文词间空格",
            preceding: "The quick brown fox",
            following: "",
            want_text: true,
        },
        Case {
            name: "后文兼容",
            preceding: "该方案的主要缺点是",
            following: "，但可以通过分阶段实施降低风险。",
            want_text: true,
        },
    ];

    let mut failures = Vec::new();
    for case in cases {
        let client = AiContinuationClient::new_with_credentials(
            cfg.clone(),
            AiContinuationConfig::default(),
            credentials.clone(),
        );
        let cancel = AtomicBool::new(false);
        let latest = Mutex::new(String::new());
        rt.block_on(client.predict_stream(
            case.preceding,
            case.following,
            &|event| {
                if let ContinuationEvent::Token { text, .. } = event {
                    *latest.lock().unwrap() = text;
                }
            },
            &cancel,
        ));
        let got = latest.lock().unwrap().clone();
        eprintln!("{}: {:?} -> {:?}", case.name, case.preceding, got);
        if case.want_text && got.trim().is_empty() {
            failures.push(format!("{}: expected text, got empty", case.name));
        }
        if !case.want_text && !got.trim().is_empty() {
            failures.push(format!("{}: expected empty, got {got:?}", case.name));
        }
        if case.name == "英文词间空格" && !got.is_empty() && !got.starts_with(' ') {
            failures.push(format!(
                "{}: English continuation lacks leading space: {got:?}",
                case.name
            ));
        }
    }
    assert!(failures.is_empty(), "golden failures: {failures:#?}");
}
