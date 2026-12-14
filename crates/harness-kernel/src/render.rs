//! 渲染策略：节流、合并、分片、阶段状态、工具轨迹。
//!
//! 只产出 `View`（完整快照），不做任何 IO；通道负责把它变成一条消息。
//! 目标：让用户清楚知道"Agent 现在在干嘛"，而不是一句固定的"处理中"。

use crate::channel::{Channel, ChannelError};
use crate::ids::{CallId, MsgRef, Timestamp, now_ms};
use crate::view::{
    Block, Button, Caps, EditOutcome, RenderAction, RenderEvent, Renderer, RunStatus, ToolState,
    View,
};

const MAX_TOOL_LINES: usize = 8;
/// 终稿保留的工具行上限。流式只要"看得出在干嘛"，终稿要完整，
/// 但**必须有界**：几十条工具各占一行，会直接把首片正文挤出平台上限
/// （2026-12-14 事故：21+ 条更早的工具调用 + 3584 字正文，首片 ≈ 5500 字，
/// Telegram 400 `message is too long`，整条回复变成"没能送到"）。
const MAX_FINAL_TOOL_LINES: usize = 12;
const REASONING_TAIL: usize = 120;
/// 给通道排版留的余量（百分比）。排版只会变长：HTML 转义（`&` → `&amp;`）、
/// 标签、表格补空格。渲染器只按纯文本计长，所以必须先把这块预扣掉，
/// 否则定稿最后一步 edit 会顶破平台上限。
const FORMAT_RESERVE_PCT: usize = 20;
/// 正文最低额度：工具轨迹再长，也不许把正文挤到看不见。
const MIN_BODY_UNITS: usize = 256;
/// 被限流时最多挡多久：窗口再长也不该让渲染永远停摆，终稿另有兜底重发
const MAX_SEND_DEFER_MS: i64 = 60_000;

#[derive(Clone, Debug)]
struct ToolEntry {
    call: CallId,
    name: String,
    state: ToolState,
    args_preview: String,
    result_preview: String,
    started_at: Timestamp,
    duration_ms: Option<u64>,
}

pub struct TurnRenderer {
    caps: Caps,
    status: Option<String>,
    tools: Vec<ToolEntry>,
    text: String,
    reasoning: String,
    turn: u32,
    last_flush: Timestamp,
    msg: Option<MsgRef>,
    need_send: bool,
    /// 上次真正发出去的内容签名；内容没变就不发 edit（否则长任务每秒一次编辑会被限流）
    last_sent: Option<String>,
    /// 通道刚拒绝过（429）：这个时刻之前不再发起任何发送/编辑
    send_after: Timestamp,
    /// 定稿最后一条消息上的按钮（如「沉淀为 Skill」）
    trailing: Vec<Vec<Button>>,
    /// 终稿末尾的一行小注（这一轮用了多少上下文）。空 = 不显示。
    footer: Option<String>,
}

impl TurnRenderer {
    pub fn new(caps: Caps) -> Self {
        Self {
            caps,
            status: None,
            tools: Vec::new(),
            text: String::new(),
            reasoning: String::new(),
            turn: 0,
            last_flush: 0,
            msg: None,
            need_send: true,
            last_sent: None,
            send_after: 0,
            trailing: Vec::new(),
            footer: None,
        }
    }

    fn tool_line(&self, t: &ToolEntry) -> Block {
        let mut detail = String::new();
        if !t.args_preview.is_empty() {
            detail.push_str(&t.args_preview);
        }
        if let Some(ms) = t.duration_ms {
            if !detail.is_empty() {
                detail.push_str(" · ");
            }
            detail.push_str(&format_duration(ms));
        }
        if t.state == ToolState::Failed && !t.result_preview.is_empty() {
            detail.push_str(&format!(" · {}", t.result_preview));
        }
        Block::ToolCall {
            call: t.call.clone(),
            name: t.name.clone(),
            state: t.state.clone(),
            preview: detail,
        }
    }

    /// 通道排版之后仍然放得下的**纯文本**额度（UTF-16 码元）。
    fn soft_limit(&self) -> usize {
        let total = self.caps.max_text.max(64);
        (total - total * FORMAT_RESERVE_PCT / 100).max(total / 2)
    }

