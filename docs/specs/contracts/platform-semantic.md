---
metadata-version: "1"
title: Universal Platform IME Semantic Contract
kind: contract
authority: normative
lifecycle: effective
scope:
  - platform
  - runtime
document-role: canonical-topic
status: normative
owner: platform
---

# 平台输入法通用语义规范合约（Canonical Universal Semantic Contract for Platform IMEs）

## 覆盖 IBus / Wayland text-input v3 / TSF / InputMethodKit / Android InputConnection / Fcitx5 等平台输入法


## 1. 状态与授权
  平台语义唯一权威来源，已冻结（FROZEN）。

## 2. 平台矩阵

| Semantic | Name | IBus | Fcitx5 | TSF | IMK | Android | Wayland |
| --- | --- | --- | --- | --- | --- | --- | --- |
| SEM-INPUT-01 | InputEvent | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-DISPO-01 | EventDisposition | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-COMP-01 | CompositionSession | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | VERIFIED |
| SEM-CARET-01 | Caret | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-COMMIT-01 | Commit | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-ACK-01 | MutationAck | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-FOCUS-01 | FocusTransition | CONDITIONAL | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | CONDITIONAL |
| SEM-MUT-01 | Mutation | CONDITIONAL | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | CONDITIONAL |
| SEM-SURR-01 | SurroundingText | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | VERIFIED |
| SEM-TXN-01 | Transaction | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-EPOCH-01 | Epoch | CONFIRMED | CONFIRMED | CONFIRMED | CONDITIONAL | CONFIRMED | CONDITIONAL |
| SEM-SPEC-01 | SpeculativeProposal | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-CTX-01 | Context | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | VERIFIED |
| SEM-SEL-01 | Selection | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL |
| SEM-CAP-01 | Capability | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | VERIFIED |
| SEM-CAPDEG-01 | CapabilityDegradation | CONDITIONAL | CONDITIONAL | VERIFIED | CONDITIONAL | CONDITIONAL | VERIFIED |
| SEM-HOST-01 | HostInteraction | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | VERIFIED |
| SEM-ECHO-01 | EchoSuppression | CONDITIONAL | VERIFIED | CONDITIONAL | CONDITIONAL | CONDITIONAL | CONDITIONAL |
| SEM-FAIL-01 | Failure | CONDITIONAL | CONDITIONAL | VERIFIED | CONDITIONAL | CONDITIONAL | CONDITIONAL |
| SEM-FAILLAD-01 | FailureLadder-Rollback | CONDITIONAL | CONDITIONAL | VERIFIED | CONDITIONAL | CONDITIONAL | CONDITIONAL |
| SEM-LIFE-01 | Lifecycle | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL |
| SEM-SESSINT-01 | SessionIntegrity | CONDITIONAL | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | CONDITIONAL |
| SEM-ORDER-01 | Ordering | CONDITIONAL | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED | CONDITIONAL |
| SEM-CONC-01 | Concurrency | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED | VERIFIED |
| SEM-POPUP-01 | CandidateWindow | VERIFIED | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | VERIFIED |
| SEM-REPEAT-01 | KeyRepeat | CONDITIONAL | CONDITIONAL | CONDITIONAL | CONDITIONAL | CONDITIONAL | VERIFIED |
| SEM-AVAIL-01 | Availability | CONDITIONAL | CONDITIONAL | VERIFIED | CONDITIONAL | VERIFIED | VERIFIED |
| SEM-CHANGECAUSE-01 | ChangeCause | CONDITIONAL | CONDITIONAL | CONDITIONAL | CONDITIONAL | CONDITIONAL | VERIFIED |
| SEM-RECONV-01 | Reconversion | CONDITIONAL | CONDITIONAL | VERIFIED | CONDITIONAL | VERIFIED | CONDITIONAL |
| SEM-CAND-01 | CandidateSelection | VERIFIED | VERIFIED | VERIFIED | VERIFIED | CONDITIONAL | CONDITIONAL |

## 3. 语义追踪记录（P4.5）

### SEM-INPUT-01 — InputEvent
- **meaning**: 平台包装器将物理输入（按键/编辑意图/命令/焦点事件）规范化后转发给 Runtime 的语义意图单元。语义而非载体形状（物理 keycode/平台修饰键表示留在 Adapter）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: （无）
- **degradation**: （无）
- **adapter_mapping**: （无）

### SEM-DISPO-01 — EventDisposition
- **meaning**: Runtime 对每个 InputEvent 的处置判定：Consumed（语义消费）/ PassedThrough（透传宿主）/ Deferred（有界延迟）/ Stashed（寄存）。同步判定，不依赖异步结果（同步分诊与异步变更阶段分离）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: （无）
- **degradation**: （无）
- **adapter_mapping**: （无）

