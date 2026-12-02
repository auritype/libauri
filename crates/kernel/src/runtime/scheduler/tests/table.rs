//! P6 table-rule tests: overflow, selection keys, digits, switches.

use super::*;
use crate::protocol::stage::{DecodeRequest, DecodeService};
use crate::protocol::table::TableProfile;

struct MockTableDecode;

impl DecodeService for MockTableDecode {
    fn load_dict(&self, _path: &str) -> Result<(), String> {
        Ok(())
    }
    fn load_lexicons(&self, _root: &str) -> Result<(), String> {
        Ok(())
    }
    fn entry_count(&self) -> usize {
        8
    }
    fn decode(
        &self,
        req: &DecodeRequest,
        _cfg: &CoreConfig,
        _context: &[String],
    ) -> Vec<Candidate> {
        let code = req.preedit.to_ascii_lowercase();
        let texts: &[&str] = match code.as_str() {
            "a" => &["工", "戈"],
            "aa" => &["式", "戒"],
            "aaa" => &["工"],
            "aaaa" => &["工", "劳斯莱斯", "花花草草"],
            "abcd" => &["㐂"],
            "b" => &["子"],
            "tr" => &["发", "發"],
            "az" => &["甲"],
            "azzz" => &["X"],
            _ => &[],
        };
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                Candidate::new(*text, 100.0 - i as f32, CandidateSource::Viterbi, 0)
                    .with_consumed_end(code.len())
                    .with_word_count(1)
                    .with_multi_char_word(text.chars().count() > 1)
            })
            .collect()
    }
    fn apply_config(&self, _cfg: &CoreConfig) {}
    fn set_user_dict_path(&self, _dir: &str) {}
    fn flush_user_dict(&self) -> Result<(), String> {
        Ok(())
    }
    fn user_words_exact(&self, key: &str) -> Vec<(String, u32)> {
        if key == "aa" {
            vec![("用户".into(), 80)]
        } else {
            Vec::new()
        }
    }
}

fn table_scheduler(profile: TableProfile) -> (Scheduler, Arc<StateStore>, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let store = Arc::new(StateStore::new());
    let (ai_tx, ai_rx) = std::sync::mpsc::channel();
    *rec._ai_rx.lock().unwrap() = Some(ai_rx);
    let scheduler = Scheduler::new(
        store.clone(),
        Arc::new(MockTableDecode),
        CompositionPipeline::Table(profile),
        Arc::new(MockPresent { rec: rec.clone() }),
        Arc::new(MockInput),
        Arc::new(MockCapability),
        ai_tx,
    );
    (scheduler, store, rec)
}

fn type_keys(sched: &Scheduler, chars: &str) {
    for ch in chars.chars() {
        assert!(sched.process_protocol_key(mk_key(ch, ch as u32)));
    }
}

#[test]
fn user_word_sits_ahead_of_lexicon_exact() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "aa");
    let texts: Vec<_> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    assert_eq!(texts.first().map(String::as_str), Some("用户"));
    assert!(texts.iter().any(|text| text == "式"));
    assert!(
        texts.iter().position(|text| text == "用户") < texts.iter().position(|text| text == "式")
    );
}

#[test]
fn unique_four_code_auto_commits_and_clears() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "abcd");
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["㐂"]);
    assert!(store.get().preedit.is_empty());
    assert!(store.get().candidates().is_empty());
}

#[test]
fn auto_commit_switch_off_keeps_four_code() {
    let mut profile = TableProfile::default();
    profile.auto_commit_unique = false;
    let (sched, store, rec) = table_scheduler(profile);
    type_keys(&sched, "abcd");
    assert_eq!(store.get().preedit_str(), "abcd");
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn overflow_commits_top_and_starts_new_code() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "aaaa");
    assert_eq!(store.get().preedit_str(), "aaaa");
    assert!(sched.process_protocol_key(mk_key('a', 0x0061)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["工"]);
    assert_eq!(store.get().preedit_str(), "a");
}