    /// 非正文块：状态行、推理尾、工具轨迹。
    ///
    /// 工具轨迹**从新到旧**填：预算不够时先丢最早的几行，正文比过程值钱。
    /// 返回的块总长不会超过 `budget`（除单行本身超限的极端情况）。
    fn head_blocks(
        &self,
        status: Option<String>,
        reasoning: Option<String>,
        tools: &[ToolEntry],
        max_lines: usize,
        budget: usize,
    ) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut used = 0usize;
        if let Some(s) = status {
            used += units(&s) + 1;
            blocks.push(Block::Paragraph(s));
        }
        if let Some(r) = reasoning {
            let line = format!("💭 {r}");
            used += units(&line) + 1;
            blocks.push(Block::Paragraph(line));
        }

        // "…（另有 N 条更早的工具调用）"这一行也要占地方
        const NOTE_UNITS: usize = 48;
        let mut start = tools.len().saturating_sub(max_lines);
        while start < tools.len()
            && used
                + NOTE_UNITS
                + tools[start..].iter().map(|t| blocks_units(&[self.tool_line(t)])).sum::<usize>()
                > budget
        {
            start += 1;
        }
        if start > 0 {
            blocks.push(Block::Paragraph(format!("…（另有 {start} 条更早的工具调用）")));
        }
        for t in &tools[start..] {
            blocks.push(self.tool_line(t));
        }
        blocks
    }

    fn compose(&self, truncate: bool) -> Vec<Block> {
        let soft = self.soft_limit();
        let has_text = !self.text.is_empty();
        // 正文还没出字时才展示推理尾部（让人看到"在想什么"）
        let reasoning = if has_text || self.reasoning.is_empty() {
            None
        } else {
            Some(tail_units(&self.reasoning, REASONING_TAIL))
        };
        // 有正文就先给它留一块：否则工具行会把正文挤成半句
        let head_budget = if has_text { soft.saturating_sub(MIN_BODY_UNITS) } else { soft };
        let mut blocks =
            self.head_blocks(self.status.clone(), reasoning, &self.tools, MAX_TOOL_LINES, head_budget);

        if has_text {
            let cap = soft.saturating_sub(blocks_units(&blocks)).max(MIN_BODY_UNITS);
            let body =
                if truncate { tail_units(&self.text, cap) } else { self.text.clone() };
            blocks.push(Block::Paragraph(body));
        }
        blocks
    }

    fn view(&self, shard: u16, is_last: bool) -> View {
        View { shard, is_last, blocks: self.compose(true), status: None, buttons: Vec::new() }
    }
}

fn view_signature(v: &View) -> String {
    // 快照本身不大（正文已截断到一屏），存 debug 串比另做一套哈希结构更不易错
    format!("{v:?}")
}

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// 通道计费单位 = UTF-16 码元。Telegram 的 4096 就是这个口径。
///
/// 按 Rust 的 `char` 数计会低估：emoji 等非 BMP 字符在 UTF-16 里占 2 个。
fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 一组块落到纯文本后的大致单位数（通道还要再加排版开销，见 `FORMAT_RESERVE_PCT`）。
fn blocks_units(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            Block::Paragraph(t) => units(t) + 1,
            Block::Code { text, .. } => units(text) + 8,
            Block::Image { alt, .. } => units(alt) + 8,
            Block::Divider => 4,
            Block::ToolCall { name, preview, .. } => units(name) + units(preview) + 4,
        })
        .sum()
}

/// 取尾部（保留最新的内容），按 UTF-16 码元计。
fn tail_units(s: &str, cap: usize) -> String {
    let cap = cap.saturating_sub(1);
    let total = units(s);
    if total <= cap {
        return s.to_owned();
    }
    let skip = total - cap;
    let mut seen = 0usize;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        if seen >= skip {
            start = i;
            break;
        }
        seen += c.len_utf16();
    }
    format!("…{}", &s[start..])
}