### SEM-COMP-01 — CompositionSession
- **meaning**: 一段未提交文本的编辑会话生命周期：会话身份独立于宿主焦点身份；未提交缓冲区的存废由显式转换（提交/取消/失效）决定，不静默截断、不静默复活。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-032, EVD-IMK-010, EVD-FCITX5-009
- **degradation**: （无）
- **adapter_mapping**: focus_out/focusOut → 显式提交或清除（无静默截断）; unmarkText → 组合态显式结束（imk）

### SEM-CARET-01 — Caret
- **meaning**: 宿主缓冲区中光标位置语义：锚点绑定快照时刻与焦点代次；移动操作表达为相对意图（前移/后移/词边界）而非绝对坐标；锚点漂移可检测或保守失效。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-038, EVD-IBUS-039, EVD-WAYLAND-008, EVD-WAYLAND-009, EVD-IMK-017, EVD-IMK-018, EVD-FCITX5-015, EVD-FCITX5-016
- **degradation**: （无）
- **adapter_mapping**: set_cursor_location/set_cursor_rectangle/firstRect/setCursorRect → 显示锚点; surrounding cursor/selectedRange → 编辑锚点（越界保守失效）

### SEM-COMMIT-01 — Commit
- **meaning**: 将候选文本从推测态晋升为宿主事实的操作。原子性；提交屏障：发起后内容不受任何后续异步事件影响；晋升必须显式，推测呈现不构成提交；提交携带 cursor_offset（相对光标位置，ABI-CONV-03）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-024, EVD-WAYLAND-001, EVD-TSF-001, EVD-ANDROID-001, EVD-FCITX5-001
- **degradation**: （无）
- **adapter_mapping**: {'capability': 'commit-acknowledgment', 'note': '提交确认/失败上报为 Adapter 能力差异（§10.4 MOVE_TO_ADAPTER）', 'tsf': 'HRESULT 真确认（S_OK / TS_E_*）', 'android': 'boolean 送达信号（非缓冲区确认，假置信）', 'ibus': '无（fire-and-forget）', 'wayland': '无（无 ack/error 事件）', 'imk': '无（insertText void）', 'fcitx5': '无（commitString void）'}

### SEM-ACK-01 — MutationAck
- **meaning**: 宿主对 Runtime 发出的变更的送达信号/确认反馈。真正的接受态确认（ack/nack）是 Adapter 能力（仅 tsf HRESULT 真确认）；其余平台为无确认（ibus/wayland/imk/fcitx5）或送达信号（android boolean 为送达而非确认）。ack 幂等且可溯源（源标识不漂移）；回声不得误认为新输入（源标识令牌+重入过滤）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-TSF-005, EVD-ANDROID-001, EVD-IBUS-024, EVD-WAYLAND-001, EVD-IMK-001, EVD-FCITX5-001
- **degradation**: （无）
- **adapter_mapping**: （无）

### SEM-FOCUS-01 — FocusTransition
- **meaning**: 输入焦点在宿主控件/窗口间的转移。焦点转换边界必须可检测（显式 enter/leave、会话 id 或 document manager 切换）；单调代次是 Adapter 能力（tsf/android/wayland 有，ibus 无代次）。无代次平台 Runtime 必须保守失效旧观察；跨焦点泄漏即状态污染。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-018, EVD-IBUS-026, EVD-IMK-001, EVD-IMK-003, EVD-WAYLAND-003, EVD-FCITX5-001, EVD-FCITX5-003
- **degradation**: （无）
- **adapter_mapping**: （无）

### SEM-MUT-01 — Mutation
- **meaning**: Runtime 发起的对宿主文本缓冲区的变更（insert/delete/replace+范围）的语义表示。确认前是推测性的、可完整回滚；宿主侧异步变更不得与之交错产生撕裂态；范围失效则保守放弃。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-027, EVD-IBUS-028, EVD-IMK-005, EVD-IMK-006, EVD-FCITX5-004, EVD-FCITX5-005, EVD-WAYLAND-001, EVD-TSF-001, EVD-TSF-002, EVD-ANDROID-001
- **degradation**: ibus/imk/fcitx5：无事务/回滚原语 → DEGRADE 为「Runtime 自建推测态管理 + 逐变更确认」，不虚构事务原子性
- **adapter_mapping**: commit_text/commitString/commitText/insertText → insert; delete_surrounding_text/deleteSurroundingText/setMarkedText(replacementRange) → range-delete/replace; preedit/marked text → speculative（可回滚）; 单位口径：ibus/fcitx5=UCS4, imk/tsf/android=UTF-16, wayland=byte → 统一 UTF-8 byte offset（ABI-CONV-01，Adapter 兜底）

