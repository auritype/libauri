//! InputService 契约适配（G0-Rev1 §4.7 依赖倒置；Phase C 2026-08-18）
//!
//! `ModeController` 为 `&mut self` FSM（Scheduler 侧 `Mutex<ModeController>`）；
//! 本适配器以 `Mutex` 包装并提供 `Arc<dyn InputService>`。`segment` 经
//! `build_segmented_graph`（Stage A）产出协议 `SegmentedPinyin`，供
//! `DecodeService::decode`（auri-decoder）消费——保住 L2 平级不互依。

use std::sync::Mutex;

use kernel::protocol::mode::{InputMode, InputScheme, InputState, ShuangpinScheme};
use kernel::protocol::stage::{InputService, SegmentedPinyin};

use crate::mode_controller::ModeController;
use crate::segment::build_segmented_graph_with;

/// InputService 契约适配（Mutex 内包装 ModeController）
pub struct InputServiceAdapter(pub Mutex<ModeController>);

impl InputServiceAdapter {
    pub fn new() -> Self {
        Self(Mutex::new(ModeController::new()))
    }
}

impl Default for InputServiceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputService for InputServiceAdapter {
    fn toggle(&self) -> InputMode {
        self.0.lock().unwrap().toggle()
    }

    fn set_mode(&self, mode: InputMode) -> InputMode {
        self.0.lock().unwrap().set_mode(mode)
    }

    fn set_scheme(&self, scheme: InputScheme) -> InputScheme {
        self.0.lock().unwrap().set_scheme(scheme)
    }

    fn set_shuangpin_scheme(&self, scheme: ShuangpinScheme) {
        self.0.lock().unwrap().set_shuangpin_scheme(scheme);
    }

    fn shuangpin_scheme(&self) -> ShuangpinScheme {
        self.0.lock().unwrap().shuangpin_scheme()
    }

    fn input_state(&self) -> InputState {
        self.0.lock().unwrap().input_state()
    }

    fn scheme(&self) -> InputScheme {
        self.0.lock().unwrap().scheme()
    }

    fn segment(&self, preedit: &str) -> SegmentedPinyin {
        let (scheme, layout) = {
            let inner = self.0.lock().unwrap();
            (inner.scheme(), inner.shuangpin_scheme())
        };
        let g = build_segmented_graph_with(preedit, scheme, layout);
        SegmentedPinyin {
            preedit: preedit.to_string(),
            quanpin: g.quanpin,
            jianpin: g.jianpin,
        }
    }
}

#[cfg(test)]
mod tests {
    use kernel::protocol::mode::{InputScheme, ShuangpinScheme};
    use kernel::protocol::stage::InputService;

    use super::*;

    #[test]
    fn display_preedit_shows_quanpin_unless_show_raw() {
        let svc = InputServiceAdapter::new();
        svc.set_scheme(InputScheme::Shuangpin);
        svc.set_shuangpin_scheme(ShuangpinScheme::Mspy);
        assert_eq!(svc.display_preedit("nihk", false), "nihao");
        assert_eq!(svc.display_preedit("nihk", true), "nihk");
        svc.set_scheme(InputScheme::FullPinyin);
        assert_eq!(svc.display_preedit("nihao", false), "nihao");
    }
}