impl Renderer for TurnRenderer {
    fn push(&mut self, ev: RenderEvent) {
        match ev {
            RenderEvent::Stream(e) => match e {
                crate::driver::StreamEvent::TextDelta(t) => {
                    if self.text.is_empty() {
                        // 开始出字后不再显示推理摘要
                        self.status = Some(format!("第 {} 轮 · 生成中", self.turn));
                    }
                    self.text.push_str(&t);
                }
                crate::driver::StreamEvent::ReasoningDelta(r) => {
                    self.reasoning.push_str(&r);
                    if units(&self.reasoning) > 2000 {
                        self.reasoning = tail_units(&self.reasoning, 2000);
                    }
                }
                crate::driver::StreamEvent::Restarted => {
                    self.text.clear();
                    self.reasoning.clear();
                    self.status = Some(format!("第 {} 轮 · 重试中", self.turn));
                }
                crate::driver::StreamEvent::TurnStarted { turn_no } => {
                    self.turn = turn_no;
                    self.status = Some(format!("第 {turn_no} 轮 · 思考中"));
                }
                crate::driver::StreamEvent::ToolStarted { call, name, preview } => {
                    self.status = Some(format!("第 {} 轮 · 执行 {name}", self.turn));
                    // 同一个 call 第二次出现 = 审批通过、真正开始执行。
                    // 从这一刻重新计时：否则"耗时"会把主人点确认的时间也算进去
                    // （板上实测：耗时 2s 的命令显示 61.9s，就是等人点按钮的时间）。
                    if let Some(t) = self.tools.iter_mut().find(|t| t.call == call) {
                        t.state = ToolState::Running;
                        t.started_at = now_ms();
                        t.duration_ms = None;
                        if !preview.is_empty() {
                            t.args_preview = preview;
                        }
                    } else {
                        self.tools.push(ToolEntry {
                            call,
                            name,
                            state: ToolState::Running,
                            args_preview: preview,
                            result_preview: String::new(),
                            started_at: now_ms(),
                            duration_ms: None,
                        });
                    }
                }
                crate::driver::StreamEvent::ToolFinished { call, ok, preview } => {
                    if let Some(t) = self.tools.iter_mut().find(|t| t.call == call) {
                        t.state = if ok { ToolState::Ok } else { ToolState::Failed };
                        t.duration_ms = Some((now_ms() - t.started_at).max(0) as u64);
                        if !preview.is_empty() {
                            t.result_preview = preview;
                        }
                    }
                    self.status = Some(format!("第 {} 轮 · 继续思考", self.turn));
                }
            },
            // 空串 = 清空状态（子 agent 跑完时用）
            RenderEvent::Status(s) => {
                self.status = if s.trim().is_empty() { None } else { Some(s) }
            }
            RenderEvent::ToolRetry { call } => {
                if let Some(t) = self.tools.iter_mut().find(|t| t.call == call) {
                    t.state = ToolState::Running;
                    t.duration_ms = None;
                    t.started_at = now_ms();
                }
            }
        }
    }

    fn flush(&mut self, now: Timestamp) -> RenderAction {
        // 没有编辑能力的通道（微信 iLink，WEIXIN F6）：流式阶段一律不发，
        // 只在 finish() 发一次终稿。否则每一拍都是一条新消息，而额度是 10 条/入站。
        if !self.caps.edit {
            return RenderAction::None;
        }
        // 通道刚给过 429：窗口内一次都别发，否则等于自己把洪水控制续上
        if now < self.send_after {
            return RenderAction::None;
        }
        if !self.need_send && now - self.last_flush < self.caps.min_edit_interval_ms as i64 {
            return RenderAction::None;
        }
        if self.text.is_empty() && self.status.is_none() && self.tools.is_empty() && self.reasoning.is_empty() {
            return RenderAction::None;
        }
        let view = self.view(0, true);
        self.last_flush = now;
        let sig = view_signature(&view);
        if self.need_send {
            self.need_send = false;
            self.last_sent = Some(sig);
            return RenderAction::Send(view);
        }
        // 内容没变就不要 edit：等模型思考、等工具、等审批时快照是静止的，
        // 每秒一次 editMessageText 会把 Telegram 的洪水控制点着（429 retry_after 动辄 30s+）。
        if self.last_sent.as_deref() == Some(sig.as_str()) {
            return RenderAction::None;
        }
        self.last_sent = Some(sig);
        RenderAction::Edit(view)
    }

    fn on_edit_result(&mut self, outcome: EditOutcome) {
        match outcome {
            EditOutcome::TooOld => {
                self.need_send = true;
                self.msg = None;
                self.last_sent = None;
            }
            EditOutcome::Rejected { retry_after_ms } => {
                // 没发出去：推迟下一拍，并把签名清掉，恢复后重发同一份快照
                self.last_flush += retry_after_ms as i64;
                self.last_sent = None;
            }
            EditOutcome::Edited | EditOutcome::NotModified => {}
        }
    }