### SEM-SURR-01 — SurroundingText
- **meaning**: 宿主光标周边文本的只读观察。非事实源、非交互态；内容可截断/不可用（必须安全降级）；偏移量绑定快照时刻，范围变化可检测或保守失效。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-033, EVD-WAYLAND-005, EVD-IMK-011, EVD-ANDROID-005, EVD-FCITX5-010
- **degradation**: imk：降级信号为 nil（无分级）→ Runtime 分级映射（DEGRADE）
- **adapter_mapping**: get_surrounding_text/attributedSubstring/getExtractedText/set_surrounding_text/surroundingText → 只读观察; null/空缓存/不提供=不支持/越界失效 → 安全降级信号; TextBeforeCursor/TextAfterCursor 分区获取（ABI-CONV-06，防 OOM）；索引单位 UTF-8 byte offset（ABI-CONV-01）

### SEM-TXN-01 — Transaction
- **meaning**: 乐观事务单元。事务原子性（提交或整体回滚）是能力条件：tsf（edit session）/android（batch）/wayland（double-buffer）支持；ibus/imk/fcitx5 无事务回滚，Runtime 以单变更等价语义保守处理。事务是推测与事实之间的隔离边界；失败留下诊断。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-023, EVD-WAYLAND-001, EVD-TSF-001, EVD-TSF-002, EVD-IMK-001, EVD-ANDROID-001, EVD-FCITX5-001, EVD-IMK-004, EVD-TSF-005
- **degradation**: （无）
- **adapter_mapping**: （无）

### SEM-EPOCH-01 — Epoch
- **meaning**: 复合有效性范围令牌：`Epoch = <Session_UID, Context_Generation, Composition_Generation, Monotonic_Seq>`。前三项构成会话/上下文/组合有效性前缀，`Monotonic_Seq` 仅在相同前缀内提供事务排序；不得将复合 Epoch 作为跨上下文全局整数排序。目标平台只需映射其可提供的局部 session/focus/serial/edit-session 信号；缺失组件由 Adapter/Runtime 显式生成、保守失效或降级，不得声称平台原生提供完整四元令牌。过期或前缀不匹配的异步结果不得产生权威决策。（命名注：非分布式宏观纪元；ABI-CONV-07）
- **design_classification**: Project-specific Runtime Design（EPOCH-SCOPE-01 Decision，2026-08-28）。复合 Epoch 是 Runtime 规范性抽象；字段签发者与 ABI 布局分类为项目设计，平台映射按能力显式降级。
- **amendment**: EPOCH-SCOPE-01 CLOSED（2026-08-28，Human Expert Closure Function）。O-EPOCH-A01..A07 全部 SATISFIED；H-EPOCH-02 CONFIRMED。
- **platform_status**: ibus=CONFIRMED（无 epoch=槽）, wayland=CONDITIONAL, tsf=CONFIRMED, imk=CONDITIONAL, android=CONFIRMED, fcitx5=CONFIRMED（ICUUID=身份）
- **supporting_evidence**: EVD-IBUS-STALE-001（HOFF-ARC-0014，E-OBSERVED）, EVD-WAYLAND-STALE-001（HOFF-ARC-0015，E-AUTHORITATIVE，CONDITIONAL）, EVD-TSF-STALE-001（HOFF-ARC-0016，E-AUTHORITATIVE）, EVD-ANDROID-STALE-001（HOFF-ARC-0017，E-AUTHORITATIVE，SILENT-CANCELLATION）, EVD-FCITX5-STALE-001（HOFF-ARC-0018，E-AUTHORITATIVE，RUNTIME-CONSERVATIVE）, EVD-IMK-STALE-001（HOFF-ARC-0019，E-AUTHORITATIVE，RUNTIME-CONSERVATIVE+VOID-COMMIT）
- **degradation**: （无）
- **adapter_mapping**: 六平台五种陈旧拒绝模式：(1) 无原生令牌 Runtime 保守（ibus/fcitx5/imk）；(2) 协议级 SHOULD 合规依赖（wayland）；(3) API 级 HRESULT 平台强制（tsf）；(4) 框架级静默取消（android）；(5) 提交无反馈通道（imk 独有 void insertText）
- **conditional_residuals**: wayland stale-serial 拒绝为「should」条款（依赖客户端合规，平台不强制）；imk 无单调 epoch/serial（一致拒绝无原生保证）

### SEM-SPEC-01 — SpeculativeProposal
- **meaning**: 推测性展示（候选预览/预测插入）：展示态与事实态显式分离（observed vs speculative 记忆分区）；展示可撤销且不留下持久宿主变更；展示到事实需显式晋升（Commit），呈现不构成提交；cursor_offset 亦适用（ABI-CONV-03，§一.2 纠偏裁定：CONDITIONAL-CONFORMANT，条件=光标放置，已由 ABI-CONV-03 落地）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-034, EVD-IMK-012
- **degradation**: （无）
- **adapter_mapping**: preedit/marked text/composing span → 展示态（visual-only）; CommitText/insertText → 显式晋升屏障

