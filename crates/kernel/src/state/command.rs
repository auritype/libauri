use crate::protocol::epoch::ContinuationRequestId;
use crate::protocol::event::KeyEvent;
use crate::state::CompositionState;

/// Reducer effects. These are not CoreState writes.
///
/// Unlike `CompositionState`, `Command` is a side-effect intent. Scheduler
/// interprets it into presentation, host mutation, or `handled = false`.
///
/// - no IO, no async
/// - each reduce emits at most 4 commands
/// - `ForwardKey` maps to `handled = false`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// 提交文本给应用（上屏）
    Commit(String),

    /// 透传按键给应用（不拦截）
    ///
    /// 携带协议 `KeyEvent`（key_char/keyval/modifiers），供 Scheduler 合并标点等。
    ForwardKey(KeyEvent),

    /// 清除 UI（隐藏候选框 + 清空 preedit 显示）
    ClearUI,

    /// Notify UI of InputMode (true = Direct / 「英」).
    SetInputMode { is_direct: bool },

    /// 触发 AI 续写（标点断句后）
    ///
    /// 携带当前上下文文本（光标前文），供 Scheduler 发起异步续写请求。
    TriggerAiContinuation { context: String },

    /// 提交“续写待确认组合”。
    ///
    /// 专用来源：只上屏一次、清 hold/宿主 preedit、不学习、不再触发续写。
    /// 通用 `Commit` 的后置逻辑不得套用到此 effect。
    CommitContinuation {
        text: String,
        request_id: ContinuationRequestId,
    },

    /// 清除 Ghost Text（用户继续打字 / Esc）
    ClearGhost,

    /// 兼容事件：用户通过逐字选择组合出的词语
    ///
    /// 携带原始拼音串和最终选定的文本。Scheduler 不再据此写用户词典；
    /// 造词记录走 P3b 输入历史。保留变体以兼容 reducer/ABI 语义。
    LearnWord { pinyin: String, text: String },

    /// 进入逐字选择模式：拼音无短语匹配，需按音节逐个选字
    ///
    /// 携带原始拼音串，Scheduler 负责音节拆分和首音节候选查询。
    EnterPerCharSelecting { pinyin: String },

    /// 逐字选择下一音节：当前字已选定，需要查询下一个音节的候选
    ///
    /// 携带已累计字符和剩余音节，Scheduler 查询下一音节候选并更新 state。
    NextPerChar {
        accumulated: Vec<String>,
        remaining: Vec<String>,
    },

    /// Frame-unrepresentable host document mutation (H). Serialled, post-return.
    DeleteSurrounding { before: u32, after: u32 },
    /// Frame-unrepresentable host selection mutation (H).
    SetSelection { start: u32, end: u32 },
    /// Frame-unrepresentable composing-region mutation (H).
    SetComposingRegion { start: u32, end: u32 },
}

/// Reducer 的完整输出
///
/// `state` 是新的组合状态（结构共享），`commands` 是本次事件产生的副作用指令列表。
/// 调用顺序保证：先应用 state，再按序执行 commands。
#[derive(Debug, Clone)]
pub struct ReduceOutput {
    /// 新组合状态（Arc 共享，O(1) clone）
    pub state: CompositionState,
    /// 副作用指令（最多 4 条）
    pub commands: Vec<Command>,
}

impl ReduceOutput {
    /// 创建无指令的纯状态输出
    pub fn state_only(state: CompositionState) -> Self {
        Self {
            state,
            commands: Vec::new(),
        }
    }

    /// 创建带单条指令的输出
    pub fn with_command(state: CompositionState, cmd: Command) -> Self {
        Self {
            state,
            commands: vec![cmd],
        }
    }

    /// PassedThrough is a strict CoreState no-op (INV-03 / core-runtime).
    /// ForwardKey remains an Effect, not a state write.
    pub fn pass_through(state: &CompositionState) -> Self {
        Self::state_only(state.clone())
    }

    pub fn pass_through_key(state: &CompositionState, event: KeyEvent) -> Self {
        Self::with_command(state.clone(), Command::ForwardKey(event))
    }
}

impl Command {
    /// H callbacks only. Frame-contained Commit is not a host serial.
    pub fn is_host_mutation(&self) -> bool {
        matches!(
            self,
            Self::DeleteSurrounding { .. }
                | Self::SetSelection { .. }
                | Self::SetComposingRegion { .. }
        )
    }
}