#[test]
fn overflow_switch_off_ignores_fifth_key() {
    let mut profile = TableProfile::default();
    profile.top_commit_on_overflow = false;
    let (sched, store, rec) = table_scheduler(profile);
    type_keys(&sched, "aaaa");
    assert!(sched.process_protocol_key(mk_key('a', 0x0061)));
    assert_eq!(store.get().preedit_str(), "aaaa");
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn semicolon_selects_second_and_appends_it() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["戈;"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn semicolon_context_records_surface_not_suffix() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    assert_eq!(store.get().context.as_ref(), &["戈".to_string()]);
    type_keys(&sched, "a");
    assert_eq!(
        store.get().context.last().map(String::as_str),
        Some("戈"),
        "next code must still see the selected surface, not 戈;"
    );
}

#[test]
fn digit_six_context_records_surface_not_digit() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(store.get().context.as_ref(), &["工".to_string()]);
}

#[test]
fn unique_four_code_writes_context_for_next_code() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "abcd");
    assert_eq!(store.get().context.as_ref(), &["㐂".to_string()]);
}

#[test]
fn overflow_same_key_carries_surface_into_new_code() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "aaaa");
    assert!(sched.process_protocol_key(mk_key('a', 0x0061)));
    assert_eq!(store.get().preedit_str(), "a");
    assert_eq!(
        store.get().context.last().map(String::as_str),
        Some("工"),
        "overflow surface must be visible to the same-key new code"
    );
}

#[test]
fn space_and_digit_keep_a_single_context_entry() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(store.get().context.as_ref(), &["工".to_string()]);

    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert_eq!(store.get().context.as_ref(), &["戈".to_string()]);
}

#[test]
fn idle_z_repeat_appends_surface_to_context() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    assert_eq!(store.get().context.as_ref(), &["戈".to_string()]);
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(
        store.get().context.as_ref(),
        &["戈".to_string(), "戈".to_string()],
        "repeat records the surface again and never writes z"
    );
}

struct FakeTableScorer {
    scores: std::sync::Mutex<std::collections::HashMap<String, f32>>,
    deadband: f32,
}

impl FakeTableScorer {
    fn new(pairs: &[(&str, f32)], deadband: f32) -> Self {
        let scores = pairs
            .iter()
            .map(|(text, score)| ((*text).to_string(), *score))
            .collect();
        Self {
            scores: std::sync::Mutex::new(scores),
            deadband,
        }
    }
}

impl crate::protocol::stage::TableSurfaceScorer for FakeTableScorer {
    fn knows_all(&self, _text: &str) -> bool {
        true
    }
    fn planned_positions(&self, _context: &str, texts: &[&str]) -> usize {
        texts.len()
    }
    fn estimate_us(&self, _context: &str, _texts: &[&str]) -> u64 {
        1
    }
    fn log_probabilities(&self, _context: &str, texts: &[&str]) -> Vec<f32> {
        let scores = self.scores.lock().unwrap();
        texts
            .iter()
            .map(|text| scores.get(*text).copied().unwrap_or(0.0))
            .collect()
    }
    fn score_deadband(&self) -> f32 {
        self.deadband
    }
}

#[test]
fn surface_scorer_swaps_exact_multi_char_after_context() {
    let (mut sched, store, _rec) = table_scheduler(TableProfile::default());
    sched.set_table_surface_scorer(Arc::new(FakeTableScorer::new(
        &[("劳斯莱斯", 1.0), ("花花草草", 2.0)],
        0.05,
    )));
    // Seed context via semicolon select, then type a four-code with two phrases.
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    type_keys(&sched, "aaaa");
    let texts: Vec<_> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    let first_phrase = texts
        .iter()
        .position(|t| t == "花花草草")
        .expect("preferred phrase");
    let second_phrase = texts
        .iter()
        .position(|t| t == "劳斯莱斯")
        .expect("other phrase");
    assert!(
        first_phrase < second_phrase,
        "scorer should promote 花花草草 ahead of 劳斯莱斯: {texts:?}"
    );
}