### SEM-CTX-01 — Context
- **meaning**: Runtime 用于推理的外部观察事实（应用/文本上下文）。观察态非事实源、非交互态；新鲜度可标记；陈旧上下文失败关闭；同步获取不进入关键路径；TextDirection(LTR/RTL/Auto)（ABI-CONV-04，§一.4 纠偏裁定：CONDITIONAL-CONFORMANT，条件=文本方向性，已由 ABI-CONV-04 落地）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-040, EVD-IBUS-041, EVD-WAYLAND-010, EVD-WAYLAND-011, EVD-IMK-019, EVD-IMK-020, EVD-FCITX5-017, EVD-FCITX5-018
- **degradation**: imk：无内容类型查询通道 → Runtime 以文本属性层观察（DEGRADE）
- **adapter_mapping**: set_content_type/setContentType → 内容类型观察; state 无效化 → 新鲜度标记

### SEM-SEL-01 — Selection
- **meaning**: 宿主文本中的选区语义。选区可见性跨平台不同，必须视为可选能力而非必要输入；跨选区或使选区失效的变更不得假设宿主保持选区语义。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IMK-013, EVD-FCITX5-011
- **degradation**: fcitx5：选区依赖可选周边文本 → 失效时以光标为唯一锚点（DEGRADE）
- **adapter_mapping**: selectedRange/anchor+cursor → 选区观察; fcitx5 选区 → 派生自周边文本缓存（可选）

### SEM-CAP-01 — Capability
- **meaning**: 平台对每个语义支持能力的显式声明：FULL / PARTIAL / LIMITED / UNSUPPORTED。能力差异必须显式，不得为 API 对称虚构能力；探测不可用时保守声明（UNKNOWN≠SUPPORTED）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-035, EVD-WAYLAND-006, EVD-IMK-014, EVD-ANDROID-006, EVD-FCITX5-012
- **degradation**: imk：无分级声明 → Runtime 映射方法级信号为 FULL/PARTIAL/LIMITED/UNSUPPORTED（DEGRADE）
- **adapter_mapping**: 位掩码/枚举/null-false/方法级 → 能力声明; imk Optional/nil → 方法级能力信号（Runtime 分级映射）

### SEM-CAPDEG-01 — CapabilityDegradation
- **meaning**: 当语义能力为 PARTIAL/LIMITED/UNSUPPORTED 时 Runtime 遵循的显式降级路径（降级→替代表达→停用+诊断）；禁止隐式降级；降级决策与结果必须可观察并登记。
- **platform_status**: ibus=CONDITIONAL, wayland=CONDITIONAL, tsf=VERIFIED, imk=CONDITIONAL, android=CONDITIONAL, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-036, EVD-WAYLAND-007, EVD-IMK-015, EVD-ANDROID-007, EVD-FCITX5-013
- **degradation**: ibus/wayland/imk/android：无平台级降级路径原语 → Runtime 自建「降级→替代表达→停用+诊断」（DEGRADE）
- **adapter_mapping**: client preedit → 服务端 UI（fcitx5 显式替代表达）; 能力信号 → 降级触发；替代表达为 Runtime 职责（多数平台）

### SEM-HOST-01 — HostInteraction
- **meaning**: 宿主发起的回调与交互：重置请求、焦点变化、周边文本变化、状态重同步。宿主回调是异步观察事件；响应不得阻塞按键路径；宿主重置请求必须无条件服从（终止一切推测态）。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IMK-025, EVD-IMK-026
- **degradation**: imk：无独立宿主重置方法 → Runtime 以 unmarkText 近似重置（DEGRADE）
- **adapter_mapping**: doCommand(by:) → 宿主命令分发; unmarkText → 推测态终止近似重置

### SEM-ECHO-01 — EchoSuppression
- **meaning**: Runtime 发出的变更可能被宿主回显到输入通道；必须以源标识令牌+重入过滤抑制回声，使回声永不被当作新的用户输入、不触发二次变更。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=CONDITIONAL, imk=CONDITIONAL, android=CONDITIONAL, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-030, EVD-TSF-006, EVD-IMK-008, EVD-ANDROID-004, EVD-FCITX5-007
- **degradation**: android：committing span 回显差异 → Runtime 源标识+重入过滤（DEGRADE）
- **adapter_mapping**: 源标识 token + 重入过滤 = Runtime 机制（平台无内建）; android committing span 为唯一平台级回显风险点

### SEM-FAIL-01 — Failure
- **meaning**: 失败模式分类与补偿入口：能力缺失/宿主拒绝/超时/状态失步各对应确定性补偿路径；补偿优先可恢复；绝不虚构成功；失败必留诊断。
- **platform_status**: ibus=CONDITIONAL, wayland=CONDITIONAL, tsf=VERIFIED, imk=CONDITIONAL, android=CONDITIONAL, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-042, EVD-IBUS-043, EVD-WAYLAND-012, EVD-WAYLAND-013, EVD-IMK-021, EVD-IMK-022, EVD-ANDROID-009, EVD-ANDROID-010, EVD-FCITX5-019, EVD-FCITX5-020
- **degradation**: ibus/wayland/imk/fcitx5：无错误回传 → Runtime 失败分类+补偿（DEGRADE）; android：boolean=送达信号 → Runtime 失败分类
- **adapter_mapping**: tsf HRESULT → 真错误回传; android boolean/null → 部分失败信号; ibus/wayland/imk/fcitx5 void → 无错误通道