    fn on_sent(&mut self, msg: MsgRef) {
        self.msg = Some(msg);
    }

    fn on_send_failed(&mut self, retry_after_ms: u32) {
        // 没发出去：下一拍继续尝试，但在洪水窗口内不要再碰通道
        self.need_send = true;
        self.last_sent = None;
        self.send_after = now_ms() + (retry_after_ms as i64).min(MAX_SEND_DEFER_MS);
    }

    fn replace_text(&mut self, text: String) {
        self.text = text;
    }

    fn set_footer(&mut self, footer: String) {
        self.footer = if footer.trim().is_empty() { None } else { Some(footer) };
    }

    fn finish(&mut self, status: RunStatus) -> Vec<RenderAction> {
        let text = std::mem::take(&mut self.text);
        // 阶段状态只用于过程展示，终稿一律丢弃，避免停留在"第 N 轮 · 生成中"
        self.status = None;
        let tools = std::mem::take(&mut self.tools);
        let buttons = if self.caps.buttons {
            std::mem::take(&mut self.trailing)
        } else {
            Vec::new()
        };

        let mut head: Vec<Block> = Vec::new();
        match status {
            RunStatus::Done => {}
            RunStatus::Failed => head.push(Block::Paragraph("❌ 本次运行失败".into())),
            RunStatus::Cancelled => head.push(Block::Paragraph("⏹ 已取消".into())),
            RunStatus::Blocked => {
                head.push(Block::Paragraph("⛔ 没有权限执行，已停止".into()));
            }
        }
        let soft = self.soft_limit();
        // 终稿的工具轨迹同样有界：几十行会把首片正文挤出去，整条回复直接发不出去
        let tool_head =
            self.head_blocks(None, None, &tools, MAX_FINAL_TOOL_LINES, soft.saturating_sub(MIN_BODY_UNITS));
        head.extend(tool_head);

        let head_used = blocks_units(&head);
        let footer_cost = self.footer.as_ref().map(|f| units(f) + 1).unwrap_or(0);
        // 首片驮工具轨迹，其余片不驮；最后一片还要留小注的位置
        let first_cap = soft.saturating_sub(head_used + footer_cost).max(MIN_BODY_UNITS);
        let rest_cap = soft.saturating_sub(footer_cost).max(MIN_BODY_UNITS);
        let shards = split_units(&text, first_cap, rest_cap);
        let total = shards.len().max(1);
        let mut actions = Vec::new();

        if shards.is_empty() {
            // 没有正文：只更新已有消息
            let view = View {
                shard: 0,
                is_last: true,
                blocks: head,
                status: None,
                buttons,
            };
            return vec![if self.caps.edit && self.msg.is_some() && !self.need_send {
                RenderAction::Edit(view)
            } else {
                RenderAction::Send(view)
            }];
        }

        for (i, shard) in shards.into_iter().enumerate() {
            let mut blocks = if i == 0 { head.clone() } else { Vec::new() };
            blocks.push(Block::Paragraph(shard));
            let last = i + 1 == total;
            // 小注只挂在最后一条：分片消息中间插一行会把正文切断。
            if let (true, Some(f)) = (last, &self.footer) {
                blocks.push(Block::Paragraph(f.clone()));
            }

            let view = View {
                shard: i as u16,
                is_last: last,
                blocks,
                status: None,
                buttons: if last { buttons.clone() } else { Vec::new() },
            };
            if i == 0 && self.caps.edit && self.msg.is_some() && !self.need_send {
                actions.push(RenderAction::Edit(view));
            } else {
                actions.push(RenderAction::Send(view));
            }
        }
        actions
    }

    fn msg_ref(&self) -> Option<&MsgRef> {
        self.msg.as_ref()
    }

    fn set_trailing_buttons(&mut self, buttons: Vec<Vec<Button>>) {
        self.trailing = buttons;
    }
}