#[test]
fn surface_scorer_idle_without_context() {
    let (mut sched, store, _rec) = table_scheduler(TableProfile::default());
    sched.set_table_surface_scorer(Arc::new(FakeTableScorer::new(
        &[("劳斯莱斯", 1.0), ("花花草草", 2.0)],
        0.05,
    )));
    type_keys(&sched, "aaaa");
    let texts: Vec<_> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    let first = texts.iter().position(|t| t == "工").unwrap();
    let second = texts.iter().position(|t| t == "劳斯莱斯").unwrap();
    let third = texts.iter().position(|t| t == "花花草草").unwrap();
    assert!(first < second && second < third, "{texts:?}");
}

#[test]
fn apostrophe_selects_third_and_appends_it() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "aaaa");
    assert!(sched.process_protocol_key(mk_key('\'', 0x0027)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["花花草草'"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn selection_keys_can_be_disabled() {
    let mut profile = TableProfile::default();
    profile.select_keys_enabled = false;
    let (sched, store, rec) = table_scheduler(profile);
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["工;"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn digit_six_commits_top_and_appends_digit() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["工6"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn passthrough_z_is_not_handled_but_composing_z_is_consumed() {
    let mut profile = TableProfile::default();
    profile.z_behavior = crate::protocol::config::ZBehavior::Passthrough;
    let (sched, store, _rec) = table_scheduler(profile);
    assert!(!sched.process_protocol_key(mk_key('z', 0x007a)));
    assert!(store.get().preedit.is_empty());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(store.get().preedit_str(), "a");
}

#[test]
fn digit_one_to_five_selects_candidate() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["戈"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn space_commits_highlighted_table_candidate() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["工"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn caps_drops_code_buffer_without_commit() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "aa");
    assert!(!sched.process_protocol_key(mk_key('\0', 0xffe5)));
    assert!(store.get().preedit.is_empty());
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn focus_out_drops_code_buffer() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "aa");
    sched.focus_out();
    assert!(store.get().preedit.is_empty());
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn semantic_insert_text_obeys_table_filter() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    assert!(sched.on_semantic_event(
        SemanticInputEvent::InsertText {
            text: "A1z".to_string()
        },
        TraceId::new()
    ));
    assert_eq!(store.get().preedit_str(), "a");
    assert_eq!(
        store.get().preedit_layout,
        crate::state::composition::PreeditLayout::Raw
    );
}

#[test]
fn config_writes_auto_commit_switch_into_live_profile() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    let mut cfg = CoreConfig::default();
    cfg.wubi.auto_commit_unique = false;
    let _ = sched.set_config(cfg);
    type_keys(&sched, "abcd");
    assert_eq!(store.get().preedit_str(), "abcd");
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn config_writes_select_switch_into_live_profile() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    let mut cfg = CoreConfig::default();
    cfg.wubi.select_keys_enabled = false;
    let _ = sched.set_config(cfg);
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["工;"]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn config_variant_switch_updates_scheme() {
    let (sched, _store, _rec) = table_scheduler(TableProfile::default());
    let mut cfg = CoreConfig::default();
    cfg.wubi.variant = crate::protocol::mode::TableId::Wubi98;
    let _ = sched.set_config(cfg);
    assert_eq!(
        sched.config.read().unwrap().wubi.variant,
        crate::protocol::mode::TableId::Wubi98
    );
    assert!(sched.is_table());
}

#[test]
fn traditional_output_collapses_duplicate_projected_rows() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    let mut cfg = CoreConfig::default();
    cfg.output.output_script = crate::protocol::config::OutputScript::Traditional;
    let _ = sched.set_config(cfg);
    type_keys(&sched, "tr");
    assert_eq!(store.get().candidates().len(), 1);
    assert_eq!(store.get().candidates()[0].text, "發");
    assert_eq!(sched.active_candidate_total(), 1);
}

#[test]
fn idle_z_repeats_last_candidate_base() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key(';', 0x003b)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["戈;"]);
    assert!(store.get().preedit.is_empty());

    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        &["戈;", "戈"],
        "repeat uses the candidate base, not the punctuation suffix"
    );
    assert!(store.get().preedit.is_empty());
}

#[test]
fn idle_z_without_history_is_consumed_silently() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert!(store.get().preedit.is_empty());
}