### SEM-FAILLAD-01 — FailureLadder-Rollback
- **meaning**: 失败的有序补偿阶梯与推测回滚：L1 重放/重发 → L2 替代表达（换一种变更形态）→ L3 最小结果直插 → L4 显式丢弃+诊断；每级升级条件显式，阶梯必定终止；回滚恢复宿主可接受态并触发必要的宿主重同步；L1/L2 回滚失败或宿主超时 → 无条件跌落 L4（丢弃推测态+诊断+重置事件），失败收敛时间有界。
- **platform_status**: ibus=CONDITIONAL, wayland=CONDITIONAL, tsf=VERIFIED, imk=CONDITIONAL, android=CONDITIONAL, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-044, EVD-IBUS-045, EVD-WAYLAND-014, EVD-WAYLAND-015, EVD-IMK-023, EVD-IMK-024, EVD-ANDROID-011, EVD-ANDROID-012, EVD-FCITX5-021, EVD-FCITX5-022
- **degradation**: 全部 5 平台：无补偿阶梯原语 → Runtime 自建 L1-L4 阶梯（DEGRADE）
- **adapter_mapping**: reset/unmarkText/finishComposingText/state 无效化 → 回滚/重同步锚点

### SEM-LIFE-01 — Lifecycle
- **meaning**: 输入法整体生命周期状态机：Init → Active ⇄ Inactive；Reset 可从任意态进入并清空一切；Release 终结。转换确定性可达是条件能力：原生无竞态保证的平台（ibus 焦点竞态，CX-006）Runtime 必须自建代次/重同步兜底，不得假定平台原生确定性；边界副作用契约明确（重激活不复活旧事务态）；平台缺失某转换回调必须显式降级声明。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-007, EVD-IBUS-018, EVD-IMK-001, EVD-FCITX5-001, EVD-FCITX5-003, EVD-TSF-001, EVD-WAYLAND-001, EVD-ANDROID-001
- **degradation**: （无）
- **adapter_mapping**: （无）

### SEM-SESSINT-01 — SessionIntegrity
- **meaning**: 会话状态在焦点丢失/恢复、进程迁移中的完整性：未提交缓冲与展示态可按会话身份显式恢复或显式废弃，不允许静默部分丢失；会话身份独立于宿主进程/窗口身份。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-031, EVD-IMK-009, EVD-FCITX5-008
- **degradation**: ibus/imk/fcitx5：无会话重建/终结协议 → Runtime 显式会话身份+恢复/废弃协议
- **adapter_mapping**: context 对象/text view/ICUUID → 宿主身份（非重连协议）; focus-out COMMIT/CLEAR、commitBuffer/reset → 显式恢复或废弃

### SEM-ORDER-01 — Ordering
- **meaning**: 事件因果顺序语义：输入事件轴、宿主回调轴、异步结果轴各自保序；禁止跨轴重排；乱序到达的异步结果一律拒绝或保守放弃（抗乱序）。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-029, EVD-WAYLAND-004, EVD-IMK-007, EVD-FCITX5-006
- **degradation**: ibus/imk/fcitx5：无平台级异步结果 serial → Runtime 自建轴序号+乱序拒绝+诊断
- **adapter_mapping**: done(serial)/commit 计数 → wayland 轴序号; commitBuffer 先序/blockedEvents 按序 → fcitx5 事件管线保序; 主线程同步 → imk 保序

### SEM-CONC-01 — Concurrency
- **meaning**: 并发控制语义：入口串行化；关键路径不等待任何异步结果（非阻塞不变量）；异步副作用不得持有关键路径锁；共享状态变更经单写者排序点，无撕裂态可观察。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=VERIFIED, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-037, EVD-IMK-016, EVD-ANDROID-008, EVD-FCITX5-014
- **degradation**: （无）
- **adapter_mapping**: GObject 主循环/主线程/batch edit+session-id/单事件管线 → 单写者排序点; 异步结果（D-Bus/Binder/回调）→ 经排序点汇入