/// 按 UTF-16 码元分片。首片可用 `first_cap`（要驮工具轨迹），其余用 `rest_cap`。
///
/// 优先在行边界切，单行超限才硬切——每片都能独立格式化，标签天然闭合。
fn split_units(text: &str, first_cap: usize, rest_cap: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_units = 0usize;

    for line in text.split_inclusive('\n') {
        let mut rest = line;
        while !rest.is_empty() {
            let cap = if out.is_empty() { first_cap } else { rest_cap };
            let room = cap.saturating_sub(cur_units);
            let need = units(rest);
            if need <= room {
                cur.push_str(rest);
                cur_units += need;
                break;
            }
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                cur_units = 0;
                continue;
            }
            // 单行本身就超限：硬切，保证每片都能发出去
            let (head, tail) = split_at_units(rest, cap.max(1));
            out.push(head);
            rest = tail;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 在 UTF-16 码元预算处切一刀，返回 `(前缀, 剩余)`；前缀非空。
fn split_at_units(s: &str, n: usize) -> (String, &str) {
    let mut used = 0usize;
    let mut end = 0usize;
    for (i, c) in s.char_indices() {
        let u = c.len_utf16();
        if used + u > n {
            break;
        }
        used += u;
        end = i + c.len_utf8();
    }
    if end == 0 {
        // 预算小于单个字符（1 个码元的预算碰上 emoji）：至少吃掉一个字符，保证前进
        let c = s.chars().next().unwrap_or_default();
        end = c.len_utf8();
    }
    (s[..end].to_owned(), &s[end..])
}

/// 一次落地的结果：`Deferred` 表示"这一拍没送到，稍后按 `retry_after_ms` 再来"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionOutcome {
    Done,
    Deferred { retry_after_ms: u32 },
}

/// 把渲染动作落到通道：Send → deliver，Edit → update，并把结果回填 Renderer。
///
/// 限流（429）不是致命错误：发不出去就报告 `Deferred`，绝不会把整轮 run 打死
/// ——那会让界面停在半截且没有任何终态。
pub async fn apply_action<C: Channel + ?Sized>(
    channel: &C,
    conversation: &str,
    renderer: &mut dyn Renderer,
    action: RenderAction,
) -> Result<ActionOutcome, ChannelError> {
    match action {
        RenderAction::None => Ok(ActionOutcome::Done),
        RenderAction::Send(view) => match deliver_with_retry(channel, conversation, view).await {
            Ok(msg) => {
                renderer.on_sent(msg);
                Ok(ActionOutcome::Done)
            }
            Err(e) if e.is_transient() => {
                let hint = e.retry_hint_ms().unwrap_or(1_000);
                tracing::warn!(error = %e, retry_after_ms = hint, "发消息失败，稍后重试");
                renderer.on_send_failed(hint);
                Ok(ActionOutcome::Deferred { retry_after_ms: hint })
            }
            Err(e) => Err(e),
        },
        RenderAction::Edit(view) => {
            let Some(msg) = renderer.msg_ref().cloned() else {
                return match deliver_with_retry(channel, conversation, view).await {
                    Ok(m) => {
                        renderer.on_sent(m);
                        Ok(ActionOutcome::Done)
                    }
                    Err(e) if e.is_transient() => {
                        let hint = e.retry_hint_ms().unwrap_or(1_000);
                        tracing::warn!(error = %e, retry_after_ms = hint, "发消息失败，稍后重试");
                        renderer.on_send_failed(hint);
                        Ok(ActionOutcome::Deferred { retry_after_ms: hint })
                    }
                    Err(e) => Err(e),
                };
            };
            match channel.update(conversation, &msg, view).await {
                Ok(outcome) => {
                    let deferred = match outcome {
                        EditOutcome::Rejected { retry_after_ms } => {
                            Some(ActionOutcome::Deferred { retry_after_ms })
                        }
                        _ => None,
                    };
                    renderer.on_edit_result(outcome);
                    Ok(deferred.unwrap_or(ActionOutcome::Done))
                }
                Err(e) if e.is_transient() => {
                    // 退化成"这一拍没发出去"，交给 Renderer 的退避窗口
                    let hint = e.retry_hint_ms().unwrap_or(1_000);
                    tracing::warn!(error = %e, retry_after_ms = hint, "编辑消息失败，稍后重试");
                    renderer.on_edit_result(EditOutcome::Rejected { retry_after_ms: hint });
                    Ok(ActionOutcome::Deferred { retry_after_ms: hint })
                }
                Err(e) => Err(e),
            }
        }
    }
}

/// 限流退避上限：Telegram 的 retry_after 可能是 60s，等满会把正在跑的 run 冻住，
/// 所以流式过程中只做短退避，剩下的交给下一拍。
const RATE_LIMIT_BACKOFF_CAP_MS: u64 = 2_000;
const DELIVER_ATTEMPTS: usize = 3;

/// 发消息（不是编辑）时有界重试；仍然失败就返回错误，
/// 由调用方决定是"下一拍再来"还是"等够窗口再发"。
///
/// 429 与 5xx 走同一套退避：对用户来说都只是"这会儿送不到"。
async fn deliver_with_retry<C: Channel + ?Sized>(
    channel: &C,
    conversation: &str,
    view: View,
) -> Result<MsgRef, ChannelError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match channel.deliver(conversation, view.clone()).await {
            Ok(m) => return Ok(m),
            Err(e) if e.is_transient() && attempt < DELIVER_ATTEMPTS => {
                let hint = e.retry_hint_ms().unwrap_or(1_000) as u64;
                let backoff = hint.min(RATE_LIMIT_BACKOFF_CAP_MS);
                tracing::warn!(error = %e, backoff, attempt, "发消息失败，退避后重试");
                tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::StreamEvent;
    use crate::view::Caps;

    fn caps() -> Caps {
        Caps { edit: true, buttons: true, markdown: true, max_text: 4096, min_edit_interval_ms: 1000 }
    }

    #[test]
    fn throttles_by_interval() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TurnStarted { turn_no: 1 }));
        assert!(matches!(r.flush(0), RenderAction::Send(_)));
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("x".into())));
        assert!(matches!(r.flush(500), RenderAction::None));
        assert!(matches!(r.flush(1000), RenderAction::Edit(_)));
    }

    /// 内容静止时不要一直 edit：板上实测每秒一次 editMessageText 会被 Telegram 洪水控制，
    /// 一次 429(retry_after=43s) 就曾把整轮 run 打死。
    /// 无编辑能力的通道：流式期间不发，定稿发一次（微信走这条）。
    #[test]
    fn no_edit_channel_only_sends_final() {
        let mut r = TurnRenderer::new(Caps { edit: false, ..caps() });
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("半句".into())));
        assert!(matches!(r.flush(0), RenderAction::None), "流式阶段不该发消息");
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("，说完了".into())));
        assert!(matches!(r.flush(10_000), RenderAction::None), "还是不该发");
        let acts = r.finish(RunStatus::Done);
        assert_eq!(acts.len(), 1);
        assert!(matches!(acts[0], RenderAction::Send(_)), "定稿必须发一条");
    }

    /// 上下文占比只挂在最后一条分片：中间插一行会把正文切断。
    #[test]
    fn footer_only_on_last_shard() {
        let mut r = TurnRenderer::new(Caps { max_text: 600, ..caps() });
        r.replace_text("正".repeat(1_500));
        r.set_footer("· 上下文 12%（118k / 1M）".into());
        let acts = r.finish(RunStatus::Done);
        assert!(acts.len() > 1, "应分成多条");
        let last = acts.len();
        for (i, a) in acts.iter().enumerate() {
            let view = match a {
                RenderAction::Send(v) | RenderAction::Edit(v) => v,
                RenderAction::None => panic!("finish 不该返回 None"),
            };
            let has = view
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Paragraph(t) if t.contains("上下文")));
            assert_eq!(has, i + 1 == last, "只有最后一条带小注");
        }
    }

    #[test]
    fn skips_edit_when_nothing_changed() {        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TurnStarted { turn_no: 1 }));
        assert!(matches!(r.flush(0), RenderAction::Send(_)));
        assert!(matches!(r.flush(1000), RenderAction::None), "内容没变不该 edit");
        assert!(matches!(r.flush(60_000), RenderAction::None), "一直没变就一直不 edit");
    }

    /// 429 退避之后，同一份快照要能再发出去（不能因为签名已记录就永远丢掉）。
    #[test]
    fn retries_after_rate_limit_backoff() {        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("x".into())));
        assert!(matches!(r.flush(0), RenderAction::Send(_)));
        r.on_sent(MsgRef("m1".into()));
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("y".into())));
        assert!(matches!(r.flush(1000), RenderAction::Edit(_)));
        r.on_edit_result(EditOutcome::Rejected { retry_after_ms: 5000 });
        assert!(matches!(r.flush(2000), RenderAction::None), "退避窗口内不该再发");
        assert!(matches!(r.flush(7000), RenderAction::Edit(_)), "退避结束后重发同一份快照");
    }

    #[test]
    fn shows_turn_phase_and_tool_details() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TurnStarted { turn_no: 2 }));
        r.push(RenderEvent::Stream(StreamEvent::ToolStarted {
            call: CallId("c1".into()),
            name: "exec".into(),
            preview: "echo hi".into(),
        }));
        match r.flush(0) {
            RenderAction::Send(v) => {
                let text = format!("{v:?}");
                assert!(text.contains("第 2 轮"), "{text}");
                assert!(text.contains("echo hi"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        r.push(RenderEvent::Stream(StreamEvent::ToolFinished {
            call: CallId("c1".into()),
            ok: true,
            preview: "hi".into(),
        }));
        let text = format!("{:?}", r.flush(1000));
        assert!(text.contains("Ok"), "工具状态应变为 Ok: {text}");
        assert!(text.contains("ms") || text.contains('s'), "{text}");
    }

    #[test]
    fn trailing_buttons_only_on_last_shard() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::ToolStarted {
            call: CallId("c1".into()),
            name: "write".into(),
            preview: "a.py".into(),
        }));
        r.set_trailing_buttons(vec![vec![Button {
            label: "沉淀".into(),
            data: "skill:r1".into(),
        }]]);
        r.replace_text("x".repeat(5000));
        let actions = r.finish(RunStatus::Done);
        assert!(actions.len() > 1, "应分片: {}", actions.len());
        for (i, a) in actions.iter().enumerate() {
            let view = match a {
                RenderAction::Send(v) | RenderAction::Edit(v) => v,
                RenderAction::None => panic!("unexpected none"),
            };
            if view.is_last {
                assert_eq!(view.buttons.len(), 1, "最后一片才挂按钮");
            } else {
                assert!(view.buttons.is_empty(), "中间分片不应带按钮");
            }
            let _ = i;
        }
    }

    /// 审批通过后 runner 会再发一次 ToolStarted：不能变成两行，且耗时从这一刻起算。
    #[test]
    fn repeated_tool_started_resets_timer_without_duplicating() {
        let mut r = TurnRenderer::new(caps());
        let call = CallId("c1".into());
        r.push(RenderEvent::Stream(StreamEvent::ToolStarted {
            call: call.clone(),
            name: "lan_exec".into(),
            preview: "getent hosts x.local".into(),
        }));
        // 模拟"等人点确认"很久之后才真正开跑
        std::thread::sleep(std::time::Duration::from_millis(30));
        r.push(RenderEvent::Stream(StreamEvent::ToolStarted {
            call: call.clone(),
            name: "lan_exec".into(),
            preview: String::new(),
        }));
        r.push(RenderEvent::Stream(StreamEvent::ToolFinished {
            call: call.clone(),
            ok: true,
            preview: "10.0.0.1".into(),
        }));
        let text = format!("{:?}", r.flush(0));
        assert_eq!(
            text.matches("lan_exec").count(),
            1,
            "同一个 call 不应出现两行: {text}"
        );
        assert!(
            text.contains("0ms"),
            "耗时应从审批通过那一刻起算，不该包含等人确认的时间: {text}"
        );
        assert!(
            text.contains("getent hosts x.local"),
            "第二次 ToolStarted 的空 preview 不该覆盖已有参数预览: {text}"
        );
    }

    #[test]
    fn caps_tool_lines() {
        let mut r = TurnRenderer::new(caps());
        for i in 0..12 {
            r.push(RenderEvent::Stream(StreamEvent::ToolStarted {
                call: CallId(format!("c{i}")),
                name: "exec".into(),
                preview: "x".into(),
            }));
        }
        let text = format!("{:?}", r.flush(0));
        assert!(text.contains("另有 4 条"), "{text}");
    }

    #[test]
    fn shows_reasoning_tail_before_text() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::ReasoningDelta("先检查文件是否存在".into())));
        let text = format!("{:?}", r.flush(0));
        assert!(text.contains("💭"), "{text}");
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("答案".into())));
        let text = format!("{:?}", r.flush(2000));
        assert!(!text.contains("💭"), "出字后不再显示推理: {text}");
    }

    #[test]
    fn too_old_triggers_new_message() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("x".into())));
        assert!(matches!(r.flush(0), RenderAction::Send(_)));
        r.on_sent(MsgRef("m1".into()));
        r.on_edit_result(EditOutcome::TooOld);
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("y".into())));
        assert!(matches!(r.flush(2000), RenderAction::Send(_)));
    }

    #[test]
    fn finish_edits_the_streaming_message() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TurnStarted { turn_no: 1 }));
        match r.flush(0) {
            RenderAction::Send(_) => {}
            other => panic!("首帧应 Send: {other:?}"),
        }
        r.on_sent(MsgRef("m1".into()));
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("答案".into())));
        r.replace_text("最终答案".into());
        let actions = r.finish(RunStatus::Done);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], RenderAction::Edit(_)), "定稿必须编辑原消息");
    }

    #[test]
    fn finish_drops_transient_status() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TurnStarted { turn_no: 4 }));
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("答案".into())));
        let actions = r.finish(RunStatus::Done);
        let text = format!("{actions:?}");
        assert!(!text.contains("第 4 轮"), "终稿不应保留阶段状态: {text}");
        assert!(!text.contains("生成中"), "{text}");
    }

    #[test]
    fn finish_marks_failure() {
        let mut r = TurnRenderer::new(caps());
        r.push(RenderEvent::Stream(StreamEvent::TurnStarted { turn_no: 2 }));
        let actions = r.finish(RunStatus::Failed);
        assert!(format!("{actions:?}").contains("失败"));
    }

    #[test]
    fn finish_splits_long_text() {
        let mut r = TurnRenderer::new(Caps { max_text: 600, ..caps() });
        r.push(RenderEvent::Stream(StreamEvent::TextDelta("行\n".repeat(400))));
        let actions = r.finish(RunStatus::Done);
        assert!(actions.len() > 1, "长文本必须分片");
    }

    fn views(actions: &[RenderAction]) -> Vec<&View> {
        actions
            .iter()
            .map(|a| match a {
                RenderAction::Send(v) | RenderAction::Edit(v) => v,
                RenderAction::None => panic!("finish 不该返回 None"),
            })
            .collect()
    }

    /// 2026-12-14 事故回归：几十条工具轨迹 + 长正文。
    ///
    /// 旧实现把**全部**工具行塞进首片，正文预算却固定 `max_text - 512`，
    /// 首片实测 ≈ 5500 字 → Telegram 400 `message is too long` →
    /// 整条回复变成"没能送到"。现在每片都必须落在通道预算内。
    #[test]
    fn final_shards_fit_channel_limit_with_many_tools() {
        let mut r = TurnRenderer::new(Caps { max_text: 4096, ..caps() });
        for i in 0..40 {
            let call = CallId(format!("c{i}"));
            r.push(RenderEvent::Stream(StreamEvent::ToolStarted {
                call: call.clone(),
                name: "http".into(),
                preview: "{\"body\":{\"actions\":[{\"action\":\"climate.set_hvac_mode\",\"data\":{}}".into(),
            }));
            r.push(RenderEvent::Stream(StreamEvent::ToolFinished {
                call,
                ok: true,
                preview: "{\"ok\":true}".into(),
            }));
        }
        r.replace_text("长结论。".repeat(800));
        let actions = r.finish(RunStatus::Done);
        let vs = views(&actions);
        assert!(vs.len() > 1, "长正文应分片");
        let limit = r.soft_limit();
        for v in &vs {
            let used = blocks_units(&v.blocks);
            assert!(used <= limit + 32, "单片超预算: {used} > {limit}");
        }
        // 工具轨迹有界，且没有把正文挤掉
        let first = vs[0];
        let tool_lines = first
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::ToolCall { .. }))
            .count();
        assert!(tool_lines <= MAX_FINAL_TOOL_LINES, "终稿工具行应封顶: {tool_lines}");
        assert!(
            first.blocks.iter().any(|b| matches!(b, Block::Paragraph(t) if t.contains("长结论"))),
            "首片必须还有正文"
        );
    }

    /// 长度按 UTF-16 码元计：一个 emoji 占 2，按 `char` 数会低估一倍。
    #[test]
    fn emoji_counts_as_two_units() {
        let mut r = TurnRenderer::new(Caps { max_text: 2000, ..caps() });
        r.replace_text("😀".repeat(1900));
        let actions = r.finish(RunStatus::Done);
        let vs = views(&actions);
        assert!(vs.len() >= 3, "3800 码元 / 1600 预算 至少 3 片，实际 {}", vs.len());
        let limit = r.soft_limit();
        for v in &vs {
            assert!(blocks_units(&v.blocks) <= limit + 32);
        }
    }
}