#[test]
fn raw_enter_does_not_overwrite_repeat_surface() {
    let (sched, _store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('\r', 0xff0d)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["a"]);
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        &["a"],
        "raw Enter is not a candidate and must not become repeat history"
    );
}

#[test]
fn repeat_preset_does_not_insert_z_into_code() {
    let mut profile = TableProfile::default();
    profile.z_behavior = crate::protocol::config::ZBehavior::Repeat;
    let (sched, store, _rec) = table_scheduler(profile);
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(store.get().preedit_str(), "a");
}

#[test]
fn commercial_z_after_code_writes_wildcard() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "a");
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(store.get().preedit_str(), "az");
    assert_eq!(
        store.get().preedit_layout,
        crate::state::composition::PreeditLayout::Raw
    );
}

#[test]
fn wildcard_preset_allows_leading_z() {
    let mut profile = TableProfile::default();
    profile.z_behavior = crate::protocol::config::ZBehavior::Wildcard;
    let (sched, store, _rec) = table_scheduler(profile);
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(store.get().preedit_str(), "z");
}

#[test]
fn passthrough_preset_keeps_idle_z_out_of_composition() {
    let mut profile = TableProfile::default();
    profile.z_behavior = crate::protocol::config::ZBehavior::Passthrough;
    let (sched, store, _rec) = table_scheduler(profile);
    assert!(!sched.process_protocol_key(mk_key('z', 0x007a)));
    assert!(store.get().preedit.is_empty());
}

#[test]
fn wildcard_disables_unique_auto_commit() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "azzz");
    assert_eq!(store.get().preedit_str(), "azzz");
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn wildcard_disables_overflow_top_commit() {
    let (sched, store, rec) = table_scheduler(TableProfile::default());
    type_keys(&sched, "azzz");
    assert!(sched.process_protocol_key(mk_key('a', 0x0061)));
    assert_eq!(store.get().preedit_str(), "azzz");
    assert!(rec.committed.lock().unwrap().is_empty());
}

#[test]
fn config_updates_live_z_behavior() {
    let (sched, store, _rec) = table_scheduler(TableProfile::default());
    let mut cfg = CoreConfig::default();
    cfg.wubi.z_behavior = crate::protocol::config::ZBehavior::Passthrough;
    let _ = sched.set_config(cfg);
    assert!(!sched.process_protocol_key(mk_key('z', 0x007a)));
    assert!(store.get().preedit.is_empty());

    let mut cfg = CoreConfig::default();
    cfg.wubi.z_behavior = crate::protocol::config::ZBehavior::Wildcard;
    let _ = sched.set_config(cfg);
    assert!(sched.process_protocol_key(mk_key('z', 0x007a)));
    assert_eq!(store.get().preedit_str(), "z");
}

#[test]
fn wildcard_space_commit_is_not_learned() {
    let (mut sched, store, rec) = table_scheduler(TableProfile::default());
    let history = MockInputHistory::new();
    sched.bind_input_history(history.clone());
    type_keys(&sched, "az");
    assert!(sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(rec.committed.lock().unwrap().as_slice(), &["甲"]);
    assert!(store.get().preedit.is_empty());
    assert!(
        history.recorded.lock().unwrap().is_empty(),
        "wildcard pattern must not become a learning key"
    );
}