### SEM-POPUP-01 — CandidateWindow
- **meaning**: 候选/输入面板窗口的放置与生命周期：面板位置绑定光标矩形与焦点代次；面板随会话开启/关闭；放置失效时保守隐藏或回退默认位置。
- **platform_status**: ibus=VERIFIED, wayland=VERIFIED, tsf=VERIFIED, imk=VERIFIED, android=CONDITIONAL, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-046, EVD-IBUS-047, EVD-WAYLAND-016, EVD-WAYLAND-017, EVD-TSF-007, EVD-TSF-008, EVD-IMK-027, EVD-IMK-028, EVD-ANDROID-013, EVD-ANDROID-014, EVD-FCITX5-023, EVD-FCITX5-024
- **degradation**: android：无协议弹层 → 面板为 IME 侧 View，平台仅提供光标锚点
- **adapter_mapping**: lookup table/InputPanel/IMKCandidates/ITfCandidateListUIElement → 候选面板; set_cursor_location/set_cursor_rectangle/IMKCandidatesLocationHint/setCursorRect/onUpdateCursor → 面板锚点（矩形不可用保守隐藏/回退）

### SEM-REPEAT-01 — KeyRepeat
- **meaning**: 按键自动重复的配置观察（速率/延迟）：由宿主/合成器报告；为观察事实而非输入事件；缺失时保守假设（不自动重复）。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=CONDITIONAL, imk=CONDITIONAL, android=CONDITIONAL, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-WAYLAND-018, EVD-WAYLAND-019, EVD-IBUS-048, EVD-IBUS-049, EVD-TSF-009, EVD-TSF-010, EVD-IMK-029, EVD-IMK-030, EVD-ANDROID-015, EVD-ANDROID-016, EVD-FCITX5-025, EVD-FCITX5-026
- **degradation**: ibus/tsf/imk/android/fcitx5：无 rate/delay 配置通道 → OS 合成重复，Runtime 保守不自建重复
- **adapter_mapping**: wl_keyboard.repeat_info(rate,delay) → 重复配置只读观察; 无配置通道平台 → OS 合成重复（缺失保守默认不重复）

### SEM-AVAIL-01 — Availability
- **meaning**: 输入法协议/通道的可用性状态：Active/Inactive/Unavailable；Unavailable 后需显式重连；不可用期间所有变更请求保守拒绝并留诊断。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-050, EVD-WAYLAND-020, EVD-TSF-011, EVD-IMK-031, EVD-ANDROID-017, EVD-FCITX5-027
- **degradation**: ibus/imk/fcitx5：无显式 unavailable 事件 → 进程/连接断开隐式，Runtime 保守拒绝+有界重连
- **adapter_mapping**: unavailable/TF_E_DISCONNECTED/false+null → 不可用显式信号; 进程/连接断开隐式平台 → Runtime 保守拒绝 + 有界重连

### SEM-CHANGECAUSE-01 — ChangeCause
- **meaning**: 文本变更来源的归因（输入法自身 / 宿主其他来源）：作为回声抑制、周边文本新鲜度与宿主交互分类的统一输入；来源不可判定时保守按宿主来源处理。
- **platform_status**: ibus=CONDITIONAL, wayland=VERIFIED, tsf=CONDITIONAL, imk=CONDITIONAL, android=CONDITIONAL, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-051, EVD-WAYLAND-021, EVD-TSF-012, EVD-IMK-032, EVD-ANDROID-018, EVD-FCITX5-028
- **degradation**: ibus/tsf/imk/android/fcitx5：无原生来源归因字段 → Runtime 自建 IM/Host/Unknown（echo 抑制）
- **adapter_mapping**: set_text_change_cause{input_method,other} → 来源归因; 无原生字段平台 → Runtime 自建源标识


### SEM-RECONV-01 — Reconversion
- **meaning**: 重转换语义：输入法对一段已提交文本重新开启组合（将已提交区间重分类为组合文本）；区间无效、越界或平台不支持时保守拒绝，不静默降级为插入/删除或伪造组合会话。
- **platform_status**: ibus=CONDITIONAL, wayland=CONDITIONAL, tsf=VERIFIED, imk=CONDITIONAL, android=VERIFIED, fcitx5=CONDITIONAL
- **supporting_evidence**: EVD-IBUS-052, EVD-IBUS-053, EVD-WAYLAND-022, EVD-WAYLAND-023, EVD-TSF-013, EVD-TSF-014, EVD-IMK-033, EVD-IMK-034, EVD-ANDROID-019, EVD-ANDROID-020, EVD-FCITX5-029, EVD-FCITX5-030
- **degradation**: ibus/wayland/imk/fcitx5：无原生重转换原语 → Runtime 保守拒绝（不静默降级为插入/删除）
- **adapter_mapping**: ITfFnReconversion(QueryRange+Reconvert)/setComposingRegion → 重转换（已提交→组合，重分类非插入删除）; 无原生重转换平台 → Runtime 保守拒绝


### SEM-CAND-01 — CandidateSelection
- **meaning**: 候选列表的选择语义：候选列表为分页、带高亮索引的有序集合（含选择键）；选择/翻页/删除/预览操作由显式命令驱动，作用于当前会话的候选列表；无平台候选选择协议的平台保守视为 IME 内部态（不经平台协议回传）。
- **platform_status**: ibus=VERIFIED, wayland=CONDITIONAL, tsf=VERIFIED, imk=VERIFIED, android=CONDITIONAL, fcitx5=VERIFIED
- **supporting_evidence**: EVD-IBUS-054, EVD-IBUS-055, EVD-WAYLAND-024, EVD-WAYLAND-025, EVD-TSF-015, EVD-TSF-016, EVD-IMK-035, EVD-IMK-036, EVD-ANDROID-021, EVD-ANDROID-022, EVD-FCITX5-031, EVD-FCITX5-032
- **degradation**: wayland/android：无候选选择协议 → 候选选择为 IME 内部态（选择经 COMMIT 屏障提交）
- **adapter_mapping**: LookupTable/ITfCandidateList/IMKCandidates/CandidateList → 候选列表（分页/光标/选择键）; 无候选选择协议平台 → IME 内部态


## 4. Conditional Residuals 注册

- ibus O-FOCUS-01：焦点竞态时窗 + 无原生缺口检测 → Runtime 自建代次/保守失效
- imk O-FOCUS-04：会话身份=对象身份，非单调代次
- fcitx5 O-FOCUS-06：ICUUID 非单调；旧代拒绝依赖 Runtime 保守失效
- fcitx5 O-LIFE-06：显式重置原语清空覆盖度未证真
- wayland O-EPOCH-02：stale-serial 拒绝为 SHOULD（客户端合规）→ **已清偿**（HOFF-ARC-0015，CONDITIONAL qualifier，RD-EPOCH-001a CLOSED）
- imk O-EPOCH-04：无单调 epoch → 一致拒绝无原生保证 → **已清偿**（HOFF-ARC-0019，RUNTIME-CONSERVATIVE+VOID-COMMIT，RD-EPOCH-001a CLOSED）
- ibus/imk/fcitx5 MUT：无事务回滚 → Runtime 自建推测态管理（DEGRADE）
- ibus/imk/fcitx5 ORDER：无异步结果 serial → Runtime 轴序号+乱序拒绝+诊断
- 5 平台 ECHO：无内置源标识 → Runtime 源标识+重入过滤；android committing span 回显差异
- ibus/imk/fcitx5 SESSINT：无会话重建/终结协议 → Runtime 显式会话身份+恢复/废弃
- imk COMP：会话身份=text view；焦点转换会话结束行为视图相关
- imk SURR：降级信号为 nil（无 FULL/PARTIAL 分级）→ Runtime 分级映射
- fcitx5 SEL：选区派生自可选周边文本缓存 → 失效以光标为唯一锚点
- imk CAP：无分级声明 → Runtime 映射方法级信号为 FULL/PARTIAL/LIMITED/UNSUPPORTED
- ibus/wayland/imk/android CAPDEG：无平台级降级路径原语 → Runtime 自建降级→替代表达→停用+诊断

- android O-POPUP-05：候选面板为 IME 侧 UI（无协议弹层）；平台仅光标锚点 → Runtime 保守隐藏/回退
- ibus/tsf/imk/android/fcitx5 REPEAT：无 rate/delay 重复配置通道 → OS 合成重复，Runtime 保守不自建重复
- ibus/imk/fcitx5 AVAIL：无显式 unavailable 事件（进程/连接断开隐式）→ Runtime 保守拒绝+有界重连
- ibus/tsf/imk/android/fcitx5 CHANGECAUSE：无原生来源归因字段 → Runtime 自建源标识（IM/Host/Unknown，echo 抑制）

- ibus/wayland/imk/fcitx5 RECONV：无原生重转换原语 → Runtime 保守拒绝（不静默降级为插入/删除）

- wayland/android CAND：无候选选择协议 → 候选选择为 IME 内部态（选择经 COMMIT 屏障）

## 4a. EPOCH-SCOPE-01 Amendment 注册（2026-08-28）

> Amendment CLOSED（Human Expert Closure Function）。O-EPOCH-A01..A07 全部 SATISFIED；H-EPOCH-02 CONFIRMED。
> 决策记录已归档，仅人工可读: `archive/platform-semantic/decision-records/epoch-scope-decision.md`。
> 复合 Epoch 分类为 Project-specific Runtime Design；平台映射按能力显式降级。

- O-EPOCH-A01：四组件语义独立性 — SATISFIED（ABI 四字段独立类型 + 三语言绑定一致 + TLA+ 证明）
- O-EPOCH-A02：Context_Generation Wrapper 签发 — SATISFIED (IBus E-OBSERVED)
- O-EPOCH-A03：Composition_Generation Runtime 签发 — SATISFIED (IBus E-OBSERVED)
- O-EPOCH-A04：重启/IPC 重连 Session_UID 失效 — SATISFIED（TLA+ 1540 状态 + EVD-RESTART-001 52/52）
- O-EPOCH-A05：Monotonic_Seq 前缀隔离 + ABA 防护 — SATISFIED（TLA+ AckedIssuedHere 不变量）
- O-EPOCH-A06：前缀匹配 + 跨上下文隔离 + 过期拒绝 — SATISFIED（六平台全部 CONFIRMED）
- O-EPOCH-A07：C ABI 位宽/布局/对齐/版本兼容 — SATISFIED（C11 + C++17 双编译 PASS）
- RD-EPOCH-001a：六平台 CT-STALE 验证 — 全部完成 
- RD-EPOCH-001b：跨进程重启隔离 — 工程台账已记录（推迟至程序重构）

## 5. Freeze Gates

| Gate | 条件 | 状态 |
| --- | --- | --- |
| F1 Semantic Definition | meaning 不依赖平台 API 名称 | 已满足 |
| F2 Hypothesis Traceability | 每语义可追溯验证过的 Hypothesis | 已满足（42 假设全部有 Stopping Proof） |
| F3 Evidence Sufficiency | 关键断言证据足以决定成立范围 | 已满足（§3.9 地板全量达标） |
| F4 Counterexample Challenge | 高风险语义经主动反例搜索 | 已满足（§9.4 全域 found=0） |
| F5 Platform Matrix | 支持/限制/未知明确 | 已满足（§2 矩阵） |
| F6 Degradation Definition | 能力差异已定义 | 已满足 |
| F7 Adapter Isolation | 平台特有机制未泄漏进 Runtime | 已满足 |
| F8 Conformance | Contract↔Adapter Mapping 语义一致 | **Human Expert 判定 CONFORMANT（30/30）**（3 补丁 + SPEC/CTX 纠偏条件均已落地，F8 复核签发 2026-08-26，见 §7） |

## 6. 残余债务
- FAIL / FAILLAD / HOST 为 Runtime 内部机制（平台无原语）——转入 Runtime 契约设计约束。
- imk：CTX 无内容类型通道 / HOST 无独立重置方法 / CAP 无分级声明 / SURR 降级信号无分级——已 CONDITIONAL。
- 单位口径跨平台差异（UCS4/UTF-16/byte）——映射层，已标注（§7 ABI-CONV-01 锁死）。
- CAPDEG / FAILLAD：Human Expert 评审表 §三 未列出 → **已清偿**（RD-001=CONFORMANT / RD-002=CONDITIONAL-CONFORMANT，blocking_freeze=false）。


## 7. ABI 约定

> 跨边界约定：单位/坐标系/方向性/光标放置由 **Adapter 在 Meaning→Mapping 时兜底**，`Libauri runtime library` 只消费统一约定。  

| ID | 约定名称 | 适用语义 | 统一声明 | Adapter 职责 |
| --------------- | --------------- | --- | --- | --- | 
| ABI-CONV-01 | 字符串索引单位 | SEM-MUT / SEM-SURR / SEM-CARET / SEM-SEL | Universal 层统一使用 UTF-8 byte offset 作为唯一索引单位。 | 做绝对精准索引转换（UTF-16 CU / Grapheme Cluster → 统一单位）；越界或会截断时（emoji ZWJ 序列、CJK 扩展字如 𪚥）保守拒绝，不得截断宿主文本。 |
| ABI-CONV-02 | 坐标系与缩放 | SEM-CARET / SEM-POPUP | 所有 Rect 一律 Logical Pixels（DIP/独立像素），并附带 Scale Factor。 | 负责 Physical↔Logical 换算与异构 DPI 多屏映射；跨屏拖动不得失真。 | 
| ABI-CONV-03 | 光标放置 | SEM-COMMIT / SEM-SPEC | Commit / Preedit 携带 `cursor_offset`，即相对提交文本的光标位置，可指向文本中间。 | 将平台新光标位置规范化为 `cursor_offset`，含自动补全光标居中场景。 | 
| ABI-CONV-04 | 文本方向性 | SEM-CTX | Context 携带 `TextDirection`（LTR / RTL / Auto）。 | 抓取宿主方向性；RTL 宿主中候选窗口排版与左右方向键语义由 Adapter / 外挂渲染层处理。 |
| ABI-CONV-05 | 重转换禁止模拟 | SEM-RECONV | 不支持原生 Reconversion 的平台，Adapter 返回 `UNSUPPORTED`，禁用该能力。 | 严禁用 `Delete+Insert` 模拟 Reconversion；时序竞态会永久丢失用户文本。 | 
| ABI-CONV-06 | 周边文本分区 | SEM-SURR | SurroundingText 分区为 `TextBeforeCursor` / `TextAfterCursor` 独立获取。 | 按分区取回，避免全量提取巨型文档导致 OOM。 | 
| ABI-CONV-07 | 代次命名澄清 | SEM-EPOCH | 语义 ID 保留 `SEM-EPOCH`；文档注明其语义为「焦点/会话代次 + 因果序列号」，非分布式宏观纪元。 | — |