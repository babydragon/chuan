//! 会话运行时：按会话并发，支持指令与取消。
//!
//! - 同一会话内串行（一把异步锁），跨会话并发；
//! - 每次 run 注册一个取消令牌，`/cancel` 才能打到运行中的任务；
//! - `/new` 通过 epoch 轮换会话 id，旧账本保留。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::channel::{Channel, ChannelError, Inbound, InboundKind};
use crate::driver::{EventSink, TurnDriver};
use crate::env::ExecutionEnv;
use crate::ids::{ApprovalId, CallId, ChannelId, ConversationId, MsgRef, RunId, now_ms};
use crate::effect::EffectClass;
use crate::event::{EventKind, NewEvent};
use crate::record::{NewApproval, ToolCallRecord};
use crate::identity::{ActorRole, Directory};
use crate::render::{ActionOutcome, TurnRenderer, apply_action};
use crate::runner::{ApprovalGate, RunRequest, Runner};
use crate::store::Store;
use crate::tool::Workspace;
use crate::tool_registry::ToolRegistry;
use crate::view::{Block, RenderAction, RenderEvent, Renderer, RunStatus, View};

/// 审批等待上限：到点按拒绝处理，避免 run 永远挂着。
const APPROVAL_TTL_S: u64 = 300;

/// 1000 → `1.0k`。用量只求量级，不追求精确到个位。
fn short_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// 已知指令（与 `telegram::command_specs` 保持一致；漏一个就只是"未知指令"提示，不会误执行）。
fn is_known_command(name: &str) -> bool {
    matches!(
        name,
        "start"
            | "help"
            | "new"
            | "cancel"
            | "status"
            | "usage"
            | "prompt"
            | "agents"
            | "tasks"
            | "facts"
            | "reminders"
            | "forget"
            | "curate"
            | "approve"
            | "deny"
    )
}

/// `/curate` 触发的整理指令（SOP 文本）。不在 Rust 里做语义相似判断——
/// 由模型读 `memory_list` 后决定哪些条目同主题、如何合并。
const CURATE_PROMPT: &str = "\
整理长期记忆（回顾、去重、合并，必要时提升为家庭记忆）。

步骤：
1. 先调用 `memory_list` 查看全部可整理的记忆（含完整编号与范围：家庭 / 个人）。
2. 找出同一主体、同一主题或新旧覆盖关系的重复/碎片条目，逐组整理。
3. 每组用一次 `remember(subject, predicate, value, scope, replaces=[旧编号…])` 写入合并后的结论，
   并原子替换旧条目。
4. 完成后只做简短汇报：整理前多少条、整理后多少条、合并了哪些组、有没有把个人记忆提升为家庭。

要求：
- 只合并语义相同或同一主题的内容；不同主题不要硬并。
- 保留具体数字、日期、实体编号、路径、阈值、限制条件、例外与恢复条件；不要编造原文没有的信息。
- 新旧结论冲突时以最新的为准，写清从什么时候起生效、取代了什么；不要把已经过期的规则继续写成当前规则。
- 家庭共享的内容写 `scope=family`；只跟当前用户有关的写 `scope=user`。
  原来在个人范围、但内容对全家都有用的，可以提升为 `family`；不要把家庭记忆降为个人。
- 拿不准、边界不清或没有明确合并收益的条目不要动。
- 除 `memory_list` / `remember` 外不要调用其他工具，不要改动无关内容。";

/// `/ws/demo 里那个脚本…` 不是指令，是路径。
///
/// 只按"首字符是 /"判断会把所有以绝对路径开头的话都吞掉（真实事故：
/// `/ws/demo` 被当成未知指令，用户以为机器人坏了）。
fn looks_like_path(name: &str) -> bool {
    name.contains('/') || name.starts_with('~')
}

/// 单行截断：列表里只显示第一行，避免多行内容把 /reminders 刷屏。
fn truncate_line(s: &str, n: usize) -> String {
    let one: String = s.lines().next().unwrap_or("").chars().take(n).collect();
    one
}

/// 按字符切成不超过 `n` 的片段（Telegram 单条上限 4096，留出格式余量）。
fn shard_text(s: &str, n: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if cur.chars().count() >= n {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 缓存命中率后缀。服务商不上报（`cache_hit_tokens == 0`）时整段省略：
/// 不写"0%"——那会把"没上报"误读成"完全没命中"。
fn cache_suffix(u: &crate::record::UsageTotal) -> String {
    match u.cache_hit_rate() {
        Some(rate) if u.cache_hit_tokens > 0 => format!(
            " · 缓存命中 {:.1}%（{}/{}）",
            rate * 100.0,
            short_tokens(u.cache_hit_tokens),
            short_tokens(u.prompt_tokens)
        ),
        _ => String::new(),
    }
}

/// `/usage` 的一行。`cost_est` 为 0 时明说未配价目，别让人以为是免费；
/// `limit > 0` 时把额度一起写出来，省得再去翻配置。
fn usage_line(label: &str, u: &crate::record::UsageTotal, limit: u64) -> String {
    let money = if u.cost_est > 0.0 {
        format!("¥{:.4}", u.cost_est)
    } else {
        crate::copy::MONEY_UNKNOWN.to_owned()
    };
    let quota = if limit > 0 {
        format!(" · 额度 {}/{}", short_tokens(u.tokens()), short_tokens(limit))
    } else {
        String::new()
    };
    // 次数与平均输入：命中率高低要跟它们一起看——同样的命中率，
    // "20 次 × 2k" 和 "3 次 × 60k" 是完全不同的两种用法。
    let calls = if u.requests > 0 {
        format!(
            " · {} 次 · 均 {} 输入",
            u.requests,
            short_tokens(u.avg_prompt())
        )
    } else {
        String::new()
    };
    format!(
        "{label}：{} 输入 / {} 输出 · {money}{quota}{}{calls}",
        short_tokens(u.prompt_tokens),
        short_tokens(u.completion_tokens),
        cache_suffix(u)
    )
}

/// 按模型拆的行（只有多模型时才展示）：命中率跨模型不可比，必须分开看。
fn model_usage_line(model: &str, u: &crate::record::UsageTotal) -> String {
    format!(
        "· {model}：{} 输入 / {} 输出{}",
        short_tokens(u.prompt_tokens),
        short_tokens(u.completion_tokens),
        cache_suffix(u)
    )
}

#[derive(Clone)]
pub struct ActorConfig {
    pub model: String,
    /// 每轮注入的 system 指令（身份/语言/工具规矩）。
    pub system_prompt: String,
    /// 长期记忆最多注入多少条（默认 1000；超限时按"最近 N 条"截断，
    /// 更聪明的筛选见 docs/MEMORY-RANK.md，暂未实现）。
    pub memory_inject_limit: usize,
    pub max_turns: u32,
    pub wall_clock_ms: u64,
    pub workspace_root: String,
    /// 审批策略：按执行域判定，`extra_tools` 可额外加严
    pub policy: crate::policy::ApprovalPolicy,
    /// 上下文预算（token，已按模型窗口算好）
    pub context_budget_tokens: usize,
    /// 模型窗口（token，0 = 未知）。只用于把"这一轮用了多少"换算成百分比。
    pub context_window: u64,
    /// 并发车道（D11）。所有 run 共享同一组信号量。
    pub lanes: crate::lanes::Lanes,
    /// 子 agent 闸门与默认预算（D19/D20）
    pub agents: crate::agent::AgentLimits,
    /// token 预算（0 = 不限）。超限在 run 入口与 spawn 前直接拒绝。
    pub budget: crate::budget::BudgetLimits,
    /// 可热加载的角色目录（`[agents] roles_dir`）。`None` = 只有配置文件里的角色。
    pub roles: Option<Arc<dyn crate::agent::RoleSource>>,
    /// 技能目录（内核不解析格式，只取一段文本）
    pub skill_source: Option<Arc<dyn crate::retriever::SkillSource>>,
    /// 工具目录（MCP 等外部工具清单），同样只取一段文本
    pub tool_source: Option<Arc<dyn crate::retriever::SkillSource>>,
    /// 沉淀技能时注入给模型的指令（SOP 交给应用层配置，内核只负责触发）
    pub distill_prompt: String,
    /// 本地时区偏移（分钟，东八区=480）。定时任务只支持固定偏移，不做 DST。
    pub tz_offset_min: i32,
    /// 宿主机路径布局（由应用层按实际配置生成）。模型看不到这些路径，
    /// 但需要能回答"key/配置/技能该放哪"。
    pub host_paths: Option<String>,
    /// 是否把图片作为多模态内容发给模型（会把图上传给模型厂商，默认关）
    pub vision: bool,
    /// 代理说明（有代理时注入；固定内容，避免模型把地址写死进技能）
    pub proxy_hint: Option<String>,
    /// 身份表：channel+addr → user。单用户时只有一条绑定。
    pub identity: Arc<Directory>,
    /// 命令条目的安装/删除（D31）：内核只负责"批准之后调用"，文件布局与 TOML 由应用层提供。
    /// `None` = 当前应用不支持命令条目（提案会被明确拒绝）。
    pub commands: Option<Arc<dyn crate::tool::CommandAdmin>>,
}

/// 被挡形状的计数表：`tool|domain` → (窗口起点, 次数, 是否已通知)。
type BlockedShapes = Arc<Mutex<HashMap<String, (i64, u32, bool)>>>;

pub struct ConversationActor<S: Store, D: TurnDriver> {
    pub store: Arc<S>,
    pub driver: Arc<D>,
    pub tools: Arc<ToolRegistry>,
    pub env: Arc<dyn ExecutionEnv>,
    /// 通道表：`ChannelId` → 实现。多通道并存时按 `Inbound.channel` 路由。
    pub channels: std::collections::HashMap<String, Arc<dyn Channel>>,
    /// 找不到通道时的兜底（老提醒里可能写着已下线的通道）
    pub default_channel: String,
    pub cfg: ActorConfig,
    /// 检索端口（D9）。facts 现在全量注入，这里暂时闲置；
    /// 留给知识库检索复用（KB 的工具层目前各自持有 retriever）。
    #[allow(dead_code)]
    retriever: Option<Arc<dyn crate::retriever::Retriever>>,
    runs: Arc<Mutex<HashMap<String, CancellationToken>>>,
    approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// 子会话序号：`sub:<parent>#<n>`（按父会话单调递增）
    agent_seq: Arc<Mutex<HashMap<String, u32>>>,
    /// 每个 run 当前派出的子 agent 数（名额闸门）
    agent_slots: Arc<Mutex<HashMap<String, usize>>>,
    /// 运行中的子 agent：child_conv → 现场
    agents_running: Arc<Mutex<HashMap<String, RunningAgent>>>,
    /// 最近一次前台活动的时刻（后台任务据此让路）
    last_active: Arc<Mutex<i64>>,
    /// 当前的 typing 令牌：`/cancel` 要能立刻停掉"正在输入"
    typing: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// 子 agent 的实时进度：child_conv → "第 3 轮 · 执行 web_fetch"
    agent_progress: Arc<Mutex<HashMap<String, String>>>,
    /// 运行中的后台任务：task_id → 取消令牌
    bg_running: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// 由"后台任务完成"唤醒的 run id：这些 run 再派的任务完成后不再唤醒，避免链式。
    resume_runs: Arc<Mutex<std::collections::HashSet<String>>>,
    /// 后台任务编号
    bg_seq: Arc<Mutex<u64>>,
    /// 未授权提示的节流：`{channel}:{addr}` → 上次提示时刻（每小时最多一次）
    unauth_notice: Arc<Mutex<HashMap<String, i64>>>,
    /// 待审批：会话键 → approval id（短码 `1`/`2` 用它定位）
    pending_approval: Arc<Mutex<HashMap<String, String>>>,
    /// 只发了媒体、还没说要做什么：会话键 → (时刻, 附件)。微信图片没有 caption（D29）
    pending_media: Arc<Mutex<HashMap<String, (i64, Vec<crate::Attachment>)>>>,
    /// 已经通知过主人的提案指纹（name:hash）：避免每轮都重发同一条提案
    proposal_seen: Arc<Mutex<std::collections::HashSet<String>>>,
    /// 家人被挡的"形状"计数：`tool|domain` → (窗口起点, 次数, 是否已通知)。
    /// 只在内存里：重启后重新计数，宁可少通知一次也不要写一堆账本噪声。
    blocked_shapes: BlockedShapes,
    /// 已经通知过 owner 的"家人建的模型形态提醒"（reminder doc id）：只通知一次
    notified_reminders: Arc<Mutex<std::collections::HashSet<String>>>,
    /// 已经报过的"定时任务需要审批"：`conv|tool`，避免一条任务反复刷屏
    notified_scheduled_asks: Arc<Mutex<std::collections::HashSet<String>>>,
}


/// 从任务表里挑出"已完成但还没上报"的任务，拼一段交给父 agent 的合成消息。
///
/// 返回 `(要标记为已上报的 id, 消息)`；没有可上报的就 `None`。
fn resume_brief(
    docs: &[crate::record::Doc],
    chat: &str,
) -> Option<(Vec<String>, String)> {
    fn clip(s: &str, n: usize) -> String {
        let t: String = s.chars().take(n).collect();
        if s.chars().count() > n { format!("{t}…") } else { t }
    }
    let done: Vec<&crate::record::Doc> = docs
        .iter()
        .filter(|d| d.payload["chat"].as_str() == Some(chat))
        .filter(|d| d.payload["reported"] != serde_json::Value::Bool(true))
        .filter(|d| {
            !matches!(
                d.payload["status"].as_str(),
                Some("pending") | Some("running")
            )
        })
        .collect();
    if done.is_empty() {
        return None;
    }
    let mut out = String::from(
        "（后台任务已结束）下面这些任务是你之前派给子 agent 的，现在都跑完了。\n\
         请对照当时的计划收尾：合并/核对产物，该继续就继续；不需要继续就向用户汇报结果。\n\
         不要重复已完成的工作；除非确有必要，不要再派新的后台任务。\n",
    );
    for d in &done {
        let id = &d.id.0;
        let status = d.payload["status"].as_str().unwrap_or("?");
        out.push_str(&format!("\n- {id} · {status}\n"));
        if let Some(t) = d.payload["text"].as_str() {
            out.push_str(&format!("  原任务：{}\n", clip(t, 300)));
        }
        if let Some(r) = d.payload.get("result") {
            if let Some(s) = r["summary"].as_str() {
                out.push_str(&format!("  结论：{}\n", clip(s, 1500)));
            }
            if let Some(e) = r["error"].as_str() {
                out.push_str(&format!("  错误：{}\n", clip(e, 500)));
                out.push_str(
                    "  处理建议：先判断是资源不足（轮次 / token）、超时、还是数据问题；\
                     **不要原样重派**。资源问题就拆小、或让它用脚本处理数据、只回结论。\n",
                );
            }
            if let Some(pa) = r["pending_actions"].as_array() {
                let items: Vec<&str> = pa.iter().filter_map(|v| v.as_str()).collect();
                if !items.is_empty() {
                    out.push_str("  待你执行：\n");
                    for it in items {
                        out.push_str(&format!("    - {it}\n"));
                    }
                }
            }
            if let Some(cc) = r["child_conv"].as_str() {
                out.push_str(&format!("  详情：{cc}（/agents show）\n"));
            }
        }
        // 一批很多任务时别把上下文撑爆：剩下的让父 agent 用 /tasks 查
        if out.chars().count() > 8_000 {
            out.push_str("\n……（其余任务的结论见 `/tasks`）\n");
            break;
        }
    }
    Some((done.iter().map(|d| d.id.0.clone()).collect(), out))
}


/// 卡住判定的窗口：模型阶段 180s，**工具执行期间放宽到 30 分钟**。
///
/// 工具在跑的时候模型不会吐事件；前台 `delegate` 动辄十几分钟，按 180s 判会把父 run 一起杀掉。
/// 每个工具自己有超时（exec / http），delegate 还有子 agent 的墙钟，所以放宽不会失去兜底。
fn stall_limit(tool_in_flight: bool) -> std::time::Duration {
    if tool_in_flight {
        std::time::Duration::from_secs(30 * 60)
    } else {
        std::time::Duration::from_secs(180)
    }
}

/// 唤醒的目标：`(channel, addr)`。
///
/// 注意 `task.payload.chat` 只存**地址**（`81865154`），不带通道前缀；
/// 通道要从未截断的 `conv`（`telegram:81865154:22`）里取。
/// 早期把它当成 `channel:addr` 解析，导致 addr 永远为空、唤醒静默不触发。
fn wake_target(chat: &str, conv: &str) -> Option<(String, String)> {
    let channel = conv.split(':').next().unwrap_or_default().trim();
    let addr = chat.trim();
    if channel.is_empty() || addr.is_empty() {
        return None;
    }
    Some((channel.to_owned(), addr.to_owned()))
}

/// 还能不能唤醒：同一 chat 有排队的（pending）或**真在跑**（在 `running` 集合里）就不唤醒。
///
/// 注意不能用 doc 的 `status == "running"` 判断——进程被杀后那条 doc 会永远停在 running，
/// 把之后所有的唤醒都堵住。
fn wake_blocked(
    docs: &[crate::record::Doc],
    running: &std::collections::HashSet<String>,
    chat: &str,
) -> bool {
    docs.iter().any(|d| {
        d.payload["chat"].as_str() == Some(chat)
            && (d.payload["status"].as_str() == Some("pending") || running.contains(&d.id.0))
    })
}

/// 从任务 doc 里挑下一条要跑的：**先派的先跑**。
///
/// `list_docs` 按 `valid_from DESC` 返回（新建/改过的在前），直接 `find` 会变成 LIFO——
/// 同时派两个子任务时后派的先跑，跟"派活队列"的直觉相反。这里按 `created_at` 升序；
/// 同一毫秒用 id 兜底（id 里带毫秒与序号）。
fn pick_pending(docs: &[crate::record::Doc]) -> Option<&crate::record::Doc> {
    docs.iter()
        .filter(|d| d.payload["status"] == "pending")
        .min_by_key(|d| (d.payload["created_at"].as_i64().unwrap_or(0), d.id.0.clone()))
}

impl<S: Store, D: TurnDriver> Clone for ConversationActor<S, D> {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            driver: Arc::clone(&self.driver),
            tools: Arc::clone(&self.tools),
            env: Arc::clone(&self.env),
            channels: self.channels.clone(),
            default_channel: self.default_channel.clone(),
            cfg: self.cfg.clone(),
            retriever: self.retriever.clone(),
            runs: Arc::clone(&self.runs),
            approvals: Arc::clone(&self.approvals),
            locks: Arc::clone(&self.locks),
            agent_seq: Arc::clone(&self.agent_seq),
            agent_slots: Arc::clone(&self.agent_slots),
            agents_running: Arc::clone(&self.agents_running),
            resume_runs: Arc::clone(&self.resume_runs),
            last_active: Arc::clone(&self.last_active),
            typing: Arc::clone(&self.typing),
            agent_progress: Arc::clone(&self.agent_progress),
            bg_running: Arc::clone(&self.bg_running),
            bg_seq: Arc::clone(&self.bg_seq),
            unauth_notice: Arc::clone(&self.unauth_notice),
            pending_approval: Arc::clone(&self.pending_approval),
            pending_media: Arc::clone(&self.pending_media),
            proposal_seen: Arc::clone(&self.proposal_seen),
            blocked_shapes: Arc::clone(&self.blocked_shapes),
            notified_reminders: Arc::clone(&self.notified_reminders),
            notified_scheduled_asks: Arc::clone(&self.notified_scheduled_asks),
        }
    }
}

/// 一次 run 的执行现场：**任何**退出路径（含 `?` 早退、panic）都必须清理。
///
/// 之前清理写在函数末尾，被 429 的 `?` 跳过，导致：typing 循环继续每 4s 发一次
/// `sendChatAction`（看起来永远"正在输入"），`runs` 里留着一个死 token（`/status`
/// 一直说"运行中"，`/cancel` 取消的是空气）。
struct RunScope {
    runs: Arc<Mutex<HashMap<String, CancellationToken>>>,
    typing_map: Arc<Mutex<HashMap<String, CancellationToken>>>,
    conversation: String,
    typing: CancellationToken,
    typing_task: Option<tokio::task::JoinHandle<()>>,
}

impl RunScope {
    /// 正常收尾：先停 typing 并等它退出，避免脱离任务多活一拍
    async fn shutdown(&mut self) {
        self.typing.cancel();
        if let Some(t) = self.typing_task.take() {
            let _ = t.await;
        }
    }
}

impl Drop for RunScope {
    fn drop(&mut self) {
        self.typing.cancel();
        self.runs.lock().unwrap().remove(&self.conversation);
        self.typing_map.lock().unwrap().remove(&self.conversation);
        // JoinHandle 直接丢弃 = detach；typing 任务会在 stop.cancelled() 处自行退出
    }
}

/// 子 agent 的运行期登记：**Drop 时摘除**。
///
/// 以前在 `runner.run(..).await` 之后手动 remove。父 run 被取消（或工具 future 被丢弃）时
/// 那一步永远走不到，`/agents` 里就留一条"跑了 24 分钟"的幽灵记录，
/// `/agents cancel` 取消的也是一个已经没有执行者的令牌。与 `RunScope` 同理，用 Drop 兜住。
struct AgentScope {
    running: Arc<Mutex<HashMap<String, RunningAgent>>>,
    progress: Arc<Mutex<HashMap<String, String>>>,
    key: String,
}

/// "唤醒 run" 的登记：Drop 时摘除，集合不会随时间无限增长。
struct ResumeMark {
    set: Arc<Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl Drop for ResumeMark {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.key);
    }
}

impl Drop for AgentScope {
    fn drop(&mut self) {
        self.running.lock().unwrap().remove(&self.key);
        self.progress.lock().unwrap().remove(&self.key);
    }
}

/// 状态反应的四个 emoji（D24）。都在 Telegram 的 73 个白名单内；
/// ⏳/✅/❌ 不在白名单，用了会被 400 REACTION_INVALID 拒掉。
const EMOJI_QUEUED: &str = "😐";
const EMOJI_RUNNING: &str = "👀";
const EMOJI_OK: &str = "👍";
const EMOJI_FAIL: &str = "👎";

/// 一轮 run 的结局，只用于决定状态反应。`Cancelled` 是清空而不是失败：
/// 用户主动取消既不是成功也不是失败。
enum RunEnd {
    Done,
    Failed,
    Cancelled,
    /// 被治理挡住（D30）：已经回过人话，不算出错。
    Blocked,
}

impl RunEnd {
    fn label(self) -> &'static str {
        match self {
            RunEnd::Done => "完成",
            RunEnd::Failed => "失败",
            RunEnd::Cancelled => "被取消",
            RunEnd::Blocked => "被权限挡住",
        }
    }
}

/// 终稿重发预算：run 已经结束，等满 retry_after 不会拖累 run（与流式刷新不同）。
/// `Permission`（改能力面）的存活时间：几小时内回来批都还有意义。
/// `Confirm`（这一次动作）仍是短 TTL——过去那一下过期就不该再执行。
const PERMISSION_TTL_S: u64 = 86_400;

const FINAL_ATTEMPTS: usize = 8;
const FINAL_WAIT_CAP_MS: u64 = 60_000;
/// 终稿总等待预算：超过这个时间就认输，排一条"回复没能送到"的补发提示。
const FINAL_TOTAL_MS: u64 = 90_000;

/// 普通提示（命令回复、错误说明）的重试：比终稿短，别让一条提示堵住后面的消息。
const REPLY_ATTEMPTS: usize = 3;
const REPLY_BUDGET_MS: u64 = 20_000;
const REPLY_WAIT_CAP_MS: u64 = 10_000;

impl<S: Store, D: TurnDriver> ConversationActor<S, D> {
    /// 历史预算 = 总预算 − system − 工具 schema − 输出/当前消息预留。
    ///
    /// 以前只扣历史、不扣 system 与工具定义，长对话很容易顶到模型窗口；
    /// 中文按"1 字 ≈ 1 token"计（见 `context::estimate_tokens`），不再按英文的 3 字符折算。
    fn history_budget_tokens(&self, system: &str) -> usize {
        let tools: usize = self
            .tools
            .specs()
            .iter()
            .map(|s| {
                crate::context::estimate_tokens(&s.description)
                    + crate::context::estimate_tokens(&s.parameters.to_string())
                    + 4
            })
            .sum();
        let reserve = crate::context::estimate_tokens(system) + tools + 1024;
        self.cfg.context_budget_tokens.saturating_sub(reserve).max(1_000)
    }

    /// 终稿要送达：失败时按窗口退避重发，总预算内仍不行才放弃。
    ///
    /// 和流式过程中的"这一拍"不同，终稿是**用户唯一会读到的内容**，
    /// 值得多等一会儿；但也不能无限等——超时后由调用方排一条"没送到"的提示。
    async fn apply_final(
        &self,
        ch: &dyn Channel,
        conversation: &str,
        renderer: &mut TurnRenderer,
        action: RenderAction,
    ) -> bool {
        let mut waited = 0u64;
        for attempt in 1..=FINAL_ATTEMPTS {
            match apply_action(ch, conversation, renderer, action.clone()).await {
                Ok(ActionOutcome::Done) => return true,
                Ok(ActionOutcome::Deferred { retry_after_ms })
                | Err(ChannelError::RateLimited { retry_after_ms }) => {
                    let wait = (retry_after_ms as u64).min(FINAL_WAIT_CAP_MS);
                    if !self.final_wait(attempt, wait, &mut waited).await {
                        return false;
                    }
                }
                Err(e) if e.is_transient() => {
                    let wait = (e.retry_hint_ms().unwrap_or(1_000) as u64).min(FINAL_WAIT_CAP_MS);
                    if !self.final_wait(attempt, wait, &mut waited).await {
                        return false;
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "终稿发送失败（不可重试）");
                    return false;
                }
            }
        }
        false
    }

    /// 终稿重试的等待；返回 `false` 表示预算用尽，放弃。
    async fn final_wait(&self, attempt: usize, wait: u64, waited: &mut u64) -> bool {
        if attempt >= FINAL_ATTEMPTS || *waited + wait > FINAL_TOTAL_MS {
            tracing::error!(attempt, waited = *waited, "终稿仍未能送达，放弃");
            return false;
        }
        tracing::warn!(attempt, wait, "终稿发送失败，等窗口后重发");
        *waited += wait;
        tokio::time::sleep(Duration::from_millis(wait)).await;
        true
    }
}

impl<S: Store, D: TurnDriver> ConversationActor<S, D> {
    /// 单通道便捷构造（测试与单通道部署用）。
    pub fn new(
        store: Arc<S>,
        driver: Arc<D>,
        tools: Arc<ToolRegistry>,
        env: Arc<dyn ExecutionEnv>,
        channel: Arc<dyn Channel>,
        cfg: ActorConfig,
        retriever: Option<Arc<dyn crate::retriever::Retriever>>,
    ) -> Self {
        Self::with_channels(store, driver, tools, env, vec![channel], cfg, retriever)
    }

    /// 多通道并存：第一个是默认通道。
    pub fn with_channels(
        store: Arc<S>,
        driver: Arc<D>,
        tools: Arc<ToolRegistry>,
        env: Arc<dyn ExecutionEnv>,
        channels: Vec<Arc<dyn Channel>>,
        cfg: ActorConfig,
        retriever: Option<Arc<dyn crate::retriever::Retriever>>,
    ) -> Self {
        let mut map: std::collections::HashMap<String, Arc<dyn Channel>> =
            std::collections::HashMap::new();
        let mut default_channel = String::new();
        for (i, c) in channels.into_iter().enumerate() {
            if i == 0 {
                default_channel = c.id().0.clone();
            }
            map.insert(c.id().0.clone(), c);
        }
        assert!(!default_channel.is_empty(), "至少需要一个通道");
        Self {
            store,
            driver,
            tools,
            env,
            channels: map,
            default_channel,
            cfg,
            retriever,
            runs: Arc::new(Mutex::new(HashMap::new())),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            locks: Arc::new(Mutex::new(HashMap::new())),
            agent_seq: Arc::new(Mutex::new(HashMap::new())),
            agent_slots: Arc::new(Mutex::new(HashMap::new())),
            agents_running: Arc::new(Mutex::new(HashMap::new())),
            resume_runs: Arc::new(Mutex::new(std::collections::HashSet::new())),
            last_active: Arc::new(Mutex::new(now_ms())),
            typing: Arc::new(Mutex::new(HashMap::new())),
            agent_progress: Arc::new(Mutex::new(HashMap::new())),
            bg_running: Arc::new(Mutex::new(HashMap::new())),
            bg_seq: Arc::new(Mutex::new(0)),
            unauth_notice: Arc::new(Mutex::new(HashMap::new())),
            pending_approval: Arc::new(Mutex::new(HashMap::new())),
            pending_media: Arc::new(Mutex::new(HashMap::new())),
            proposal_seen: Arc::new(Mutex::new(std::collections::HashSet::new())),
            blocked_shapes: Arc::new(Mutex::new(HashMap::new())),
            notified_reminders: Arc::new(Mutex::new(std::collections::HashSet::new())),
            notified_scheduled_asks: Arc::new(Mutex::new(std::collections::HashSet::new())),
        }
    }

    pub async fn run(
        self: Arc<Self>,
        mut inbound: mpsc::Receiver<Inbound>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        // 重启收尾：上次 running 的后台任务只通知、不重跑（D4）。
        let resumed = self.resume_agent_tasks().await;
        if resumed > 0 {
            tracing::warn!(tasks = resumed, "后台任务被重启打断，已通知主人");
        }
        let mut tasks = tokio::task::JoinSet::new();
        // 启动先补发：进程被杀之前排下的"没送到"提示，现在通道已经能用了。
        self.drain_notices(None).await;
        // 每两分钟扫一次补发队列；通道长时间抽风时，用户也能在几分钟内看到一句解释。
        let mut notice_tick = tokio::time::interval(Duration::from_secs(120));
        notice_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 每个会话的"在跑 + 排队"计数。只在 `run()` 里维护：入站全从这里进，
        // 拿它判"是不是排队"比看 `runs` 可靠（`runs` 要等拿到锁才写入，同批消息会漏判）。
        let mut inflight: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicUsize>> =
            std::collections::HashMap::new();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = notice_tick.tick() => { self.drain_notices(None).await; }
                msg = inbound.recv() => {
                    let Some(mut inb) = msg else { break };
                    // 先补发这个会话的旧提示：让用户在等新回复之前就知道上一次出了什么事。
                    self.drain_notices(Some((&inb.channel.0, &inb.conversation))).await;
                    // 只有"人在说话"才算前台活动。查状态、取消这类指令不该把后台任务饿死
                    // （真实事故：用户每分钟 /tasks 一次，任务一直 pending）。
                    // 授权只认 `[identity]` 绑定（D26）：一人多账号 / 多人都是多条绑定，
                    // 未绑定一律不处理，并回一句"未授权"（每小时最多一次，防刷屏）。
                    // 身份表为空 = 没配置身份（内核保持中立，空表不做拦截）；应用层在启动时拒绝空表。
                    if !self.cfg.identity.users.is_empty()
                        && self
                            .cfg
                            .identity
                            .lookup(&inb.channel.0, &inb.actor)
                            .is_none()
                    {
                        self.notice_unauthorized(&inb).await;
                        continue;
                    }
                    // 短码审批：`1`/`2` 直接决定本会话的待审批（微信没有按钮，D28）
                    if self.try_short_approval(&inb).await {
                        continue;
                    }
                    // 只有附件、没有文字：先收着等指令（D29）。
                    // 微信的图片没有 caption，直接跑模型只会让它"自由发挥"。
                    if Self::is_bare_media(&inb) {
                        self.stash_media(&inb).await;
                        continue;
                    }
                    self.merge_pending_media(&mut inb);
                    if inb.kind == InboundKind::Text {
                        *self.last_active.lock().unwrap() = crate::ids::now_ms();
                    }
                    if inb.kind == InboundKind::Command {
                        // 以 `/` 开头但其实是路径的消息，按普通文本处理。
                        if let Some(t) = inb.text.as_deref() {
                            let first = t.trim().trim_start_matches('/');
                            let name = first.split_whitespace().next().unwrap_or("");
                            if !is_known_command(name) && looks_like_path(name) {
                                inb.kind = InboundKind::Text;
                            }
                        }
                    }
                    if inb.kind == InboundKind::Command {
                        if let Err(e) = self.handle_command(inb).await {
                            tracing::warn!(error = %e, "command failed");
                        }
                    } else if inb.kind == InboundKind::Callback {
                        self.handle_callback(inb).await;
                    } else {
                        // 会话里已经有别的 run（在跑或排队）→ 这条要等锁。
                        // 先把"未开始"标出来，否则界面上只看到上一条在动（D24）。
                        let counter = Arc::clone(
                            inflight
                                .entry(inb.conversation.clone())
                                .or_insert_with(|| Arc::new(std::sync::atomic::AtomicUsize::new(0))),
                        );
                        let ahead = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if ahead > 0 {
                            let me = Arc::clone(&self);
                            let ch = self.channel_for(&inb.channel);
                            let conv = inb.conversation.clone();
                            let m = inb.msg.clone();
                            tokio::spawn(async move {
                                me.mark(&*ch, &conv, m.as_ref(), EMOJI_QUEUED).await;
                            });
                        }
                        let me = Arc::clone(&self);
                        let done = Arc::clone(&counter);
                        tasks.spawn(async move {
                            let r = me.handle_run(inb).await;
                            done.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            if let Err(e) = r {
                                tracing::warn!(error = %e, "run failed");
                            }
                        });
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }

        // 关停：取消所有进行中的 run，并等任务收尾（避免半写状态）
        for (_, t) in self.runs.lock().unwrap().iter() {
            t.cancel();
        }
        while tasks.join_next().await.is_some() {}
        Ok(())
    }

    /// 按 `ChannelId` 取通道；找不到回落到默认通道（并留一条 warn）。
    pub fn channel_for(&self, id: &ChannelId) -> Arc<dyn Channel> {
        if let Some(c) = self.channels.get(&id.0) {
            return Arc::clone(c);
        }
        tracing::warn!(channel = %id.0, default = %self.default_channel, "未注册的通道，回落到默认");
        Arc::clone(
            self.channels
                .get(&self.default_channel)
                .expect("至少有一个通道"),
        )
    }

    /// 同一会话的键：**通道 + 地址**。两个人同名地址（如都是 "1000"）不会互相抢锁。
    fn conv_key(inb: &Inbound) -> String {
        format!("{}:{}", inb.channel.0, inb.conversation)
    }

    fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.locks
                .lock()
                .unwrap()
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// 生效的角色：配置文件里的优先，目录里的补充（同名不覆盖，避免"改配置不生效"）。
    fn effective_roles(&self) -> HashMap<String, crate::agent::RoleSpec> {
        let mut map = self.cfg.agents.roles.clone();
        if let Some(src) = &self.cfg.roles {
            for (name, spec) in src.all() {
                map.entry(name).or_insert(spec);
            }
        }
        map
    }

    /// 本会话有没有子 agent 在跑（给状态行用）。
    fn child_status(&self, parent_conv: &str) -> Option<String> {
        let now = now_ms();
        self.agents_running
            .lock()
            .unwrap()
            .values()
            .find(|a| a.parent_conv == parent_conv)
            .map(|a| {
                let secs = now.saturating_sub(a.started_ms) / 1000;
                let head = a.task.lines().next().unwrap_or("");
                match self.agent_progress.lock().unwrap().get(parent_conv).cloned() {
                    Some(p) => format!("🤖 子 agent 运行中 · {secs}s · {p} · {head}"),
                    None => format!("🤖 子 agent 运行中 · {secs}s · {head}"),
                }
            })
    }

    /// 角色目录：让父模型知道自己有几个"小弟"、各能做什么。
    fn roles_catalog(&self) -> String {
        let roles = self.effective_roles();
        if roles.is_empty() {
            return String::new();
        }
        let mut names: Vec<&String> = roles.keys().collect();
        names.sort();
        let mut out = String::from("\n\n可派子 agent 的角色（用 delegate(role=…) 指定）：\n");
        for name in names {
            let r = &roles[name];
            let desc = r.description.as_deref().unwrap_or("（无说明）");
            let tools = r
                .tools
                .as_ref()
                .map(|t| t.join("/"))
                .unwrap_or_else(|| "跟随默认白名单".into());
            out.push_str(&format!("- `{name}`：{desc}（工具：{tools}）\n"));
        }
        out.push_str("不确定用哪个就不填 role。");
        out
    }

    /// 预算闸门：返回 `Some(说明)` 表示已用完。
    ///
    /// 每次 run 入口查一次就够：预算的意义是"别让今天跑飞"，
    /// 不是精确到每一轮；真要精确，P4.3 的 attempts 会补上。
    async fn budget_exceeded(&self) -> Option<String> {
        if self.cfg.budget.unlimited() {
            return None;
        }
        let (day_start, month_start) = crate::budget::windows(crate::ids::now_ms(), self.cfg.tz_offset_min);
        let mut rd = self.store.begin_read().await.ok()?;
        let day = rd.usage_total(day_start).await.ok()?;
        let month = rd.usage_total(month_start).await.ok()?;
        let split = rd.usage_split(day_start).await.unwrap_or_default();
        crate::budget::exceeded(&self.cfg.budget, &day, &month, &split)
    }

    async fn epoch(&self, inb: &Inbound) -> u64 {
        let key = format!("conv.epoch:{}:{}", inb.channel.0, inb.conversation);
        self.store
            .kv_get(&key)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    async fn bump_epoch(&self, inb: &Inbound) -> u64 {
        let next = self.epoch(inb).await + 1;
        let key = format!("conv.epoch:{}:{}", inb.channel.0, inb.conversation);
        if let Err(e) = self.store.kv_set(&key, &next.to_string()).await {
            tracing::warn!(error = %e, "persist epoch failed");
        }
        next
    }

    async fn handle_command(self: &Arc<Self>, inb: Inbound) -> Result<(), ChannelError> {
        let text = inb.text.clone().unwrap_or_default();
        let cmd = text.trim().trim_start_matches('/').split_whitespace().next().unwrap_or("");
        match cmd {
            "start" | "help" => {
                self.reply(
                    &inb.channel.0,
                    &inb.conversation,
                    "可用指令：\n\
                     /new — 开启新会话（保留长期记忆）\n\
                     /cancel — 停掉前台任务与本会话的后台任务\n\
                     /status — 查看状态\n\
                     /facts — 查看长期记忆\n\
                     /curate — 整理长期记忆（合并重复、把适合共享的放进家庭记忆）\n\
                     /reminders — 查看/取消定时任务\n\
                     /usage — 今日 / 最近 3 天 / 最近 7 天 / 本月用量\n\
                     /prompt — 查看实际生效的 system 指令\n\
                     /agents — 查看/取消运行中的子 agent\n\
                     /tasks — 查看/取消后台任务\n\
                     /forget <id> — 删除一条记忆\n\
                     /approve <id> /deny <id> — 无按钮时处理审批\n\
                     /help — 本说明\n\n\
                     直接发消息即可对话；改动过文件的任务终稿会带「沉淀为 Skill」按钮，\
                     要导入外部技能直接说就行（模型会先取 playbook）。",
                )
                .await
            }
            "new" => {
                let e = self.bump_epoch(&inb).await;
                self.reply(&inb.channel.0, &inb.conversation, &format!("已开启新会话（epoch {e}）。之前的记录仍保留。"))
                    .await
            }
            "cancel" => {
                // 统一入口：前台 run 与这个 chat 的后台任务一起停。
                // 以前 /cancel 只认前台，用户对着 pending 的后台任务按 /cancel 会得到
                // "当前没有进行中的任务"，只能再记一遍 /tasks cancel <id>。
                let mut stopped_run = false;
                let key = Self::conv_key(&inb);
                if let Some(t) = self.runs.lock().unwrap().get(&key).cloned() {
                    t.cancel();
                    stopped_run = true;
                    if let Some(typing) =
                        self.typing.lock().unwrap().get(&key).cloned()
                    {
                        typing.cancel();
                    }
                }
                let mut stopped_tasks = 0usize;
                for doc in self.list_tasks().await {
                    let chat = doc.payload["chat"].as_str().unwrap_or_default();
                    if chat != inb.conversation {
                        continue;
                    }
                    match doc.payload["status"].as_str().unwrap_or("") {
                        "pending" => {
                            let mut p = doc.payload.clone();
                            p["status"] = serde_json::json!("cancelled");
                            p["finished_at"] = serde_json::json!(crate::ids::now_ms());
                            self.put_task_doc(
                                &doc.id.0,
                                doc.payload["conv"].as_str().unwrap_or_default(),
                                p,
                                doc.version + 1,
                            )
                            .await;
                            stopped_tasks += 1;
                        }
                        "running" => {
                            if let Some(t) =
                                self.bg_running.lock().unwrap().get(&doc.id.0).cloned()
                            {
                                t.cancel();
                                stopped_tasks += 1;
                            }
                        }
                        _ => {}
                    }
                }
                let msg = match (stopped_run, stopped_tasks) {
                    (false, 0) => "当前没有进行中的任务（前台与后台都空）。".to_owned(),
                    (true, 0) => "已请求取消前台任务。正在进行的模型请求会在这一步结束时停下（通常几秒）；\n\
                                   30 秒内还没有「⏹ 已取消」就再发一次 /cancel。"
                        .to_owned(),
                    (run, n) => {
                        let mut s = String::new();
                        if run {
                            s.push_str("已请求取消前台任务。");
                        }
                        if n > 0 {
                            s.push_str(&format!("已取消 {n} 个后台任务。"));
                        }
                        s
                    }
                };
                self.reply(&inb.channel.0, &inb.conversation, &msg).await
            }
            "approve" | "deny" => {
                let rest = text.trim().split_whitespace().nth(1).unwrap_or("");
                if rest.is_empty() {
                    return self.reply(&inb.channel.0, &inb.conversation, "用法：/approve <id> 或 /deny <id>").await;
                }
                let yes = cmd == "approve";
                // 审批只对 owner（D30 §2）：别的账号回 1 也算"没有批准权"。
                let user_id = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
                if self.cfg.identity.role(&user_id) != ActorRole::Owner {
                    return self
                        .reply(
                            &inb.channel.0,
                            &inb.conversation,
                            crate::copy::NOT_APPROVER,
                        )
                        .await;
                }
                let id = ApprovalId(rest.to_owned());
                let sender = self.approvals.lock().unwrap().remove(rest);
                match sender {
                    Some(tx) => {
                        let _ = self.store.resolve_approval(&id, yes, &user_id).await;
                        let _ = tx.send(yes);
                        self.reply(
                            &inb.channel.0,
                            &inb.conversation,
                            if yes { crate::copy::APPROVED } else { crate::copy::DENIED },
                        )
                        .await
                    }
                    None => {
                        // `Permission` 提案没有在等结果的 run（run 早就以 Blocked 收尾），
                        // 所以这里不能只看内存里的 sender——直接查表。
                        if self.store.approval_info(&id).await.ok().flatten().is_none() {
                            return self
                                .reply(&inb.channel.0, &inb.conversation, crate::copy::APPROVAL_MISSING)
                                .await;
                        }
                        let head = match self.store.resolve_approval(&id, yes, &user_id).await {
                            Err(_) => "审批处理失败（存储不可用）",
                            Ok(crate::record::Resolve::Applied) => {
                                if yes { crate::copy::APPROVED_SHORT } else { crate::copy::DENIED_SHORT }
                            }
                            Ok(crate::record::Resolve::AlreadyResolved) => crate::copy::ALREADY_RESOLVED,
                            Ok(crate::record::Resolve::NotFound) => crate::copy::APPROVAL_MISSING,
                        };
                        let note = self.apply_permission(&id, yes).await.unwrap_or_default();
                        let msg = if note.is_empty() { head.to_owned() } else { format!("{head}\n{note}") };
                        self.reply(&inb.channel.0, &inb.conversation, &msg).await
                    }
                }
            }
            "facts" => {
                let user_id = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
                let docs = self.list_facts(&user_id).await;
                if docs.is_empty() {
                    return self.reply(&inb.channel.0, &inb.conversation, "还没有记住任何事实。").await;
                }
                let mut out = format!(
                    "长期记忆（共 {} 条；[家庭] 全家可见，[个人] 仅自己可见）：\n",
                    docs.len()
                );
                for d in &docs {
                    let tag = if d.scope == "family" { "家庭" } else { "个人" };
                    out.push_str(&format!(
                        "- [{}] [{}] {} · {} = {}\n",
                        d.id.0,
                        tag,
                        d.payload["subject"].as_str().unwrap_or("?"),
                        d.payload["predicate"].as_str().unwrap_or("?"),
                        d.payload["value"].as_str().unwrap_or("?"),
                    ));
                }
                out.push_str("\n用 `/forget <id>` 删除。");
                // 记忆多到超过单条消息上限时，整条发不出去（真实事故：/facts 毫无反应，
                // 日志里只有 "message is too long"）。按通道上限分片。
                for part in shard_text(&out, 3_000) {
                    self.reply(&inb.channel.0, &inb.conversation, &part).await?;
                }
                Ok(())
            }
            "forget" => {
                let prefix = text.trim().split_whitespace().nth(1).unwrap_or("");
                if prefix.is_empty() {
                    return self.reply(&inb.channel.0, &inb.conversation, "用法：/forget <id 前缀>").await;
                }
                let hits: Vec<_> = self
                    .list_facts(&self.cfg.identity.resolve(&inb.channel.0, &inb.actor))
                    .await
                    .into_iter()
                    .filter(|d| d.id.0.starts_with(prefix))
                    .collect();
                if hits.is_empty() {
                    return self.reply(&inb.channel.0, &inb.conversation, "没有匹配的事实。用 /facts 看 id。").await;
                }
                for d in &hits {
                    let _ = self.store.delete_doc(&d.id).await;
                }
                self.reply(&inb.channel.0, &inb.conversation, &format!("已删除 {} 条事实。", hits.len())).await
            }
            "curate" => {
                let user_id = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
                if self.cfg.identity.role(&user_id) != ActorRole::Owner {
                    return self
                        .reply(&inb.channel.0, &inb.conversation, crate::copy::CURATE_OWNER_ONLY)
                        .await;
                }
                let mut inb = inb;
                inb.kind = InboundKind::Text;
                inb.callback_id = None;
                inb.text = Some(CURATE_PROMPT.to_owned());
                inb.dedupe_key = format!("curate-{}", now_ms());
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    if let Err(e) = me.handle_run(inb).await {
                        tracing::warn!(error = %e, "curate run failed");
                    }
                });
                Ok(())
            }
            "reminders" => {
                let rest = text.trim().trim_start_matches("/reminders").trim();
                if let Some(id) = rest.strip_prefix("del ") {
                    let id = id.trim();
                    let removed = self
                        .store
                        .delete_doc(&crate::ids::DocId(id.to_owned()))
                        .await
                        .unwrap_or(false);
                    let msg = if removed {
                        format!("已删除 {id}")
                    } else {
                        format!("没有找到 {id}")
                    };
                    return self.reply(&inb.channel.0, &inb.conversation, &msg).await;
                }
                let me = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
                let docs = {
                    match self.store.begin_read().await {
                        Ok(mut rd) => rd
                            .list_docs(crate::record::DocQuery {
                                scopes: Vec::new(),
                                kinds: vec!["reminder".into()],
                                limit: 100,
                            })
                            .await
                            .unwrap_or_default(),
                        Err(_) => Vec::new(),
                    }
                };
                // 只看自己的：提醒是"自己提醒自己"，别人的不该出现
                let docs: Vec<_> = docs
                    .into_iter()
                    .filter(|d| {
                        d.payload["user"]
                            .as_str()
                            .map(|u| u == me)
                            .unwrap_or_else(|| d.payload["actor"].as_str() == Some(&inb.actor))
                    })
                    .collect();
                if docs.is_empty() {
                    return self.reply(&inb.channel.0, &inb.conversation, "还没有定时任务。").await;
                }
                let mut out = String::from("定时任务：\n");
                for d in &docs {
                    let text = d.payload["text"].as_str().unwrap_or("?");
                    let next = d.payload["next_at"].as_i64().unwrap_or(0);
                    let desc = crate::schedule::parse(&d.payload["schedule"], self.cfg.tz_offset_min)
                        .map(|s| s.describe())
                        .unwrap_or_else(|_| "?".into());
                    out.push_str(&format!(
                        "- `{}` · {desc} · 下次 {}\n",
                        d.id.0,
                        crate::schedule::format_local(next, self.cfg.tz_offset_min)
                    ));
                    // 技能参数必须显示：否则"技能升级了、任务还用旧参数"根本看不出来
                    if let Some(name) = d.payload["skill"]["name"].as_str() {
                        let args = &d.payload["skill"]["args"];
                        let args = if args.is_null() { "{}".to_owned() } else { args.to_string() };
                        out.push_str(&format!("  技能 `{name}` · 参数 {args}\n"));
                    }
                    if let Some(p) = d.payload["polish"].as_str() {
                        out.push_str(&format!("  加工：{}\n", truncate_line(p, 120)));
                    }
                    out.push_str(&format!("  {text}\n"));
                }
                out.push_str("\n取消：/reminders del <id>");
                self.reply(&inb.channel.0, &inb.conversation, &out).await
            }
            "status" => {
                let running = self
                    .runs
                    .lock()
                    .unwrap()
                    .contains_key(&Self::conv_key(&inb));
                let epoch = self.epoch(&inb).await;
                let state = if running { "运行中" } else { "空闲" };
                let limits = self.cfg.lanes.limits();
                let busy = format!(
                    "io {}/{}, compile {}/{}, external {}/{}, agent {}/{}",
                    limits.io - self.cfg.lanes.available(crate::lanes::Lane::Io),
                    limits.io,
                    limits.compile - self.cfg.lanes.available(crate::lanes::Lane::Compile),
                    limits.compile,
                    limits.external - self.cfg.lanes.available(crate::lanes::Lane::External),
                    limits.external,
                    limits.agent - self.cfg.lanes.available(crate::lanes::Lane::Agent),
                    limits.agent,
                );
                self.reply(&inb.channel.0, &inb.conversation, &format!("{state} · 会话 epoch {epoch}\n车道 {busy}")).await
            }
            "agents" => {
                let rest = text.trim().trim_start_matches("/agents").trim().to_owned();
                if let Some(id) = rest.strip_prefix("retry ") {
                    let id = id.trim().to_owned();
                    // 两种 id 都收：任务号（task-…）或子会话（sub:…#n）。
                    // 命令挂在 `/agents` 下面，用户拿子会话 id 来试是常态。
                    let doc = self
                        .list_tasks()
                        .await
                        .into_iter()
                        .find(|d| d.id.0 == id || d.payload["child_conv"].as_str() == Some(id.as_str()));
                    let Some(doc) = doc else {
                        return self
                            .reply(
                                &inb.channel.0,
                                &inb.conversation,
                                &format!(
                                    "没有这个任务：{id}\n用法：/agents retry <task-…> 或 /agents retry <sub:…#n>（看进度用 /agents show）"
                                ),
                            )
                            .await;
                    };
                    let p = &doc.payload;
                    let spec = crate::agent::AgentSpec {
                        parent_conv: p["conv"].as_str().unwrap_or_default().to_owned(),
                        parent_run: RunId(format!("retry-{id}")),
                        task: p["text"].as_str().unwrap_or_default().to_owned(),
                        inputs: p["inputs"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        profile: crate::agent::AgentProfile {
                            name: p["role"].as_str().unwrap_or("inherit").to_owned(),
                            ..Default::default()
                        },
                        system_prompt: Some(self.cfg.system_prompt.clone()),
                        max_turns: p["max_turns"].as_u64().unwrap_or(0) as u32,
                        max_tokens: p["max_tokens"].as_u64().unwrap_or(0),
                        wall_ms: p["wall_ms"].as_u64().unwrap_or(0),
                        depth: 1,
                        // 新任务 + 旧任务做来源：新子 agent 会拿到上次的结论摘要
                        continue_from: Some(id.clone()),
                        child_conv: None,
                    };
                    return match self.enqueue_agent_task(spec).await {
                        Ok(new_id) => {
                            self.reply(
                                &inb.channel.0,
                                &inb.conversation,
                                &format!("已重排为 `{new_id}`（接续 `{id}` 的进展，前台静默后开跑）。"),
                            )
                            .await
                        }
                        Err(e) => {
                            self.reply(&inb.channel.0, &inb.conversation, &format!("重排失败：{e}")).await
                        }
                    };
                }
                if let Some(id) = rest.strip_prefix("show ") {
                    let id = id.trim().to_owned();
                    if !id.starts_with("sub:") {
                        return self
                            .reply(&inb.channel.0, &inb.conversation, "用法：/agents show <子会话 id>（列表里带 `sub:` 的那串）")
                            .await;
                    }
                    let page = match self.store.begin_read().await {
                        Ok(mut rd) => {
                            rd.recent_messages(ConversationId(id.clone()), 60)
                                .await
                                .ok()
                                .map(|msgs| crate::record::MessagePage {
                                    msgs,
                                    next: None,
                                    truncated: false,
                                })
                        }
                        Err(_) => None,
                    };
                    let Some(page) = page.filter(|p| !p.msgs.is_empty()) else {
                        return self
                            .reply(&inb.channel.0, &inb.conversation, &format!("没有这个子会话：{id}（可能已被清理）"))
                            .await;
                    };
                    let mut out = format!("子会话 `{id}` 的最近记录：\n\n");
                    let mut said: Vec<&crate::record::Message> = page
                        .msgs
                        .iter()
                        .filter(|m| m.role == crate::record::Role::Assistant)
                        .filter(|m| {
                            m.payload
                                .get("text")
                                .and_then(|v| v.as_str())
                                .map(|t| !t.trim().is_empty())
                                .unwrap_or(false)
                        })
                        .collect();
                    if said.len() > 2 {
                        said.drain(..said.len() - 2);
                    }
                    for m in said {
                        let text = m.payload["text"].as_str().unwrap_or("");
                        out.push_str(&format!("🧠 {}\n\n", text.chars().take(800).collect::<String>()));
                    }
                    let mut tools: Vec<&crate::record::Message> = page
                        .msgs
                        .iter()
                        .filter(|m| m.role == crate::record::Role::ToolResult)
                        .collect();
                    if tools.len() > 6 {
                        tools.drain(..tools.len() - 6);
                    }
                    if !tools.is_empty() {
                        out.push_str("工具轨迹（最后几条）：\n");
                        for m in tools {
                            let ok = m.payload["ok"].as_bool().unwrap_or(false);
                            let preview = m.payload["preview"].as_str().unwrap_or("");
                            out.push_str(&format!(
                                "- {} {}\n",
                                if ok { "✅" } else { "❌" },
                                preview.chars().take(160).collect::<String>()
                            ));
                        }
                        out.push('\n');
                    }
                    out.push_str("（推理/thinking 不落账本，只有正文与工具轨迹）");
                    for part in shard_text(&out, 3_000) {
                        let _ = self.reply(&inb.channel.0, &inb.conversation, &part).await;
                    }
                    return Ok(());
                }
                if let Some(id) = rest.strip_prefix("cancel ") {
                    let id = id.trim().to_owned();
                    let hit = self
                        .agents_running
                        .lock()
                        .unwrap()
                        .get(&id)
                        .map(|a| a.cancel.clone());
                    let msg = match hit {
                        Some(t) => {
                            t.cancel();
                            format!("已请求取消 {id}")
                        }
                        None => format!("没有运行中的子 agent：{id}"),
                    };
                    return self.reply(&inb.channel.0, &inb.conversation, &msg).await;
                }
                let me = format!("{}:{}", inb.channel.0, inb.conversation);
                let now = crate::ids::now_ms();
                let lines: Vec<String> = self
                    .agents_running
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, a)| a.parent_conv.starts_with(&me))
                    .map(|(id, a)| {
                        let secs = (now.saturating_sub(a.started_ms)) / 1000;
                        format!("- `{id}` · {secs}s · {}", a.task.lines().next().unwrap_or(""))
                    })
                    .collect();
                let msg = if lines.is_empty() {
                    "没有运行中的子 agent。".to_owned()
                } else {
                    format!("运行中的子 agent：\n{}\n\n取消：/agents cancel <id>　看详情：/agents show <id>", lines.join("\n"))
                };
                self.reply(&inb.channel.0, &inb.conversation, &msg).await
            }
            "tasks" => {
                let rest = text.trim().trim_start_matches("/tasks").trim().to_owned();
                if let Some(id) = rest.strip_prefix("cancel ") {
                    let id = id.trim().to_owned();
                    let msg = self
                        .cancel_one_task(&id)
                        .await
                        .unwrap_or_else(|| format!("没有这个任务：{id}"));
                    return self.reply(&inb.channel.0, &inb.conversation, &msg).await;
                }

                let now = now_ms();
                let docs = self.list_tasks().await;
                let mut lines = Vec::new();
                for d in docs.iter().filter(|d| {
                    matches!(d.payload["status"].as_str().unwrap_or(""), "pending" | "running")
                }) {
                    let started = d.payload["started_at"].as_i64().unwrap_or(now);
                    let status = d.payload["status"].as_str().unwrap_or("?");
                    let when = if status == "running" {
                        format!("{}s", now.saturating_sub(started) / 1000)
                    } else {
                        "等待前台静默".to_owned()
                    };
                    let cont = d.payload["continue_from"]
                        .as_str()
                        .map(|s| format!("（续 {s}）"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "- `{}` · {} · {} · {}{cont}",
                        d.id.0,
                        status,
                        when,
                        d.payload["text"].as_str().unwrap_or("").lines().next().unwrap_or("")
                    ));
                }
                let msg = if lines.is_empty() {
                    "没有进行中的后台任务。\n要跑几分钟的活，跟我说「慢慢做，我一会儿回来看」就行。".to_owned()
                } else {
                    format!("后台任务：\n{}\n\n取消：/tasks cancel <id>", lines.join("\n"))
                };
                self.reply(&inb.channel.0, &inb.conversation, &msg).await
            }
            "prompt" => {
                // 让主人能核对"你到底给模型喂了什么"。核心段写死，配置只能追加。
                let text = self.cfg.system_prompt.clone();
                let chunks = shard_text(&text, 3_000);
                let total = text.chars().count();
                for (i, part) in chunks.iter().enumerate() {
                    let head = if i == 0 {
                        format!("system 指令（{total} 字，分 {} 条）：\n\n", chunks.len())
                    } else {
                        String::new()
                    };
                    let _ = self.reply(&inb.channel.0, &inb.conversation, &format!("{head}{part}")).await;
                }
                self.reply(
                    &inb.channel.0,
                    &inb.conversation,
                    "以上是配置文件与内置核心段。\n\
                     另有每次运行动态注入（不在这里）：技能目录、MCP 工具目录、角色清单、                     可用命令条目、长期记忆、时间锚点。",
                )
                .await
            }
            "usage" => {
                let now = crate::ids::now_ms();
                let (day_start, month_start) =
                    crate::budget::windows(now, self.cfg.tz_offset_min);
                // 滚动窗口：凌晨 0:05 与 23:55 查"最近 3 天"应该答同一个量级，
                // 所以不用"今天 0 点往前数 N 天"。
                let d3_start = crate::budget::recent_days(now, 3);
                let d7_start = crate::budget::recent_days(now, 7);
                let zero = || crate::record::UsageTotal::default();
                let (day, d3, d7, month, split, by_model) =
                    match self.store.begin_read().await {
                        Ok(mut rd) => (
                            rd.usage_total(day_start).await.unwrap_or_else(|_| zero()),
                            rd.usage_total(d3_start).await.unwrap_or_else(|_| zero()),
                            rd.usage_total(d7_start).await.unwrap_or_else(|_| zero()),
                            rd.usage_total(month_start).await.unwrap_or_else(|_| zero()),
                            rd.usage_split(day_start).await.unwrap_or_default(),
                            rd.usage_by_model(day_start).await.unwrap_or_default(),
                        ),
                        Err(_) => {
                            (zero(), zero(), zero(), zero(), Default::default(), Vec::new())
                        }
                    };
                let mut text = format!(
                    "{}\n{}\n{}\n{}",
                    usage_line("今日", &day, self.cfg.budget.daily_tokens),
                    usage_line("最近 3 天", &d3, 0),
                    usage_line("最近 7 天", &d7, 0),
                    usage_line("本月", &month, self.cfg.budget.monthly_tokens)
                );
                let agent_tokens = split.agent.tokens();
                if agent_tokens > 0 {
                    text.push_str(&format!(
                        "\n其中子任务今日 {}（{} 输入 / {} 输出）{}",
                        short_tokens(agent_tokens),
                        short_tokens(split.agent.prompt_tokens),
                        short_tokens(split.agent.completion_tokens),
                        cache_suffix(&split.agent)
                    ));
                }
                // 换过模型时，总量之外再按模型分行：总量对成本有意义，但命中率跨模型不可比，
                // 要看清各自表现只能分开看。
                if by_model.len() > 1 {
                    text.push_str("\n按模型（今日）：");
                    for (model, u) in &by_model {
                        text.push('\n');
                        text.push_str(&model_usage_line(model, u));
                    }
                }
                self.reply(&inb.channel.0, &inb.conversation, &text).await
            }
            other => {
                self.reply(&inb.channel.0, &inb.conversation, &format!("未知指令 /{other}，试试 /help")).await
            }
        }
    }

    /// 只有附件、没有文字（或文字为空）。
    fn is_bare_media(inb: &Inbound) -> bool {
        !inb.attachments.is_empty()
            && inb
                .text
                .as_deref()
                .map(|t| t.trim().is_empty())
                .unwrap_or(true)
    }

    /// 暂存附件并回一句"要我做什么"。不跑模型，也不产生任何工具调用。
    async fn stash_media(&self, inb: &Inbound) {
        let key = Self::conv_key(inb);
        let now = now_ms();
        let n = {
            let mut g = self.pending_media.lock().unwrap();
            let e = g.entry(key).or_insert((now, Vec::new()));
            e.0 = now;
            e.1.extend(inb.attachments.iter().cloned());
            // 最多留 4 个，超了丢最早的
            if e.1.len() > 4 {
                let drop = e.1.len() - 4;
                e.1.drain(..drop);
            }
            e.1.len()
        };
        tracing::info!(n, "只发了附件，等指令");
        let _ = self
            .reply(
                &inb.channel.0,
                &inb.conversation,
                &format!("📎 收到 {n} 个附件。要我做什么？（描述内容 / 提取文字 / 打印）直接说一句就行。"),
            )
            .await;
    }

    /// 用户说话了：把刚才暂存的附件挂到这条消息上，然后正常跑。
    fn merge_pending_media(&self, inb: &mut Inbound) {
        const TTL_MS: i64 = 10 * 60 * 1000;
        let key = Self::conv_key(inb);
        let Some((ts, items)) = self.pending_media.lock().unwrap().remove(&key) else {
            return;
        };
        if now_ms() - ts > TTL_MS {
            tracing::info!("暂存的附件超过 10 分钟，丢弃");
            return;
        }
        if !items.is_empty() {
            tracing::info!(n = items.len(), "把暂存的附件挂到这条消息");
            inb.attachments.extend(items);
        }
    }

    /// 裸数字审批：`1` 允许、`2` 拒绝。只在**本会话确实有待审批**时生效，
    /// 其余情况当作普通消息（否则聊天里说个"1"就会被吃掉）。
    async fn try_short_approval(&self, inb: &Inbound) -> bool {
        if !matches!(inb.kind, InboundKind::Text | InboundKind::Command) {
            return false;
        }
        let yes = match inb.text.as_deref().unwrap_or("").trim() {
            "1" => true,
            "2" => false,
            _ => return false,
        };
        let key = Self::conv_key(inb);
        // 先判批准权，再取出待审批：没有权限的人回 `1` 不能把别人的卡消费掉。
        let user_id = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
        if self.cfg.identity.role(&user_id) != ActorRole::Owner {
            if self.pending_approval.lock().unwrap().contains_key(&key) {
                let _ = self
                    .reply(
                        &inb.channel.0,
                        &inb.conversation,
                        crate::copy::NOT_APPROVER,
                    )
                    .await;
                return true;
            }
            return false;
        }
        let Some(id) = self.pending_approval.lock().unwrap().remove(&key) else {
            return false;
        };
        let sender = self.approvals.lock().unwrap().remove(&id);
        let _ = self
            .store
            .resolve_approval(&ApprovalId(id.clone()), yes, &user_id)
            .await;
        if let Some(tx) = sender {
            let _ = tx.send(yes);
        }
        if let Ok(Some((chat, card))) = self.store.approval_card(&ApprovalId(id)).await {
            let note = if yes { "✅ 已允许（记录见账本）" } else { "❌ 已拒绝" };
            let ch = self.channel_for(&inb.channel);
            let _ = ch.clear_prompt(&chat, &card, note).await;
        }
        let _ = self
            .reply(
                &inb.channel.0,
                &inb.conversation,
                if yes { crate::copy::APPROVED_SHORT } else { crate::copy::DENIED_SHORT },
            )
            .await;
        true
    }

    /// 审批的会话键：`{channel}:{addr}`（和 `run()` 里的 `conv_key` 一致，不带 epoch）
    fn pending_key(conv: &str) -> String {
        conv.splitn(3, ':').take(2).collect::<Vec<_>>().join(":")
    }

    fn clear_pending(&self, conv: &str, id: &str) {
        let mut g = self.pending_approval.lock().unwrap();
        let key = Self::pending_key(conv);
        if g.get(&key).is_some_and(|v| v == id) {
            g.remove(&key);
        }
    }

    /// 未绑定地址的提示：每小时最多一次，避免被当成回音壁，也避免刷微信额度。
    async fn notice_unauthorized(&self, inb: &Inbound) {
        let now = now_ms();
        let key = format!("{}:{}", inb.channel.0, inb.actor);
        {
            let mut g = self.unauth_notice.lock().unwrap();
            if now - g.get(&key).copied().unwrap_or(0) < 3_600_000 {
                return;
            }
            g.insert(key, now);
        }
        tracing::warn!(channel = %inb.channel.0, actor = %inb.actor, "未绑定的地址");
        let ch = self.channel_for(&inb.channel);
        if let Some(cb) = &inb.callback_id {
            let _ = ch.ack(cb, "未允许").await;
            return;
        }
        let _ = self
            .reply(
                &inb.channel.0,
                &inb.conversation,
                crate::copy::NOT_ALLOWED,
            )
            .await;
    }

    /// best-effort 打状态反应：失败只记 trace，绝不影响 run（D24）。
    /// `emoji` 为空表示清空（取消时用）。
    async fn mark(&self, ch: &dyn Channel, conversation: &str, msg: Option<&MsgRef>, emoji: &str) {
        let Some(m) = msg else { return };
        if let Err(e) = ch.react(conversation, m, emoji).await {
            tracing::debug!(error = %e, emoji, "状态反应失败");
        }
    }

    /// 收尾时统一打状态：所有 `?` 早退、panic 之外的分支都从这里出去（D24）。
    async fn handle_run(&self, inb: Inbound) -> Result<RunEnd, ChannelError> {
        let ch = self.channel_for(&inb.channel);
        let msg = inb.msg.clone();
        let conv = inb.conversation.clone();
        let channel = inb.channel.0.clone();
        let res = self.handle_run_inner(inb).await;
        // 走到这里还失败，说明连"出错了"那句话都没发出去（`?` 早退只剩通道错误）。
        // 留底，等通道恢复后补发——静默失败是最难被发现的一类问题。
        if res.is_err() {
            crate::notice::enqueue(&*self.store, &channel, &conv, crate::copy::RUN_DROPPED).await;
        }
        let emoji = match &res {
            Ok(RunEnd::Done) => EMOJI_OK,
            Ok(RunEnd::Failed) | Ok(RunEnd::Blocked) | Err(_) => EMOJI_FAIL,
            Ok(RunEnd::Cancelled) => "", // 取消 = 清空
        };
        self.mark(&*ch, &conv, msg.as_ref(), emoji).await;
        // typing 任务已经在 RunScope 里取消了；这里让通道把"正在输入"收掉
        let _ = ch.typing_stop(&conv).await;
        res
    }

    async fn handle_run_inner(&self, inb: Inbound) -> Result<RunEnd, ChannelError> {
        let ch = self.channel_for(&inb.channel);
        // 记忆归属用 **user id**，与通道无关（D26）：同一个人两个账号看到同一份
        let user_id = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
        // 主体角色（D30）：决定"越界时发卡"还是"直接 Blocked"。没配 owner 一律 member（fail closed）。
        let role = self.cfg.identity.role(&user_id);
        if let Some(msg) = self.budget_exceeded().await {
            self.reply(&inb.channel.0, &inb.conversation, &format!("⛔ {msg}")).await?;
            return Ok(RunEnd::Failed);
        }
        let key = Self::conv_key(&inb);
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        // 拿到锁才开始真正处理；此前的状态是"未开始"（D24）
        self.mark(&*ch, &inb.conversation, inb.msg.as_ref(), EMOJI_RUNNING).await;

        // 收到即显示"输入中"，之后每 4s 续一次（Telegram 的 typing 约 5s 过期）
        let typing_cancel = CancellationToken::new();
        let typing_task = {
            let channel = Arc::clone(&ch);
            let conv_key = inb.conversation.clone();
            let stop = typing_cancel.clone();
            tokio::spawn(async move {
                // 兜底：最多转 20 分钟，避免异常情况下永远"正在输入"
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1200);
                loop {
                    // 被限流时不要再每 4s 添一次乱：按 retry_after 等，否则洪水控制会一直被续上
                    let wait = match channel.typing(&conv_key).await {
                        Err(crate::channel::ChannelError::RateLimited { retry_after_ms }) => {
                            (retry_after_ms as u64).min(30_000)
                        }
                        _ => 4_000,
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
                        _ = stop.cancelled() => break,
                    }
                    if tokio::time::Instant::now() > deadline {
                        tracing::warn!(conv = %conv_key, "typing 超时，停止提示");
                        break;
                    }
                }
            })
        };
        // 清理交给 RAII：`?` 早退 / panic 也必须停 typing、摘掉 runs 条目
        let mut scope = RunScope {
            runs: Arc::clone(&self.runs),
            typing_map: Arc::clone(&self.typing),
            conversation: key.clone(),
            typing: typing_cancel,
            typing_task: Some(typing_task),
        };
        // 让 /cancel 能立刻停掉"正在输入"（与 run 令牌分开：取消后 run 还要收尾）
        self.typing
            .lock()
            .unwrap()
            .insert(key.clone(), scope.typing.clone());

        tracing::info!(conv = %inb.conversation, "run: 已拿到会话锁，开始准备");
        // 前置步骤都加超时：卡在存储上不该让"正在输入"一直转
        let epoch = match tokio::time::timeout(Duration::from_secs(5), self.epoch(&inb)).await {
            Ok(e) => e,
            Err(_) => {
                tracing::warn!(conv = %inb.conversation, "epoch 读取超时");
                let _ = self.reply(&inb.channel.0, &inb.conversation, "⏱ 读取会话状态超时，请稍后再试（已取消）。").await;
                return Ok(RunEnd::Cancelled);
            }
        };
        let conv = ConversationId(format!("{}:{}:{}", inb.channel.0, inb.conversation, epoch));
        let run = RunId(format!("{}-{}", conv.0, inb.dedupe_key));
        // 这一轮是"后台任务完成唤醒"的：它派出的任务不再触发唤醒（防链）。
        let _resume_mark = matches!(inb.kind, InboundKind::Resume).then(|| {
            self.resume_runs.lock().unwrap().insert(run.0.clone());
            ResumeMark { set: Arc::clone(&self.resume_runs), key: run.0.clone() }
        });
        let caps = ch.caps();
        let mut renderer = TurnRenderer::new(caps.clone());
        let pair = EventSink::channel(256);
        let sink = pair.sink;
        let mut events = pair.rx;

        // 长期记忆注入：作为稳定前缀的一部分
        let mut system = self.cfg.system_prompt.clone();
        if let Some(src) = &self.cfg.skill_source {
            let cat = src.catalog();
            if !cat.trim().is_empty() {
                system.push_str("\n\n");
                system.push_str(&cat);
            }
        }
        system.push_str(if self.cfg.vision {
            "\n\n用户发来的图片会作为图像内容一并提供（可以直接看）；历史里只保留文件路径。"
        } else {
            "\n\n你看不到图片内容（只会收到 `/media` 里的文件路径），需要时用 exec 处理，处理不了就直说。"
        });
        if let Some(hint) = &self.cfg.proxy_hint {
            if !hint.trim().is_empty() {
                system.push_str("\n\n");
                system.push_str(hint);
            }
        }
        // 命令条目清单：不注入的话，模型只知道 `lan_exec`（永远要审批），
        // 于是每次"查打印机"都弹卡——这一条曾是真实事故。
        if let Some(admin) = &self.cfg.commands {
            let list = admin.installed();
            if !list.is_empty() {
                system.push_str(
                    "\n\n可用命令条目（用 `lan_command` 直接执行，免审批；参数必须严格取所列值）：\n",
                );
                for line in list {
                    system.push_str("- ");
                    system.push_str(&line);
                    system.push('\n');
                }
                system.push_str(
                    "**有对应条目就用条目，不要用 `lan_exec` 猜**；表外的动作先说明缺什么。",
                );
            }
        }
        let role_catalog = self.roles_catalog();
        if !role_catalog.is_empty() {
            system.push_str(&role_catalog);
        }
        if let Some(block) = &self.cfg.host_paths {
            if !block.trim().is_empty() {
                system.push_str("\n\n");
                system.push_str(block);
            }
        }
        if let Some(src) = &self.cfg.tool_source {
            let cat = src.catalog();
            if !cat.trim().is_empty() {
                system.push_str("\n\n");
                system.push_str(&cat);
            }
        }
        if let Ok(mut rd) = self.store.begin_read().await {
            let q = crate::record::DocQuery {
                scopes: vec!["family".into(), format!("user:{user_id}")],
                kinds: vec!["fact".into()],
                // 全量注入：几条、几十条对 1M 上下文的模型来说可以忽略，
                // 而且 system 是稳定前缀，provider 侧缓存命中后每轮几乎不花钱。
                // 以前"超过 30 条就只看检索命中的"会让普通问题直接失忆。
                limit: self.cfg.memory_inject_limit.max(1),
            };
            if let Ok(docs) = rd.list_docs(q).await {
                if !docs.is_empty() {
                    // 记忆是"过去的结论"，不是真理：外部服务/工具行为会变，
                    // 旧结论与最新输入或本次实测冲突时必须让位，否则模型会拿旧结论
                    // 顶掉用户此刻的提问（真实事故：alist 下载那条错误记忆被反复引用）。
                    system.push_str(
                        "\n\n已知事实（长期记忆，过去的结论；[家庭] 全家共享，[个人] 仅当前用户；\
                         可直接使用、不必再问用户，但与最新输入或本次实测冲突时以最新的为准）：\n",
                    );
                    for d in &docs {
                        let subj = d.payload["subject"].as_str().unwrap_or("?");
                        let pred = d.payload["predicate"].as_str().unwrap_or("?");
                        let val = d.payload["value"].as_str().unwrap_or("?");
                        let tag = if d.scope == "family" { "家庭" } else { "个人" };
                        system.push_str(&format!("- [{tag}] {subj} · {pred} = {val}\n"));
                    }
                    if docs.len() >= self.cfg.memory_inject_limit.max(1) {
                        system.push_str("（还有更多，用 `/facts` 查看或 `/forget` 清理）\n");
                    }
                }
            }
        }

        // 时间锚点放在**消息**里而不是 system：system 是稳定前缀，逐分钟变动会让缓存失效。
        // 没有它，模型算不了"本周五"是几号。
        // 图片只在当轮注入：这里收集，历史里只留路径文字
        let images: Vec<crate::driver::ImagePart> = if self.cfg.vision {
            inb.attachments
                .iter()
                // 只发模型普遍支持的格式；heic/bmp 之类传过去只会 400，不如让它走文件路径
                .filter(|a| {
                    matches!(
                        a.mime.as_str(),
                        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
                    )
                })
                .take(4)
                .map(|a| crate::driver::ImagePart {
                    path: a.path.clone(),
                    mime: a.mime.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut stamped = format!(
            "（现在：{}）\n\n{}{}",
            crate::schedule::now_line(now_ms(), self.cfg.tz_offset_min),
            inb.text.clone().unwrap_or_default(),
            attachment_lines(&inb.attachments)
        );
        // 当前对话者是谁，直接决定"哪些动作连试都不用试"。
        // 不注入的话，成员会先撞一次 host/lan_exec 的 Blocked 才知道自己不行（真实事故）。
        system.push_str(match role {
            ActorRole::Owner => {
                "\n\n当前对话者是**主人**：需要审批的动作会给你发确认卡，等对方点一下即可。"
            }
            ActorRole::Member => {
                "\n\n当前对话者是**成员**（不是主人）。你能做的是：沙盒内执行（exec）、\
                 已授权的命令条目（lan_command）、出网取资料（http / web_fetch）、读写工作区。\
                 这些做不到，**不要尝试、也不要换写法重试**：host、lan_exec、装依赖、\
                 改自身配置（skills / 服务 / 角色 / 规范）、需要审批的任何动作。\
                 确实需要主人才能做时，把要求说清楚并请对方转告，不要自己绕。"
            }
        });

        // 正在跑的后台任务：不注入的话模型看不见，用户每说一句它就再派一遍同样的活。
        //
        // **放在消息末尾，不放 system**：这段内容每完成一个任务就变一次，
        // 放进 system 会让整段前缀（system + 工具 schema，通常 6–10k token）缓存作废。
        // 放在尾部只影响这一条消息本身，前面的前缀照样命中。
        let active: Vec<crate::record::Doc> = self
            .list_tasks()
            .await
            .into_iter()
            .filter(|d| {
                matches!(
                    d.payload["status"].as_str(),
                    Some("pending") | Some("running")
                )
            })
            .collect();
        if !active.is_empty() {
            stamped.push_str("\n\n【正在跑的后台任务】（这些已经在做，**不要重复派**；要掐掉用 `task` 工具或 /tasks）\n");
            for d in active.iter().take(10) {
                let text: String = d.payload["text"].as_str().unwrap_or("").chars().take(200).collect();
                stamped.push_str(&format!(
                    "- {} · {} · {text}\n",
                    d.id.0,
                    d.payload["status"].as_str().unwrap_or("?")
                ));
            }
        }
        let conv_key = conv.0.clone();
        let budget_tokens = self.history_budget_tokens(&system);
        // 把回合预算说清楚：模型不知道上限，就会把整本书当"简单任务"自己啃，然后半路断掉。
        let mut system = system;
        system.push_str(&format!(
            "\n\n本次 run 最多 {} 个回合（一次回合 = 一次模型调用，中间可以调几个工具）。\
             读整本资料、全量遍历、多文件对比这类活至少十几个回合——直接 delegate(background=true)，\
             不要自己硬扛；只做「看一眼就能答」的事。",
            self.cfg.max_turns
        ));
        let req = RunRequest {
            conv,
            run: run.clone(),
            text: stamped,
            model: self.cfg.model.clone(),
            max_turns: self.cfg.max_turns,
            wall_clock_ms: self.cfg.wall_clock_ms,
            system_prompt: Some(system),
            actor: inb.actor.clone(),
            images,
            workspace: Workspace { run: run.clone(), root: self.cfg.workspace_root.clone() },
            context_budget_tokens: budget_tokens,
            token_budget: None,
            role,
            // 定时任务触发的那一轮：没有人在场（见 `InboundKind::Scheduled`）。
            scheduled: matches!(inb.kind, InboundKind::Scheduled),
        };

        let outbox = RunOutbox { channel: &*ch, conversation: inb.conversation.clone() };
        let docs = StoreDocs { store: &*self.store };
        let runner = Runner {
            store: &*self.store,
            driver: &*self.driver,
            tools: &self.tools,
            env: &*self.env,
            lanes: &self.cfg.lanes,
            spawner: Some(self as &dyn crate::agent::AgentSpawner),
            gate: Some(self),
            outbox: Some(&outbox),
            docs: Some(&docs),
        };

        let run_cancel = CancellationToken::new();
        self.runs.lock().unwrap().insert(key.clone(), run_cancel.clone());

        let fut = runner.run(req, sink, run_cancel.clone());
        tokio::pin!(fut);

        let mut tick = tokio::time::interval(Duration::from_millis(
            caps.min_edit_interval_ms.max(200) as u64,
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // 卡住检测：180s 没有任何进展就取消（单次 LLM 50s、工具 15s，留足余量）。
        //
        // 但**工具执行期间模型不会吐任何事件**：`delegate` 前台跑十分钟、`exec` 跑几分钟，
        // 都会被误判成"卡住"然后连父 run 一起杀掉（2026-11-04 真实事故）。
        // 所以工具在飞时把窗口放宽到 30 分钟——每个工具自己有超时，delegate 还有子 agent 墙钟。
        let mut last_progress = tokio::time::Instant::now();
        let mut tool_in_flight = false;
        let mut stalled = false;
        let mut child_shown = false;

        let outcome = loop {
            tokio::select! {
                biased;
                res = &mut fut => break res,
                maybe = events.recv() => {
                    if let Some(ev) = maybe {
                        match &ev {
                            crate::driver::StreamEvent::ToolStarted { .. } => tool_in_flight = true,
                            crate::driver::StreamEvent::ToolFinished { .. } => tool_in_flight = false,
                            _ => {}
                        }
                        last_progress = tokio::time::Instant::now();
                        renderer.push(RenderEvent::Stream(ev));
                    }
                }
                _ = tick.tick() => {
                    if last_progress.elapsed() > stall_limit(tool_in_flight) {
                        stalled = true;
                        run_cancel.cancel();
                        break Err(crate::runner::RunnerError::Budget("stalled".into()));
                    }
                    // 前台委托期间用户只看到"执行 delegate"，不知道在跑什么——
                    // 把子 agent 的任务与耗时顶到状态行。
                    if let Some(s) = self.child_status(&conv_key) {
                        renderer.push(RenderEvent::Status(s));
                        child_shown = true;
                    } else if child_shown {
                        renderer.push(RenderEvent::Status(String::new()));
                        child_shown = false;
                    }
                    let action = renderer.flush(now_ms());
                    // 进度是"画给人看的过程"：画不出来不该让任务死掉。
                    // 429/5xx 已在 apply_action 里变成 Deferred；这里兜住其余错误
                    // （通道关闭、参数被拒），继续跑，结论还能进账本和补发队列。
                    if let Err(e) =
                        apply_action(&*ch, &inb.conversation, &mut renderer, action).await
                    {
                        tracing::warn!(error = %e, "进度刷新失败，跳过本轮");
                    }
                }
            }
        };
        let _ = stalled;

        scope.shutdown().await;

        while let Ok(ev) = events.try_recv() {
            renderer.push(RenderEvent::Stream(ev));
        }

        let status = match &outcome {
            Ok(o) => {
                renderer.replace_text(o.text.clone());
                // 成功的那一轮才报"用了多少"：失败/取消时最后一次请求的 prompt 不代表结论。
                if o.status == RunStatus::Done {
                    if let Some(f) = crate::copy::context_footer(o.context_tokens, self.cfg.context_window)
                    {
                        renderer.set_footer(f);
                    }
                }
                o.status.clone()
            }
            Err(_) => RunStatus::Failed,
        };
        // 本轮动过文件 → 终稿给一个「沉淀为 Skill」入口（点击后另起一次提炼 run）。
        // 沉淀 run 自身不再带按钮，避免无限套娃。
        let from_skill_button = inb.dedupe_key.starts_with("skill-");
        let wrote_files = matches!(
            &outcome,
            Ok(o) if o.status == RunStatus::Done
                && o.tools.iter().any(|t| t == "write" || t == "exec")
        );
        // 家人不给「沉淀为 Skill」按钮：那是改自身（SelfModify）的入口，
        // 点了只会走到一个必然被挡的 run，白白制造一次"没权限"。
        if !from_skill_button && wrote_files && role == ActorRole::Owner {
            let data = format!("skill:{}", run.0);
            if data.len() <= 64 {
                renderer.set_trailing_buttons(vec![vec![crate::view::Button {
                    label: "🧪 沉淀为 Skill".into(),
                    data,
                }]]);
            }
        }
        let mut final_ok = true;
        for action in renderer.finish(status) {
            if !self.apply_final(&*ch, &inb.conversation, &mut renderer, action).await {
                final_ok = false;
                break;
            }
        }
        // 终稿没能送达：不保存正文（用户接受"丢了再问"），但必须留一句话，
        // 否则界面上既没有答案也没有解释，只能靠用户自己翻日志才能发现。
        if !final_ok {
            crate::notice::enqueue(
                &*self.store,
                &inb.channel.0,
                &inb.conversation,
                crate::copy::REPLY_DROPPED,
            )
            .await;
        }
        // 记住按钮挂在哪条消息上：点击后要把它撤掉，别让过期按钮留在对话里
        if !from_skill_button && wrote_files && role == ActorRole::Owner {
            if let Some(m) = renderer.msg_ref() {
                let _ = self
                    .store
                    .kv_set(&format!("skill.btn:{}", run.0), &m.0)
                    .await;
            }
        }

        // 本轮如果生成了命令条目提案，转成 Permission 审批并通知 owner（D31 §7）。
        self.publish_command_proposals(&inb).await;
        // 家人建了"到点会跑模型"的提醒 → 给 owner 一条通知（不拦，只是让人看得见）。
        self.notify_member_model_reminders(&inb, role).await;

        match outcome {
            Ok(o) if o.status == RunStatus::Cancelled => {
                self.reply(&inb.channel.0, &inb.conversation, "已取消。").await.map(|_| RunEnd::Cancelled)
            }
            Ok(o) if o.status == RunStatus::Failed => Ok(RunEnd::Failed),
            Ok(o) if o.status == RunStatus::Blocked => {
                let msg = crate::copy::blocked(o.text.trim());
                self.reply(&inb.channel.0, &inb.conversation, &msg).await.map(|_| RunEnd::Blocked)
            }
            Ok(_) => Ok(RunEnd::Done),
            Err(e) => {
                tracing::error!(error = %e, "run failed");
                let msg = match &e {
                    crate::runner::RunnerError::Engine(crate::error::EngineError::Quota {
                        message,
                        retry_after_s,
                    }) => {
                        let wait = retry_after_s
                            .map(|s| format!("约 {s} 秒后可再试"))
                            .unwrap_or_else(|| "请查看配额周期（5 小时 / 每周 / 每月）".into());
                        crate::copy::quota_exhausted(&wait, message)
                    }
                    crate::runner::RunnerError::Engine(crate::error::EngineError::Auth(m)) => {
                        {
                            tracing::warn!(detail = %m, "模型鉴权失败");
                            crate::copy::AUTH_FAILED.to_owned()
                        }
                    }
                    crate::runner::RunnerError::Engine(
                        crate::error::EngineError::ContextOverflow(detail),
                    ) => {
                        tracing::warn!(detail = %detail, "上下文超出模型窗口");
                        crate::copy::TOO_LONG.to_owned()
                    }
                    crate::runner::RunnerError::Blocked { hint, .. } => crate::copy::blocked(&hint),
                    crate::runner::RunnerError::Budget(what) if what == "stalled" => {
                        crate::copy::STALLED.to_owned()
                    }
                    crate::runner::RunnerError::Budget(what) => {
                        tracing::info!(budget = %what, "任务超出预算");
                        crate::copy::OUT_OF_TIME.to_owned()
                    }
                    other => format!("出错了：{other}"),
                };
                self.reply(&inb.channel.0, &inb.conversation, &msg).await.map(|_| RunEnd::Failed)
            }
        }
    }

    async fn list_facts(&self, actor: &str) -> Vec<crate::record::Doc> {
        let mut out = Vec::new();
        if let Ok(mut rd) = self.store.begin_read().await {
            let q = crate::record::DocQuery {
                scopes: vec!["family".into(), format!("user:{actor}")],
                kinds: vec!["fact".into()],
                // 50 太小：记忆一多，/facts 与 /forget 就看不全（注入预算另算）
                limit: 200,
            };
            if let Ok(docs) = rd.list_docs(q).await {
                out = docs;
            }
        }
        out
    }

    async fn handle_callback(self: &Arc<Self>, inb: Inbound) {
        let ch = self.channel_for(&inb.channel);
        let data = inb.text.clone().unwrap_or_default();
        if let Some(run_id) = data.strip_prefix("skill:") {
            self.start_distill(inb, run_id.to_owned());
            return;
        }
        let parts: Vec<&str> = data.split(':').collect();
        if parts.len() != 3 || parts[0] != "appr" {
            if let Some(cb) = &inb.callback_id {
                let _ = ch.ack(cb, "无效操作").await;
            }
            return;
        }
        let id = parts[1].to_owned();
        let yes = parts[2] == "y";

        // 按钮也一样：只有 owner 能批（D30 §2）。别人的点击不能消费这张卡。
        let user_id = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
        if self.cfg.identity.role(&user_id) != ActorRole::Owner {
            if let Some(cb) = &inb.callback_id {
                let _ = ch.ack(cb, crate::copy::NOT_APPROVER).await;
            }
            return;
        }

        let sender = self.approvals.lock().unwrap().remove(&id);
        let card = self.store.approval_card(&ApprovalId(id.clone())).await.ok().flatten();
        match sender {
            Some(tx) => {
                let _ = self
                    .store
                    .resolve_approval(&ApprovalId(id.clone()), yes, &user_id)
                    .await;
                self.clear_pending(&Self::conv_key(&inb), &id);
                let _ = tx.send(yes);
                if let Some((chat, msg)) = &card {
                    let note = if yes { "✅ 已允许（记录见账本）" } else { "❌ 已拒绝" };
                    let _ = ch.clear_prompt(chat, msg, note).await;
                }
                if let Some(cb) = &inb.callback_id {
                    let _ = ch.ack(cb, if yes { "已允许" } else { "已拒绝" }).await;
                }
            }
            None => {
                if let Some(cb) = &inb.callback_id {
                    let _ = ch.ack(cb, "已过期").await;
                }
            }
        }
    }

    /// 点「沉淀为 Skill」→ 另起一次普通 run，让模型自己走提炼 SOP。
    ///
    /// 刻意不在内核里写提炼逻辑：SOP 是应用层的可编辑文本（`distill_prompt`），
    /// 改流程不用改 Rust。
    /// 定时任务最多补跑这么久；超过说明设备关机/睡过去了，跳过这次，只排下一次。
    const REMINDER_GRACE_MS: i64 = 2 * 60 * 60 * 1000;

    /// 每 30 秒看一次有没有到点的提醒。
    pub fn spawn_scheduler(self: Arc<Self>, cancel: CancellationToken) {
        tokio::spawn(async move {
            let mut reminders = tokio::time::interval(Duration::from_secs(30));
            reminders.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // 后台任务单独用更密的 tick：30s 一次的话，任务最坏要等 30s 才被看见。
            // 查询只扫 agent_task 那几条 doc，代价可以忽略。
            let mut tasks = tokio::time::interval(Duration::from_secs(5));
            tasks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = reminders.tick() => {
                        let n = self.tick_reminders().await;
                        if n > 0 {
                            tracing::info!(fired = n, "reminders fired");
                        }
                    }
                    _ = tasks.tick() => {
                        if self.tick_agent_tasks().await > 0 {
                            tracing::info!("background agent task started");
                        }
                    }
                }
            }
        });
    }

    /// 扫一遍到期提醒：先把下一次排好（失败也不丢调度），再决定要不要补跑。
    pub async fn tick_reminders(self: &Arc<Self>) -> usize {
        let docs = match self.store.begin_read().await {
            Ok(mut rd) => rd
                .list_docs(crate::record::DocQuery {
                    scopes: Vec::new(),
                    kinds: vec!["reminder".into()],
                    limit: 200,
                })
                .await
                .unwrap_or_default(),
            Err(_) => return 0,
        };

        let now = now_ms();
        let mut fired = 0;
        for d in docs {
            let next_at = d.payload["next_at"].as_i64().unwrap_or(0);
            if next_at > now {
                continue;
            }
            let sched = match crate::schedule::parse(&d.payload["schedule"], self.cfg.tz_offset_min)
            {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(id = %d.id.0, error = %e, "bad reminder schedule; dropped");
                    let _ = self.store.delete_doc(&d.id).await;
                    continue;
                }
            };
            match sched.next_after(now, self.cfg.tz_offset_min) {
                Some(ts) => {
                    let mut payload = d.payload.clone();
                    payload["next_at"] = serde_json::json!(ts);
                    if let Ok(mut tx) = self.store.begin_write().await {
                        let doc = crate::record::Doc {
                            id: d.id.clone(),
                            kind: d.kind.clone(),
                            scope: d.scope.clone(),
                            payload,
                            version: d.version + 1,
                            valid_from: now,
                            valid_to: None,
                        };
                        let _ = tx
                            .upsert_doc(
                                ConversationId("__reminders__".into()),
                                RunId("__reminders__".into()),
                                doc,
                            )
                            .await;
                        let _ = tx.commit().await;
                    }
                }
                None => {
                    // 一次性提醒已经用掉
                    let _ = self.store.delete_doc(&d.id).await;
                }
            }

            if now - next_at > Self::REMINDER_GRACE_MS {
                tracing::warn!(id = %d.id.0, late_ms = now - next_at, "reminder missed its window");
                continue;
            }
            let Some(text) = d.payload["text"].as_str() else { continue };
            let chat = d.payload["chat"].as_str().unwrap_or_default().to_owned();
            if chat.is_empty() {
                continue;
            }
            let channel = d.payload["channel"].as_str().unwrap_or("telegram").to_owned();
            // 一条提醒可以投到多个通道地址（现在通常只有一个）
            let targets: Vec<(String, String)> = d.payload["targets"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| {
                            Some((
                                t["channel"].as_str()?.to_owned(),
                                t["addr"].as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .filter(|v: &Vec<(String, String)>| !v.is_empty())
                .unwrap_or_else(|| vec![(channel.clone(), chat.clone())]);

            // 静态提醒：到点只发这句文本，不跑模型也不跑脚本
            if let Some(msg) = d.payload.get("message").and_then(|v| v.as_str()) {
                let msg = msg.trim();
                if !msg.is_empty() {
                    fired += 1;
                    for (ch, addr) in &targets {
                        let _ = self.notify(ch, addr, msg).await;
                    }
                    continue;
                }
            }

            // 钉住脚本的任务：到点直接跑技能，把 stdout 原样发回，不经过模型
            if let Some(skill) = d.payload.get("skill").filter(|v| !v.is_null()) {
                fired += 1;
                let me = Arc::clone(self);
                let skill = skill.clone();
                let title = text.to_owned();
                let polish = d.payload["polish"].as_str().map(str::to_owned);
                let chan = channel.clone();
                tokio::spawn(async move {
                    me.run_pinned(&chan, &chat, &title, skill, polish, now).await;
                });
                continue;
            }

            let actor = d.payload["actor"].as_str().unwrap_or(&chat).to_owned();
            let inb = Inbound {
                channel: crate::ids::ChannelId(channel),
                conversation: chat,
                actor,
                // 标记成 Scheduled：这一轮没有人在场，门不会发卡（D30 §7）。
                kind: InboundKind::Scheduled,
                text: Some(format!("（定时任务）{text}")),
                dedupe_key: format!("task-{now}"),
                callback_id: None,
                // 定时任务合成：平台上没有对应的那条消息，不挂状态反应（D24）
                msg: None,
                received_at: now,
            attachments: Vec::new(),
            };
            fired += 1;
            let me = Arc::clone(self);
            let title = text.to_owned();
            tokio::spawn(async move {
                let end = me.handle_run(inb).await;
                if let Err(e) = &end {
                    tracing::warn!(error = %e, "reminder run failed");
                }
                me.notify_scheduled_outcome(&title, &end).await;
            });
        }
        fired
    }

    /// 跑钉住的脚本：不调模型，时延与格式都由脚本决定。
    /// 定时任务开跑前记账：`run.started` + 预登记工具调用。
    /// 写失败只告警，不阻断投递——记账不能比送达更脆。
    async fn record_job_start(
        self: &Arc<Self>,
        conv: &ConversationId,
        run: &RunId,
        call: &CallId,
        skill: &str,
        args: &serde_json::Value,
        title: &str,
        channel: &str,
    ) {
        let Ok(mut tx) = self.store.begin_write().await else {
            tracing::warn!("job ledger: 写事务打不开，跳过记账");
            return;
        };
        let _ = tx
            .append(NewEvent {
                conv: conv.clone(),
                run: run.clone(),
                turn: None,
                kind: EventKind::RunStarted,
                payload: serde_json::json!({
                    "kind": "scheduled",
                    "skill": skill,
                    "args": args,
                    "title": title,
                    "channel": channel,
                }),
                dedupe_key: Some(format!("job-started-{}", run.0)),
            })
            .await;
        let _ = tx
            .open_tool_calls(
                conv.clone(),
                run.clone(),
                None,
                vec![ToolCallRecord {
                    call: call.clone(),
                    name: "run_skill".into(),
                    args: serde_json::json!({ "name": skill, "args": args }),
                    effect: EffectClass::Pure,
                    idem_key: format!("job-{}", run.0),
                }],
            )
            .await;
        if let Err(e) = tx.commit().await {
            tracing::warn!(error = %e, "job ledger: run.started 提交失败");
        }
    }

    /// 定时任务收尾：关闭工具调用 + `run.finished`。
    async fn record_job_end(
        self: &Arc<Self>,
        conv: &ConversationId,
        run: &RunId,
        call: &CallId,
        status: &str,
        preview: String,
        started_ms: i64,
    ) {
        let Ok(mut tx) = self.store.begin_write().await else { return };
        let _ = tx.close_tool_call(call.clone(), status, preview).await;
        let _ = tx
            .append(NewEvent {
                conv: conv.clone(),
                run: run.clone(),
                turn: None,
                kind: EventKind::RunFinished,
                payload: serde_json::json!({
                    "status": status,
                    "ms": now_ms().saturating_sub(started_ms),
                }),
                dedupe_key: Some(format!("job-finished-{}", run.0)),
            })
            .await;
        if let Err(e) = tx.commit().await {
            tracing::warn!(error = %e, "job ledger: run.finished 提交失败");
        }
    }

    async fn run_pinned(
        self: &Arc<Self>,
        channel: &str,
        chat: &str,
        title: &str,
        skill: serde_json::Value,
        polish: Option<String>,
        now: i64,
    ) {
        let name = skill["name"].as_str().unwrap_or_default().to_owned();
        let args = skill.get("args").cloned().unwrap_or_else(|| serde_json::json!({}));
        let header = format!(
            "⏰ 定时任务 · {}\n{title}",
            crate::schedule::format_local(now, self.cfg.tz_offset_min)
        );
        let Some(tool) = self.tools.get("run_skill") else {
            tracing::warn!("定时任务失败：没有 run_skill 工具（技能执行入口不可用）");
            let _ = self.reply(channel, chat, "❌ 定时任务失败：这项功能暂时不可用。").await;
            return;
        };
        let run = RunId(format!("job-{now}"));
        let conv = ConversationId(format!("job:{chat}"));
        let call = CallId(format!("job-{now}"));
        let started_ms = now_ms();
        // 账本：pinned 任务没有模型参与，但**必须留痕**（不变量 1）。
        // 否则崩溃后无法判断"跑过没跑过"，只能按 next_at 重排，可能重复或漏投。
        self.record_job_start(&conv, &run, &call, &name, &args, title, channel)
            .await;
        let ws = Workspace { run: run.clone(), root: self.cfg.workspace_root.clone() };
        let ctx = crate::tool::ToolCtx {
            conv: conv.clone(),
            actor: "job",
            outbox: &crate::tool::NullOutbox,
            docs: &crate::tool::NullDocReader,
            run: run.clone(),
            call: call.clone(),
            workspace: &ws,
            env: &*self.env,
            system_prompt: "",
            spawner: None,
            cancel: CancellationToken::new(),
        };
        // 定时任务也是后台执行：同样过车道，否则两个 pinned 任务同时编译
        // 会和前台 run 抢同一块 CPU。许可只罩住这次执行，不含后面的 polish run
        // （否则 polish 里的 exec 会等一个永远不释放的 compile 名额）。
        let executed = {
            let never = CancellationToken::new();
            let _lane = self.cfg.lanes.acquire(tool.lane(), &never).await;
            tool.execute(serde_json::json!({ "name": name, "args": args }), &ctx)
                .await
        };
        let body = match executed {
            Ok(out) => blocks_text(&out.content),
            Err(e) => {
                let msg = e.message.clone();
                self.record_job_end(&conv, &run, &call, "error", msg.clone(), started_ms)
                    .await;
                let _ = self.reply(channel, chat, &format!("{header}\n\n❌ 技能执行失败：{msg}")).await;
                return;
            }
        };

        let preview: String = body.chars().take(200).collect();
        self.record_job_end(&conv, &run, &call, "ok", preview, started_ms)
            .await;

        // 脚本只负责取数；分类/翻译/排版交给一次普通 run
        if let Some(instruction) = polish {
            let data: String = body.chars().take(12_000).collect();
            let inb = Inbound {
                channel: crate::ids::ChannelId(channel.to_owned()),
                conversation: chat.to_owned(),
                actor: chat.to_owned(),
                kind: InboundKind::Scheduled,
                text: Some(format!(
                    "{instruction}\n\n（数据来自技能 `{name}`，原文如下，不要编造条目）\n\n{data}"
                )),
                dedupe_key: format!("polish-{now}"),
                callback_id: None,
                msg: None,
                received_at: now,
                attachments: Vec::new(),
            };
            let end = self.handle_run(inb).await;
            if let Err(e) = &end {
                tracing::warn!(error = %e, "polish run failed");
            }
            self.notify_scheduled_outcome(title, &end).await;
            return;
        }

        let _ = self.notify(channel, chat, &format!("{header}\n\n{body}")).await;
    }

    fn start_distill(self: &Arc<Self>, mut inb: Inbound, run_id: String) {
        let me = Arc::clone(self);
        let ch = self.channel_for(&inb.channel);
        if me.cfg.distill_prompt.trim().is_empty() {
            let ch = Arc::clone(&ch);
            tokio::spawn(async move {
                if let Some(cb) = &inb.callback_id {
                    let _ = ch.ack(cb, "未配置沉淀流程").await;
                }
            });
            return;
        }
        tokio::spawn(async move {
            if let Some(cb) = &inb.callback_id {
                let _ = ch.ack(cb, "开始沉淀…").await;
            }
            // 按钮已点过：就地撤掉 keyboard，正文保留
            let key = format!("skill.btn:{run_id}");
            if let Ok(Some(msg_id)) = me.store.kv_get(&key).await {
                if !msg_id.is_empty() {
                    let _ = ch.clear_buttons(&inb.conversation, &MsgRef(msg_id)).await;
                }
                let _ = me.store.kv_set(&key, "").await;
            }
            inb.kind = InboundKind::Text;
            inb.callback_id = None;
            inb.text = Some(format!(
                "{}\n\n（来源 run：{run_id}；上一轮的脚本在 /ws，安装用 publish_skill）",
                me.cfg.distill_prompt
            ));
            // 每次点击都是新 run：换 dedupe key，避免与旧 run 的事件主键冲突
            inb.dedupe_key = format!("skill-{}", now_ms());
            if let Err(e) = me.handle_run(inb).await {
                tracing::warn!(error = %e, "distill run failed");
            }
        });
    }

    /// 发一条"系统通知"，同时写进账本（否则模型下次看不到自己发过什么）。
    async fn notify(&self, channel: &str, conversation: &str, text: &str) -> Result<(), ChannelError> {
        let key = format!("conv.epoch:{channel}:{conversation}");
        let epoch = self
            .store
            .kv_get(&key)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let conv = ConversationId(format!("{channel}:{conversation}:{epoch}"));
        let run = RunId(format!("notice-{}", now_ms()));
        if let Ok(mut tx) = self.store.begin_write().await {
            let _ = tx
                .append(crate::event::NewEvent {
                    conv,
                    run,
                    turn: None,
                    kind: crate::event::EventKind::MsgAssistant,
                    payload: serde_json::json!({ "text": text }),
                    dedupe_key: None,
                })
                .await;
            let _ = tx.commit().await;
        }
        self.reply(channel, conversation, text).await
    }

    async fn reply(&self, channel: &str, conversation: &str, text: &str) -> Result<(), ChannelError> {
        self.deliver_text(channel, conversation, text, REPLY_ATTEMPTS, REPLY_BUDGET_MS)
            .await
    }

    /// 纯文本投递（命令回复、审批提示、失败说明都走这里）。
    ///
    /// 单次 `deliver` 遇到 429/5xx 会按窗口退避重发：提示如果第一次就丢，
    /// 用户看到的就是"发了消息没反应"，而且没有任何线索可循。
    async fn deliver_text(
        &self,
        channel: &str,
        conversation: &str,
        text: &str,
        attempts: usize,
        budget_ms: u64,
    ) -> Result<(), ChannelError> {
        let ch = self.channel_for(&ChannelId(channel.to_owned()));
        let view = View {
            shard: 0,
            is_last: true,
            blocks: vec![Block::Paragraph(text.to_owned())],
            status: None,
            buttons: Vec::new(),
        };
        let mut waited = 0u64;
        let mut attempt = 0;
        loop {
            attempt += 1;
            match ch.deliver(conversation, view.clone()).await {
                Ok(_) => return Ok(()),
                Err(e) if e.is_transient() && attempt < attempts => {
                    let wait = (e.retry_hint_ms().unwrap_or(1_000) as u64).min(REPLY_WAIT_CAP_MS);
                    if waited + wait > budget_ms {
                        return Err(e);
                    }
                    waited += wait;
                    tracing::warn!(error = %e, attempt, wait, "提示发送失败，退避后重试");
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 把之前没送出去的失败提示补发一遍（`only` 限定某个会话）。
    async fn drain_notices(&self, only: Option<(&str, &str)>) {
        let n = crate::notice::drain(
            &*self.store,
            &self.channels,
            only,
            crate::ids::now_ms(),
        )
        .await;
        if n > 0 {
            tracing::info!(count = n, "失败提示已补发");
        }
    }
}

/// 附件的呈现：只给**沙盒内路径**和元信息，怎么处理由模型决定。
fn attachment_lines(items: &[crate::Attachment]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n附件（沙盒内只读，路径可直接给 exec 用）：\n");
    for a in items {
        let base = std::path::Path::new(&a.path)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| a.path.clone());
        out.push_str(&format!(
            "- /media/{base}（{}，{} KB，原名 {}）\n",
            a.mime,
            a.bytes / 1024,
            a.name
        ));
    }
    out
}

/// 把工具产物发到"发起这次 run 的会话"。
struct RunOutbox<'a> {
    channel: &'a dyn Channel,
    conversation: String,
}

#[async_trait::async_trait]
impl crate::tool::Outbox for RunOutbox<'_> {
    async fn send_file(
        &self,
        path: &str,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> Result<(), String> {
        self.channel
            .send_file(&self.conversation, path, name, mime, caption)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// 让工具读文档（文件库索引等）。
struct StoreDocs<'a> {
    store: &'a dyn Store,
}

#[async_trait::async_trait]
impl crate::tool::DocReader for StoreDocs<'_> {
    async fn list(&self, kind: &str, limit: usize) -> Result<Vec<crate::record::Doc>, String> {
        let mut rd = self.store.begin_read().await.map_err(|e| e.to_string())?;
        rd.list_docs(crate::record::DocQuery {
            scopes: Vec::new(),
            kinds: vec![kind.to_owned()],
            limit,
        })
        .await
        .map_err(|e| e.to_string())
    }

    async fn list_scoped(
        &self,
        kind: &str,
        scopes: &[String],
        limit: usize,
    ) -> Result<Vec<crate::record::Doc>, String> {
        let mut rd = self.store.begin_read().await.map_err(|e| e.to_string())?;
        rd.list_docs(crate::record::DocQuery {
            scopes: scopes.to_vec(),
            kinds: vec![kind.to_owned()],
            limit,
        })
        .await
        .map_err(|e| e.to_string())
    }

    async fn get(&self, id: &str) -> Result<Option<crate::record::Doc>, String> {
        let mut rd = self.store.begin_read().await.map_err(|e| e.to_string())?;
        rd.get_doc(crate::ids::DocId(id.to_owned())).await.map_err(|e| e.to_string())
    }

    async fn delete(&self, id: &str) -> Result<bool, String> {
        self.store
            .delete_doc(&crate::ids::DocId(id.to_owned()))
            .await
            .map_err(|e| e.to_string())
    }
}

fn blocks_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .map(|b| match b {
            Block::Paragraph(t) => t.clone(),
            Block::Code { text, .. } => text.clone(),
            Block::Divider => "---".to_owned(),
            Block::Image { alt, .. } => format!("[图片] {alt}"),
            Block::ToolCall { name, .. } => format!("[{name}]"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn summarize_args(args: &serde_json::Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    for key in ["argv", "script", "path", "name", "text"] {
        match args.get(key) {
            Some(serde_json::Value::Array(items)) => {
                let joined = items
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.is_empty() {
                    parts.push(joined);
                }
            }
            Some(serde_json::Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
            _ => {}
        }
    }
    let joined = if parts.is_empty() { args.to_string() } else { parts.join(" ") };
    let one_line = joined.replace('\n', " ");
    let count = one_line.chars().count();
    if count > 200 {
        format!("{}…", one_line.chars().take(200).collect::<String>())
    } else {
        one_line
    }
}




impl<S: Store, D: TurnDriver> ConversationActor<S, D> {
    /// 把"上一次做到哪里"压成一段可注入的简报。
    ///
    /// 原则：**只给结论与产物，不给过程**。子 agent 需要的是"已经有什么"，
    /// 不是把上一个会话的历史重放一遍（那等于把 token 花在复述上）。
    ///
    /// 支持两种来源：
    /// - `task-…`：后台任务 doc（跑完有 result.summary；没跑完就退回它的 child_conv）
    /// - `sub:…#n`：子会话，取最后两段 assistant 正文
    async fn prior_brief(&self, source: &str) -> Option<(String, String)> {
        if source.starts_with("sub:") {
            return self.brief_from_conv(source).await.map(|b| (source.to_owned(), b));
        }
        if !source.starts_with("task-") {
            return None;
        }
        let doc = self.list_tasks().await.into_iter().find(|d| d.id.0 == source)?;
        if let Some(s) = doc.payload["result"]["summary"].as_str() {
            if !s.trim().is_empty() {
                return Some((source.to_owned(), s.chars().take(1_600).collect()));
            }
        }
        // 被打断/失败：退回它名下的子会话，看有没有中途产出的正文。
        let child = doc.payload["child_conv"].as_str()?;
        let brief = self.brief_from_conv(child).await?;
        Some((format!("{source} → {child}"), brief))
    }

    async fn brief_from_conv(&self, conv: &str) -> Option<String> {
        let mut rd = self.store.begin_read().await.ok()?;
        // "最后两段"必须来自会话尾部，不能是开头那 40 轮
        let msgs = rd
            .recent_messages(ConversationId(conv.to_owned()), 40)
            .await
            .ok()?;
        let mut parts: Vec<String> = msgs
            .iter()
            .filter(|m| m.role == crate::record::Role::Assistant)
            .filter_map(|m| m.payload.get("text").and_then(|v| v.as_str()))
            .filter(|t| !t.trim().is_empty())
            .map(|t| t.trim().chars().take(800).collect::<String>())
            .collect();
        if parts.is_empty() {
            return None;
        }
        // 只要最后两段：更早的多半已经被后续结论覆盖
        let tail = parts.split_off(parts.len().saturating_sub(2));
        Some(tail.join("\n---\n"))
    }
}

/// 后台任务在 doc 容器里的种类与作用域（P4.3）。
/// 与 `remind` 同一条路：版本号 CAS、`/forget` 类操作直接复用。
const TASK_KIND: &str = "agent_task";
const TASK_SCOPE: &str = "task";

impl<S: Store, D: TurnDriver> ConversationActor<S, D> {
    /// 写/更新一条后台任务。失败只记日志：任务本身不该因为写账失败而卡住。
    async fn put_task_doc(&self, doc_id: &str, conv: &str, payload: serde_json::Value, version: u64) {
        let doc = crate::record::Doc {
            id: crate::ids::DocId(doc_id.to_owned()),
            kind: TASK_KIND.into(),
            scope: TASK_SCOPE.into(),
            payload,
            version,
            valid_from: now_ms(),
            valid_to: None,
        };
        let run = RunId(format!("job-{doc_id}"));
        let mut tx = match self.store.begin_write().await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, task = doc_id, "后台任务：写账失败");
                return;
            }
        };
        if let Err(e) = tx.upsert_doc(ConversationId(conv.to_owned()), run, doc).await {
            tracing::warn!(error = %e, task = doc_id, "后台任务：upsert 失败");
            return;
        }
        if let Err(e) = tx.commit().await {
            tracing::warn!(error = %e, task = doc_id, "后台任务：提交失败");
        }
    }

    async fn list_tasks(&self) -> Vec<crate::record::Doc> {
        match self.store.begin_read().await {
            Ok(mut rd) => rd
                .list_docs(crate::record::DocQuery {
                    scopes: vec![TASK_SCOPE.into()],
                    kinds: vec![TASK_KIND.into()],
                    limit: 100,
                })
                .await
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// 入队：立刻返回任务号。执行由 30s tick 在"前台静默"后领。
    pub async fn enqueue_agent_task(&self, spec: crate::agent::AgentSpec) -> Result<String, crate::agent::AgentError> {
        if !self.cfg.agents.enabled {
            return Err(crate::agent::AgentError::Disabled);
        }
        if let Some(msg) = self.budget_exceeded().await {
            return Err(crate::agent::AgentError::Other(msg));
        }
        let n = {
            let mut s = self.bg_seq.lock().unwrap();
            *s += 1;
            *s
        };
        let id = format!("task-{}-{n}", now_ms());
        let conv = spec.parent_conv.clone();
        // 预分配子会话：打断后任务表才知道"上次干到哪个会话"，重派时能带上进展。
        // 注意这只是**命名**，不是复跑原会话——重派仍是全新上下文 + 简报。
        let child_conv = match spec.child_conv.clone() {
            Some(c) => c,
            None => {
                let seq = {
                    let mut m = self.agent_seq.lock().unwrap();
                    let v = m.entry(conv.clone()).or_insert(0);
                    *v += 1;
                    *v
                };
                format!("sub:{conv}#{seq}")
            }
        };
        // 推结果要知道"发到哪个 chat"：conv 形如 `telegram:<chat>:<epoch>`，
        // 与审批卡取 chat 的规则一致。
        let chat = conv.split(':').nth(1).unwrap_or_default().to_owned();
        // 由"完成唤醒"的 run 再派的任务不再唤醒：否则 A 完成唤醒父、父又派 B、B 完成再唤醒……无限链。
        let notify = !self
            .resume_runs
            .lock()
            .unwrap()
            .contains(&spec.parent_run.0);
        let payload = serde_json::json!({
            "text": spec.task,
            "role": if spec.profile.name.is_empty() { "inherit".to_string() } else { spec.profile.name },
            "inputs": spec.inputs,
            "status": "pending",
            "conv": conv,
            "chat": chat,
            "attempts": 0,
            "created_at": now_ms(),
            "child_conv": child_conv,
            "continue_from": spec.continue_from,
            "max_turns": spec.max_turns,
            "max_tokens": spec.max_tokens,
            "wall_ms": spec.wall_ms,
            "notify": notify,
            "reported": false,
        });
        self.put_task_doc(&id, &spec.parent_conv, payload, 1).await;
        Ok(id)
    }

    /// 取消一条任务：pending 直接作废，running 打断（与 `/tasks cancel` 同一条路）。
    async fn cancel_one_task(&self, id: &str) -> Option<String> {
        if let Some(t) = self.bg_running.lock().unwrap().get(id).cloned() {
            t.cancel();
            return Some(format!("已请求取消 {id}"));
        }
        let doc = self.list_tasks().await.into_iter().find(|d| d.id.0 == id)?;
        if doc.payload["status"] == "pending" {
            let mut p = doc.payload.clone();
            p["status"] = serde_json::json!("cancelled");
            p["finished_at"] = serde_json::json!(crate::ids::now_ms());
            self.put_task_doc(
                id,
                doc.payload["conv"].as_str().unwrap_or_default(),
                p,
                doc.version + 1,
            )
            .await;
            return Some(format!("已取消 {id}"));
        }
        Some(format!(
            "{id} 已经结束（{}）",
            doc.payload["status"].as_str().unwrap_or("?")
        ))
    }

    /// 启动时收尾：上次 `running` 的任务只通知、不重跑（D4：External 永不自动重发）。
    pub async fn resume_agent_tasks(self: &Arc<Self>) -> usize {
        let mut n = 0;
        for doc in self.list_tasks().await {
            if doc.payload["status"] != "running" {
                continue;
            }
            let chat = doc.payload["chat"].as_str().unwrap_or_default().to_owned();
            let mut p = doc.payload.clone();
            p["status"] = serde_json::json!("interrupted");
            p["finished_at"] = serde_json::json!(now_ms());
            self.put_task_doc(&doc.id.0, &doc.payload["conv"].as_str().unwrap_or_default(), p, doc.version + 1)
                .await;
            // 人看一条消息；模型也要能看见——写成 msg.synthetic 进父会话账本，
            // 下一轮组装上下文时它就在历史里，不用等主人转述。
            let body = format!(
                "后台任务 `{}`（{}）被服务重启打断，结果未知。没有自动重跑（避免重复副作用）；                 需要继续时请重新派一次，或问主人要不要续。",
                doc.id.0,
                doc.payload["text"].as_str().unwrap_or("").lines().next().unwrap_or("")
            );
            let conv = doc.payload["conv"].as_str().unwrap_or_default().to_owned();
            let chan = conv.split(':').next().unwrap_or_default().to_owned();
            if !conv.is_empty() {
                if let Ok(mut tx) = self.store.begin_write().await {
                    let _ = tx
                        .append(NewEvent {
                            conv: ConversationId(conv),
                            run: RunId(format!("job-{}", doc.id.0)),
                            turn: None,
                            kind: EventKind::MsgSynthetic,
                            payload: serde_json::json!({
                                "reason": "agent_task_interrupted",
                                "content": body,
                            }),
                            dedupe_key: Some(format!("task-interrupted-{}", doc.id.0)),
                        })
                        .await;
                    let _ = tx.commit().await;
                }
            }
            if !chat.is_empty() {
                let _ = self
                    .reply(
                        &chan,
                        &chat,
                        &format!(
                            "⚠️ 后台任务 `{}` 被服务重启打断，结果未知（没有自动重跑，避免重复副作用）。\n需要的话说一声，我重新派一次。",
                            doc.id.0
                        ),
                    )
                    .await;
            }
            n += 1;
        }
        n
    }

    /// 30s tick：前台静默且没有 run 时，领一条 pending 开跑。
    pub async fn tick_agent_tasks(self: &Arc<Self>) -> usize {
        if !self.cfg.agents.enabled {
            return 0;
        }
        let now = now_ms();
        let idle_ms = (self.cfg.agents.background_idle_s as i64) * 1000;
        if idle_ms > 0 && now.saturating_sub(*self.last_active.lock().unwrap()) < idle_ms {
            return 0;
        }
        if !self.runs.lock().unwrap().is_empty() || !self.bg_running.lock().unwrap().is_empty() {
            return 0;
        }
        let docs = self.list_tasks().await;
        // FIFO：先派的先跑。`list_docs` 按 `valid_from DESC` 返回（新建/改过的在前），
        // 直接 `find` 会变成 LIFO——同时派两个子任务时后派的先跑，跟"派活队列"的直觉相反。
        // 这里按 `created_at` 升序取最早的一条；同一毫秒用 id 兜底（id 里带毫秒与序号）。
        let Some(doc) = pick_pending(&docs).cloned() else {
            return 0;
        };

        let mut p = doc.payload.clone();
        p["status"] = serde_json::json!("running");
        p["started_at"] = serde_json::json!(now);
        p["attempts"] = serde_json::json!(doc.payload["attempts"].as_u64().unwrap_or(0) + 1);
        self.put_task_doc(&doc.id.0, &doc.payload["conv"].as_str().unwrap_or_default(), p.clone(), doc.version + 1)
            .await;

        let token = CancellationToken::new();
        self.bg_running.lock().unwrap().insert(doc.id.0.clone(), token.clone());
        let me = Arc::clone(self);
        let id = doc.id.0.clone();
        tokio::spawn(async move {
            me.run_agent_task(id, p, token).await;
        });
        1
    }


    /// 所有后台任务都跑完后，叫醒父 agent 收尾（`[agents] resume_on_done`，默认开）。
    ///
    /// 为什么值得花这一轮：子 agent 的工具面窄、它写的结论是给"接手的人"看的，
    /// 而且父会话的上下文可能已经被别的聊天或 `/new` 冲掉——只有让父 agent 亲自看一遍，
    /// 才会把结论落成动作或一句人话。
    async fn maybe_wake_parent(self: &Arc<Self>, conv: &str, task_id: &str) {
        if !self.cfg.agents.resume_on_done {
            return;
        }
        let docs = self.list_tasks().await;
        let Some(me) = docs.iter().find(|d| d.id.0 == task_id) else { return };
        if me.payload["notify"] != serde_json::Value::Bool(true) {
            return; // 这一批本来就是被唤醒的 run 派的：只通知，不再唤醒
        }
        let chat = me.payload["chat"].as_str().unwrap_or_default().to_owned();
        if chat.is_empty() {
            return;
        }
        // 同一 chat 还有没跑完的 → 等它们一起，避免 A/B 各唤醒一次。
        // "在跑"以内存里的 `bg_running` 为准：doc 的 status 可能因进程被杀永远停在
        // running（真实事故：一条僵尸任务把后续所有唤醒都堵死）。
        let running: std::collections::HashSet<String> =
            self.bg_running.lock().unwrap().keys().cloned().collect();
        if wake_blocked(&docs, &running, &chat) {
            return;
        }
        let Some((ids, brief)) = resume_brief(&docs, &chat) else { return };

        // 先确认唤醒目标合法，**再**标记已上报——
        // 顺序反了就会"标记成已上报，却什么都没发"（真实 bug：chat 只有地址，解析出空通道）。
        let Some((channel, addr)) = wake_target(&chat, conv) else {
            tracing::warn!(task = task_id, chat = %chat, conv = %conv, "唤醒目标不完整，跳过");
            return;
        };

        // 标记已上报：唤醒失败也不重复刷同一份结论
        for id in &ids {
            if let Some(d) = docs.iter().find(|d| &d.id.0 == id) {
                let mut p = d.payload.clone();
                p["reported"] = serde_json::json!(true);
                self.put_task_doc(id, conv, p, d.version + 1).await;
            }
        }
        // `handle_run_inner` 会按 `conv.epoch:<channel>:<addr>` 重新取当前 epoch，
        // 所以 `/new` 之后唤醒也会落到新会话（不需要在这里固化 epoch）。
        let inb = Inbound {
            channel: crate::ids::ChannelId(channel),
            conversation: addr.clone(),
            // 私聊里 chat id 就是用户 id；群聊可能退化（唤醒仍会跑，只是按 member 判）。
            actor: addr,
            kind: InboundKind::Resume,
            text: Some(brief),
            dedupe_key: format!("resume-{task_id}-{}", now_ms()),
            callback_id: None,
            msg: None,
            received_at: now_ms(),
            attachments: Vec::new(),
        };
        tracing::info!(task = task_id, conv = %conv, "后台任务全部结束，唤醒父 agent");
        let me = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = me.handle_run(inb).await {
                tracing::warn!(error = %e, "唤醒父 agent 失败");
            }
        });
    }

    async fn run_agent_task(self: Arc<Self>, id: String, payload: serde_json::Value, token: CancellationToken) {
        let conv = payload["conv"].as_str().unwrap_or_default().to_owned();
        let chat = payload["chat"].as_str().unwrap_or_default().to_owned();
        let chan = conv.split(':').next().unwrap_or_default().to_owned();
        let text = payload["text"].as_str().unwrap_or_default().to_owned();
        let role = payload["role"].as_str().unwrap_or("inherit").to_owned();
        let inputs: Vec<String> = payload["inputs"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_owned())).collect())
            .unwrap_or_default();

        let spec = crate::agent::AgentSpec {
            parent_conv: conv.clone(),
            parent_run: RunId(format!("job-{id}")),
            task: text.clone(),
            inputs,
            profile: crate::agent::AgentProfile { name: role, ..Default::default() },
            system_prompt: Some(self.cfg.system_prompt.clone()),
            max_turns: payload["max_turns"].as_u64().unwrap_or(0) as u32,
            max_tokens: payload["max_tokens"].as_u64().unwrap_or(0),
            wall_ms: payload["wall_ms"].as_u64().unwrap_or(0),
            depth: 1,
            continue_from: payload["continue_from"].as_str().map(|s| s.to_owned()),
            child_conv: payload["child_conv"].as_str().map(|s| s.to_owned()),
        };

        let res = <Self as crate::agent::AgentSpawner>::spawn(&*self, spec, token.clone()).await;
        let status = match &res {
            Ok(c) => c.status,
            Err(_) => crate::agent::AgentStatus::Failed,
        };
        let mut p = payload.clone();
        p["status"] = serde_json::json!(status.as_str());
        p["finished_at"] = serde_json::json!(now_ms());
        match &res {
            Ok(c) => {
                p["result"] = serde_json::json!({
                    "summary": c.summary,
                    "child_conv": c.child_conv,
                    "pending_actions": c.pending_actions,
                });
            }
            Err(e) => {
                p["result"] = serde_json::json!({ "error": e.to_string() });
            }
        }
        // 用当前版本 +1，别猜：并发 tick 或人工取消都会改版本号。
        let version = self
            .list_tasks()
            .await
            .into_iter()
            .find(|d| d.id.0 == id)
            .map(|d| d.version + 1)
            .unwrap_or(2);
        self.put_task_doc(&id, &conv, p, version).await;
        self.bg_running.lock().unwrap().remove(&id);

        // 结论不仅推给人，也写进父会话账本：否则主人问"刚才那个任务怎样了"，
        // 模型完全不知道（它只看到过"已排入后台任务"那条）。
        let notice = match &res {
            Ok(c) => format!(
                "后台任务 `{id}` 已结束（{}）：\n{}",
                c.status.as_str(),
                c.render()
            ),
            Err(e) => format!("后台任务 `{id}` 失败：{e}"),
        };
        if let Ok(mut tx) = self.store.begin_write().await {
            let _ = tx
                .append(NewEvent {
                    conv: ConversationId(conv.clone()),
                    run: RunId(format!("job-{id}")),
                    turn: None,
                    kind: EventKind::MsgSynthetic,
                    payload: serde_json::json!({
                        "reason": "agent_task_done",
                        "content": notice,
                    }),
                    dedupe_key: Some(format!("task-done-{id}")),
                })
                .await;
            let _ = tx.commit().await;
        }

        if chat.is_empty() {
            return;
        }
        let first = text.lines().next().unwrap_or("后台任务");
        let msg = match &res {
            Ok(c) if c.status == crate::agent::AgentStatus::Done => {
                format!("⏱ 后台任务完成 · {first}\n\n{}", c.render())
            }
            Ok(c) => format!("⚠️ 后台任务未完成（{}）· {first}\n\n{}", c.status.as_str(), c.render()),
            Err(e) => format!("⚠️ 后台任务失败 · {first}\n{e}"),
        };
        let _ = self.reply(&chan, &chat, &msg).await;
        // 最后再唤醒父 agent：先让结论落进父会话账本，也避免和唤醒那一轮抢写事务
        // （抢输时 `begin_write` 失败会被静默跳过，synthetic 就丢了）。
        self.maybe_wake_parent(&conv, &id).await;
    }
}

/// 子 run 的审批门：**永不打扰人**。
///
/// 策略照旧生效，只是 `ask` 一律按拒绝处理——子 agent 没有通道，
/// 让它弹审批等于绕过治理（D19）。拒绝会走 Runner 的 denied 分支，
/// 子模型看到的是"已拒绝执行"，而不是一个挂住的 run。
struct ChildGate<'a> {
    tools: &'a ToolRegistry,
    policy: &'a crate::policy::ApprovalPolicy,
}

#[async_trait::async_trait]
impl crate::runner::ApprovalGate for ChildGate<'_> {
    async fn ask(
        &self,
        _conv: &ConversationId,
        _call: &CallId,
        tool: &str,
        args: &serde_json::Value,
        _role: ActorRole,
        _scheduled: bool,
    ) -> Result<crate::runner::GateOutcome, String> {
        use crate::runner::GateOutcome;
        let domain = self
            .tools
            .get(tool)
            .map(|t| t.domain())
            .unwrap_or(crate::policy::Domain::Sandbox);
        // 子 agent 没有通道：一律按 member 判定，且**永远不能走 Ask**。
        // 子 agent 需要审批的动作应当写进结论的 `[待父执行]`，由父会话去做（D19）。
        let entry_tool = self.tools.get(tool);
        // 子 agent 按 member 判（它没有通道；需要审批的事应写进结论的 [待父执行]）。
        let bounded = entry_tool
            .as_ref()
            .is_some_and(|t| t.preapproved_for(args, ActorRole::Member));
        let entry = matches!(
            entry_tool.as_ref().map(|t| t.command_entry(args, ActorRole::Member)),
            Some(crate::tool::EntryCheck::Allowed)
        );
        match self.policy.decide(ActorRole::Member, tool, domain, bounded, entry, false) {
            crate::policy::GateDecision::Allow => Ok(GateOutcome::Allowed),
            crate::policy::GateDecision::Deny(reason) => Ok(GateOutcome::Denied { reason }),
            // 子 agent 没有通道：Ask 与 Blocked 都只能是"拒绝"。
            // 它该做的是把这件事写进结论的 `[待父执行]`，由父会话在本轮决定做不做（D19）。
            crate::policy::GateDecision::Ask => {
                tracing::info!(tool, "child agent cannot request approval; denied");
                Ok(GateOutcome::Denied { reason: "子任务不能请求审批".into() })
            }
            crate::policy::GateDecision::Blocked { .. } => {
                Ok(GateOutcome::Denied { reason: "子任务不能请求审批".into() })
            }
        }
    }
}

/// 运行中的子 agent（`/agents` 用）。只活在内存里：重启后子 run 已经由
/// `run.finished(interrupted)` 收尾，不需要跨进程恢复这张表。
struct RunningAgent {
    parent_conv: String,
    task: String,
    started_ms: i64,
    cancel: CancellationToken,
}

/// 派发名额的 RAII 计数：任何退出路径（含 `?`）都会减回去。
struct SlotGuard {
    map: Arc<Mutex<HashMap<String, usize>>>,
    key: String,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Ok(mut m) = self.map.lock() {
            if let Some(n) = m.get_mut(&self.key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    m.remove(&self.key);
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl<S: Store, D: TurnDriver> crate::agent::AgentSpawner for ConversationActor<S, D> {
    async fn enqueue(
        &self,
        spec: crate::agent::AgentSpec,
    ) -> Result<String, crate::agent::AgentError> {
        // 之前只实现了 spawn，delegate(background=true) 走 trait 默认实现 →
        // 永远返回"当前实现不支持后台任务"（真实事故）。
        self.enqueue_agent_task(spec).await
    }

    async fn tasks(&self) -> Result<Vec<crate::agent::TaskInfo>, crate::agent::AgentError> {
        Ok(self
            .list_tasks()
            .await
            .into_iter()
            .map(|d| crate::agent::TaskInfo {
                id: d.id.0.clone(),
                status: d.payload["status"].as_str().unwrap_or("?").to_owned(),
                text: d.payload["text"].as_str().unwrap_or_default().to_owned(),
                created_ms: d.payload["created_at"].as_i64().unwrap_or(0),
                started_ms: d.payload["started_at"].as_i64(),
                child_conv: d.payload["child_conv"].as_str().map(|s| s.to_owned()),
                result: d.payload["result"]["summary"].as_str().map(|s| s.to_owned()),
            })
            .collect())
    }

    async fn cancel_task(&self, id: &str) -> Result<String, crate::agent::AgentError> {
        self.cancel_one_task(id)
            .await
            .ok_or_else(|| crate::agent::AgentError::Other(format!("没有这个任务：{id}")))
    }

    async fn spawn(
        &self,
        spec: crate::agent::AgentSpec,
        cancel: CancellationToken,
    ) -> Result<crate::agent::Conclusion, crate::agent::AgentError> {
        use crate::agent::{clip_summary, split_pending, AgentError, AgentStatus, Conclusion};

        let limits = &self.cfg.agents;
        if !limits.enabled {
            return Err(AgentError::Disabled);
        }
        if let Some(msg) = self.budget_exceeded().await {
            return Err(AgentError::Other(msg));
        }
        // 单层拓扑：只接受 1，其余一律拒绝（不在"再放松一点"上留口子）。
        if spec.depth != 1 {
            return Err(AgentError::Depth(spec.depth));
        }

        // 角色：只能从配置/角色目录取，模型只能点名。拼错就报错，不静默回退到 inherit。
        let effective = self.effective_roles();
        let role_name = spec.profile.name.trim();
        let role = if role_name.is_empty() || role_name == "inherit" {
            None
        } else {
            Some(effective.get(role_name).ok_or_else(|| {
                AgentError::Other(format!(
                    "未知角色：{role_name}（[agents.roles] 里没有配置）"
                ))
            })?)
        };

        // 名额：先占再减，任何早退都会经 SlotGuard 释放。
        let _slot = {
            let mut m = self.agent_slots.lock().unwrap();
            let n = m.entry(spec.parent_run.0.clone()).or_insert(0);
            if *n >= limits.max_per_run {
                return Err(AgentError::Quota(limits.max_per_run));
            }
            *n += 1;
            SlotGuard { map: Arc::clone(&self.agent_slots), key: spec.parent_run.0.clone() }
        };

        // agent 车道：同一时刻只跑一个子 agent（SBC 上 CPU 与模型连接都要让给前台）。
        let _agent_lane = self
            .cfg
            .lanes
            .acquire(crate::lanes::Lane::Agent, &cancel)
            .await
            .map_err(|_| AgentError::Cancelled)?;

        // 子会话 id：可以用入队时预分配的，但必须确实是本父会话名下的，
        // 否则等于让调用方指定任意会话（跨会话串数据）。
        let prefix = format!("sub:{}#", spec.parent_conv);
        let child_conv = match spec.child_conv.as_deref() {
            Some(c) if c.starts_with(&prefix) => c.to_owned(),
            _ => {
                let seq = {
                    let mut m = self.agent_seq.lock().unwrap();
                    let n = m.entry(spec.parent_conv.clone()).or_insert(0);
                    *n += 1;
                    *n
                };
                format!("{prefix}{seq}")
            }
        };
        let child_run = RunId(format!("{child_conv}-a{}", now_ms()));

        // 父账本：先把"派出去了"写下来，崩溃时才能对上号（D3）。
        {
            let mut tx = self.store.begin_write().await.map_err(|e| AgentError::Other(e.to_string()))?;
            tx.append(NewEvent {
                conv: ConversationId(spec.parent_conv.clone()),
                run: spec.parent_run.clone(),
                turn: None,
                kind: EventKind::AgentSpawned,
                payload: serde_json::json!({
                    "child_conv": child_conv,
                    "child_run": child_run.0,
                    "role": if role_name.is_empty() { "inherit" } else { role_name },
                    "task": clip_summary(&spec.task),
                    "depth": spec.depth,
                }),
                dedupe_key: Some(format!("agent-spawned-{}", child_run.0)),
            })
            .await
            .map_err(|e| AgentError::Other(e.to_string()))?;
            tx.commit().await.map_err(|e| AgentError::Other(e.to_string()))?;
        }

        // 工具集三层收窄：`[agents] tools` → 角色 → profile。只能更窄，不能更宽。
        // `only()` 内部还会剔掉 tier ≥ 1（含 delegate），递归在工具集这层也不可能。
        let mut allowed: Vec<String> = match role.and_then(|r| r.tools.as_ref()) {
            Some(role_tools) => limits
                .tools
                .iter()
                .filter(|n| role_tools.contains(n))
                .cloned()
                .collect(),
            None => limits.tools.clone(),
        };
        if let Some(names) = &spec.profile.tools {
            allowed.retain(|n| names.contains(n));
        }
        let child_tools = self.tools.only(&allowed);

        let mut system = spec
            .system_prompt
            .clone()
            .unwrap_or_else(|| self.cfg.system_prompt.clone());
        // 接手背景：只给上次的结论与产物，不给整段历史——省 token，也不污染角色提示。
        if let Some(src) = spec.continue_from.as_deref() {
            if let Some((label, brief)) = self.prior_brief(src).await {
                system.push_str(&format!(
                    "\n\n【接手说明】这是继续之前的工作（来源：{label}），不要从零开始。\n\
                     上次的进展（节选）：\n{brief}\n\
                     先确认这些成果还在（/ws 下的文件、已落盘的产物），能复用就直接复用；\
                     缺什么补什么，不要重复已经做完的步骤。"
                ));
            } else {
                tracing::info!(source = src, "continue_from 找不到可复用的进展，按新任务处理");
            }
        }

        // 角色段追加在父前缀之后：前缀字节不变，provider 的 prompt cache 还能命中。
        if let Some(prompt) = role.and_then(|r| r.system_prompt.as_ref()) {
            if !prompt.trim().is_empty() {
                system.push_str("\n\n");
                system.push_str(prompt.trim());
            }
        }
        let my_tools: Vec<String> =
            child_tools.specs().into_iter().map(|s| s.name).collect();
        system.push_str(&format!(
            "\n\n你这次能用的工具只有：{}。\n\
             不在这个列表里的能力（联网、发消息、装依赖、改配置…）就是没有——直接说明，\
             不要反复尝试，也不要为了绕开它去写别的代码。\n",
            my_tools.join(" / ")
        ));
        system.push_str(
            "\n\n你现在是子 agent（depth 1），只做下面这一件事。\n\
             - 你看不到父会话的历史：缺信息就写进结论，不要猜。\n\
             - 需要用户确认、发消息、打印、装依赖、改配置的动作你做不到，也不要去试。\n\
             - 最终回复只写结论，不要复述过程，固定这个形状：\n\
             结论：<做了什么、查到什么，用户能直接读>\n\
             产物：<路径，没有就写「无」>\n\
             [待父执行]\n\
             - <需要父会话替你完成的动作，如 publish_skill(name)；没有就写「- 无」>\n",
        );
        if !spec.inputs.is_empty() {
            system.push_str("\n可用输入（/ws 下的文件）：\n");
            for p in &spec.inputs {
                system.push_str("- ");
                system.push_str(p);
                system.push('\n');
            }
        }

        let pick = |explicit: u64, role: u64, default: u64| {
            if explicit > 0 {
                explicit
            } else if role > 0 {
                role
            } else {
                default
            }
        };
        let max_turns = pick(
            spec.max_turns as u64,
            role.map(|r| r.max_turns).unwrap_or(0) as u64,
            limits.max_turns as u64,
        ) as u32;
        let max_tokens = pick(
            spec.max_tokens,
            role.map(|r| r.max_tokens).unwrap_or(0),
            limits.max_tokens,
        );
        let wall_ms = pick(spec.wall_ms, role.map(|r| r.wall_ms).unwrap_or(0), limits.wall_ms);
        if wall_ms == 0 {
            // 0 = 不限（只有**全局** [agents] wall_ms 能表达这个意思；角色里写 0 是"继承"）。
            // 子 run 没有父那套卡死检测，所以这里明确提醒：卡住会一直占着 agent 车道。
            tracing::warn!(
                child = %child_conv,
                "子 agent 墙钟不限（[agents] wall_ms=0）：卡住时会一直占着 agent 车道"
            );
        }
        let model = spec
            .profile
            .model
            .clone()
            .or_else(|| role.and_then(|r| r.model.clone()))
            .unwrap_or_else(|| self.cfg.model.clone());
        // 子 agent 也要知道自己的回合上限：否则会在最后一轮才发现做不完，结论里什么都没留下。
        system.push_str(&format!(
            "\n\n你这次最多 {max_turns} 个回合（一次回合 = 一次模型调用）。\
             做不完就把「已完成 / 未完成 / 卡在哪」写进结论，不要撑到最后一轮还说不清。\n"
        ));
        let budget_tokens = self.history_budget_tokens(&system);

        let req = RunRequest {
            conv: ConversationId(child_conv.clone()),
            run: child_run.clone(),
            text: spec.task.clone(),
            model,
            max_turns,
            wall_clock_ms: wall_ms,
            system_prompt: Some(system),
            actor: "agent".into(),
            images: Vec::new(),
            workspace: Workspace { run: child_run.clone(), root: self.cfg.workspace_root.clone() },
            context_budget_tokens: budget_tokens,
            token_budget: Some(max_tokens),
            // 子 agent 没有通道：按最严格的一档判定，且它本来就不能走 Ask（D19）。
            role: ActorRole::Member,
            scheduled: false,
        };

        let docs = StoreDocs { store: &*self.store };
        let gate = ChildGate { tools: &child_tools, policy: &self.cfg.policy };
        let runner = Runner {
            store: &*self.store,
            driver: &*self.driver,
            tools: &child_tools,
            env: &*self.env,
            lanes: &self.cfg.lanes,
            spawner: None, // 结构上禁止递归
            gate: Some(&gate),
            outbox: None, // 子 agent 不能直接发文件
            docs: Some(&docs),
        };

        // 子 run 的事件不渲染到父消息（会把界面和上下文搅乱），但也不能全丢：
        // 抽干它，把"第几轮 / 在跑什么工具"记进进度表，父状态行和 /agents 用。
        let pair = EventSink::channel(128);
        let progress = Arc::clone(&self.agent_progress);
        let pump_key = child_conv.clone();
        let pump = tokio::spawn(async move {
            let mut rx = pair.rx;
            let mut turn = 0u32;
            while let Some(ev) = rx.recv().await {
                let text = match ev {
                    crate::driver::StreamEvent::TurnStarted { turn_no } => {
                        turn = turn_no;
                        format!("第 {turn} 轮 · 思考中")
                    }
                    crate::driver::StreamEvent::ToolStarted { name, .. } => {
                        format!("第 {turn} 轮 · 执行 {name}")
                    }
                    crate::driver::StreamEvent::ToolFinished { ok, .. } => {
                        format!("第 {turn} 轮 · {} 完成", if ok { "工具" } else { "失败" })
                    }
                    crate::driver::StreamEvent::Restarted => {
                        format!("第 {turn} 轮 · 重试中")
                    }
                    _ => continue,
                };
                progress.lock().unwrap().insert(pump_key.clone(), text);
            }
        });

        // 独立取消令牌：父取消照样联动（linker），但 `/agents cancel` 也能只杀子任务。
        let child_cancel = CancellationToken::new();
        let link = {
            let parent = cancel.clone();
            let child = child_cancel.clone();
            tokio::spawn(async move {
                parent.cancelled().await;
                child.cancel();
            })
        };
        self.agents_running.lock().unwrap().insert(
            child_conv.clone(),
            RunningAgent {
                parent_conv: spec.parent_conv.clone(),
                task: clip_summary(&spec.task),
                started_ms: now_ms(),
                cancel: child_cancel.clone(),
            },
        );

        let _scope = AgentScope {
            running: Arc::clone(&self.agents_running),
            progress: Arc::clone(&self.agent_progress),
            key: child_conv.clone(),
        };
        let res = runner.run(req, pair.sink, child_cancel).await;
        pump.abort();
        link.abort();
        let (status, summary) = match res {
            Ok(out) => {
                let status = match out.status {
                    RunStatus::Done => AgentStatus::Done,
                    RunStatus::Cancelled => AgentStatus::Cancelled,
                    RunStatus::Failed => AgentStatus::Failed,
                    // 子 agent 触不到审批门（`ChildGate` 一律拒绝 ask），所以正常不会走到这里；
                    // 真出现就按失败呈现，别伪装成"被取消"。
                    RunStatus::Blocked => AgentStatus::Failed,
                };
                (status, out.text)
            }
            Err(crate::runner::RunnerError::Budget(m)) => {
                let status = if m.contains("wall clock") {
                    AgentStatus::Timeout
                } else {
                    AgentStatus::Budget
                };
                (status, format!("子任务中止：{m}"))
            }
            Err(crate::runner::RunnerError::Engine(crate::error::EngineError::Cancelled)) => {
                (AgentStatus::Cancelled, "子任务被取消".to_owned())
            }
            Err(e) => (AgentStatus::Failed, format!("子任务失败：{e}")),
        };

        let (body, pending) = split_pending(&summary);
        let conclusion = Conclusion {
            status,
            summary: clip_summary(if body.trim().is_empty() { &summary } else { &body }),
            child_conv: child_conv.clone(),
            child_run: child_run.0.clone(),
            artifacts: Vec::new(),
            pending_actions: pending,
            usage: crate::driver::UsageSnapshot::default(),
        };

        if let Ok(mut tx) = self.store.begin_write().await {
            let _ = tx
                .append(NewEvent {
                    conv: ConversationId(spec.parent_conv.clone()),
                    run: spec.parent_run.clone(),
                    turn: None,
                    kind: EventKind::AgentConcluded,
                    payload: serde_json::json!({
                        "child_conv": child_conv,
                        "child_run": conclusion.child_run,
                        "status": conclusion.status.as_str(),
                        "summary": conclusion.summary,
                        "pending_actions": conclusion.pending_actions,
                    }),
                    dedupe_key: Some(format!("agent-concluded-{}", conclusion.child_run)),
                })
                .await;
            let _ = tx.commit().await;
        }

        Ok(conclusion)
    }
}

impl<S: Store, D: TurnDriver> ConversationActor<S, D> {
    /// 运行结束后：把草稿提案变成 `Permission` 审批，并逐个绑定通知 owner。
    ///
    /// 提案是**文件**（`capability` 写的草稿），审批是**账本**（approvals + `approval.*` 事件）：
    /// 批准之后才由内核调用 `CommandAdmin::install` 落盘（D31 §7）。
    async fn publish_command_proposals(&self, inb: &Inbound) {
        let Some(admin) = &self.cfg.commands else { return };
        let pending = admin.pending();
        if pending.is_empty() {
            return;
        }
        let Some(owner) = self.cfg.identity.owner.clone() else {
            tracing::warn!("有命令条目提案，但没配 [identity] owner，无法审批");
            return;
        };
        let requester = self.cfg.identity.resolve(&inb.channel.0, &inb.actor);
        for p in pending {
            // 同一条目同一份正文只通知一次（否则每轮都重发）
            let key = format!("{}:{}", p.name, p.hash);
            if !self.proposal_seen.lock().unwrap().insert(key) {
                continue;
            }
            let what = if p.body.is_some() { "新增" } else { "删除" };
            let id = match self
                .store
                .create_approval(NewApproval {
                    conv: ConversationId(inb.conversation.clone()),
                    call: CallId(format!("proposal-{}", p.name)),
                    action: format!("{what}命令条目 `{}`", p.name),
                    scope: "command".into(),
                    ttl_s: PERMISSION_TTL_S,
                    kind: crate::record::ApprovalKind::Permission,
                    requester: requester.clone(),
                    entry_name: Some(p.name.clone()),
                    entry_hash: Some(p.hash.clone()),
                })
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(error = %e, entry = %p.name, "创建提案审批失败");
                    continue;
                }
            };
            let text = crate::copy::command_proposal(what, &p.summary, &id.0);
            for b in self.cfg.identity.channels(&owner) {
                let ch = self.channel_for(&ChannelId(b.channel.clone()));
                let view = crate::view::View {
                    blocks: vec![crate::view::Block::Paragraph(text.clone())],
                    ..Default::default()
                };
                if let Err(e) = ch.deliver(&b.addr, view).await {
                    tracing::warn!(error = %e, channel = %b.channel, "提案通知发送失败");
                }
            }
        }
    }

    /// 家人建了"到点会自己跑模型"的提醒（`text`，或 `skill` + `polish`）→ 通知 owner 一次。
    ///
    /// 为什么不拦：到点那一轮继承**创建者的主体角色**，所以能力面不会超过他本人在场时的
    /// 范围；把形态拦掉等于家人永远用不了需要模型的提醒（D30 §7 的目标是家人零审批，
    /// 不是把家人变成只能收静态消息）。无人值守这件事用"让人看得见"来管。
    pub async fn notify_member_model_reminders(&self, inb: &Inbound, role: ActorRole) {
        if role == ActorRole::Owner {
            return;
        }
        let Some(owner) = self.cfg.identity.owner.clone() else { return };
        let docs = match self.store.begin_read().await {
            Ok(mut rd) => rd
                .list_docs(crate::record::DocQuery {
                    scopes: Vec::new(),
                    kinds: vec!["reminder".into()],
                    limit: 200,
                })
                .await
                .unwrap_or_default(),
            Err(_) => return,
        };
        // 只看本轮创建的（留 2s 余量，避免时间戳边界）
        let cutoff = inb.received_at.saturating_sub(2_000);
        for d in docs {
            if d.payload["created_at"].as_i64().unwrap_or(0) < cutoff {
                continue;
            }
            let runs_model = d.payload["message"]
                .as_str()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
                || (d.payload["skill"].is_object()
                    && d.payload["polish"].as_str().is_some_and(|s| !s.trim().is_empty()));
            if !runs_model {
                continue;
            }
            if !self.notified_reminders.lock().unwrap().insert(d.id.0.clone()) {
                continue;
            }
            let text = d.payload["text"].as_str().unwrap_or("").chars().take(80).collect::<String>();
            let next = d.payload["next_at"].as_i64().unwrap_or(0);
            let msg = crate::copy::member_model_reminder(
                &text,
                &crate::schedule::format_local(next, self.cfg.tz_offset_min),
            );
            for b in self.cfg.identity.channels(&owner) {
                let ch = self.channel_for(&ChannelId(b.channel.clone()));
                let _ = ch
                    .deliver(
                        &b.addr,
                        crate::view::View {
                            blocks: vec![crate::view::Block::Paragraph(msg.clone())],
                            ..Default::default()
                        },
                    )
                    .await;
            }
        }
    }

    /// 到点这一轮需要审批（没人能点）→ 立刻告诉 owner，而不是等 10 分钟超时。
    ///
    /// 只对"同一个会话 + 同一个工具"报一次：一条任务里连续试五次同一个工具不该刷屏。
    async fn notice_scheduled_needs_approval(&self, tool: &str, conv: &ConversationId) {
        let key = format!("{}|{}", conv.0, tool);
        if !self.notified_scheduled_asks.lock().unwrap().insert(key) {
            return;
        }
        let Some(owner) = self.cfg.identity.owner.clone() else { return };
        let _ = tool; // 具体工具名只进日志/账本，不进来给用户看的这句话
        let msg = crate::copy::scheduled_needs_approval();
        for b in self.cfg.identity.channels(&owner) {
            let ch = self.channel_for(&ChannelId(b.channel.clone()));
            let _ = ch
                .deliver(&b.addr, crate::view::View {
                    blocks: vec![crate::view::Block::Paragraph(msg.clone())],
                    ..Default::default()
                })
                .await;
        }
    }

    /// 定时任务没跑成（失败/被挡/取消）→ 告诉 owner，别让后台失败无声无息。
    ///
    /// 创建者本来就会收到那一轮自己的回复；这条是给"能修它的人"的。
    async fn notify_scheduled_outcome(&self, title: &str, end: &Result<RunEnd, ChannelError>) {
        let what = match end {
            Ok(RunEnd::Done) => return,
            Ok(RunEnd::Failed) => "失败",
            Ok(RunEnd::Cancelled) => "被取消",
            Ok(RunEnd::Blocked) => "被权限挡住",
            Err(_) => "出错",
        };
        let Some(owner) = self.cfg.identity.owner.clone() else { return };
        let msg = crate::copy::scheduled_outcome(title, what);
        for b in self.cfg.identity.channels(&owner) {
            let ch = self.channel_for(&ChannelId(b.channel.clone()));
            let _ = ch
                .deliver(&b.addr, crate::view::View {
                    blocks: vec![crate::view::Block::Paragraph(msg.clone())],
                    ..Default::default()
                })
                .await;
        }
    }

    /// 同一形状被挡到第 2 次（24h 内）时，给主人发一条**一次性的**提示（D30 §8）。
    ///
    /// 只记内存：这是"要不要开口子"的线索，不是账本事实；重启后重新计数即可。
    async fn note_blocked(&self, tool: &str, domain: crate::policy::Domain) {
        const WINDOW_MS: i64 = 24 * 3600 * 1000;
        let key = format!("{}|{}", tool, domain.as_str());
        let now = now_ms();
        let fire = {
            let mut g = self.blocked_shapes.lock().unwrap();
            let e = g.entry(key).or_insert((now, 0, false));
            if now - e.0 > WINDOW_MS {
                *e = (now, 0, false);
            }
            e.1 += 1;
            if e.1 >= 2 && !e.2 {
                e.2 = true;
                true
            } else {
                false
            }
        };
        if !fire {
            return;
        }
        let Some(owner) = self.cfg.identity.owner.clone() else { return };
        let text = format!(
            "想做的动作已经连续被挡了两次（`{tool}`，24 小时内）。\n\n             这通常意味着需要一个长期能力：可以让有权限的账号加一条命令条目，             或者直接用有权限的账号来处理。我不再重复提醒。"
        );
        for b in self.cfg.identity.channels(&owner) {
            let ch = self.channel_for(&ChannelId(b.channel.clone()));
            let _ = ch.deliver(&b.addr, crate::view::View {
                blocks: vec![crate::view::Block::Paragraph(text.clone())],
                ..Default::default()
            }).await;
        }
    }

    /// 能力面变更必须留痕：`command.installed` / `command.removed` + 审批 id + 指纹。
    async fn log_command_change(&self, id: &ApprovalId, name: &str, hash: &str, kind: EventKind) {
        let kind_str = kind.as_str();
        let Ok(mut tx) = self.store.begin_write().await else { return };
        let _ = tx
            .append(NewEvent {
                conv: ConversationId("__commands__".into()),
                run: RunId("__commands__".into()),
                turn: None,
                kind,
                payload: serde_json::json!({
                    "name": name, "hash": hash, "approval_id": id.0,
                }),
                dedupe_key: Some(format!("{}-{}-{}", kind_str, name, hash)),
            })
            .await;
        let _ = tx.commit().await;
    }

    /// 主人批准/拒绝了一条 `Permission`：装/删条目并清掉草稿。返回一句给主人的补充说明。
    ///
    /// 三道保险：草稿必须还在、指纹必须与批准时一致（防止"批准后被改"）、安装只增不改。
    async fn apply_permission(&self, id: &ApprovalId, approved: bool) -> Option<String> {
        let info = self.store.approval_info(id).await.ok().flatten()?;
        if info.kind != crate::record::ApprovalKind::Permission {
            return None;
        }
        let Some(admin) = &self.cfg.commands else {
            return Some(crate::copy::NO_INSTALLER.into());
        };
        let Some(name) = info.entry_name.clone() else {
            return Some(crate::copy::PROPOSAL_NO_NAME.into());
        };
        if !approved {
            let _ = admin.discard(&name);
            return Some(crate::copy::PROPOSAL_DISCARDED.into());
        }
        let pending = admin.pending().into_iter().find(|p| p.name == name);
        let msg = match pending {
            None => crate::copy::PROPOSAL_GONE.to_owned(),
            Some(p) if Some(&p.hash) != info.entry_hash.as_ref() => {
                crate::copy::PROPOSAL_CHANGED.to_owned()
            }
            Some(p) => match &p.body {
                Some(body) => match admin.install(&name, body) {
                    Ok(()) => {
                        let _ = admin.discard(&name);
                        self.log_command_change(id, &name, &p.hash, EventKind::CommandInstalled)
                            .await;
                        crate::copy::install_ok(&p.summary)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, entry = %name, "命令条目安装失败");
                        crate::copy::INSTALL_FAILED.to_owned()
                    }
                },
                None => match admin.remove(&name) {
                    Ok(()) => {
                        let _ = admin.discard(&name);
                        self.log_command_change(id, &name, &p.hash, EventKind::CommandRemoved)
                            .await;
                        crate::copy::remove_ok(&p.summary)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, entry = %name, "命令条目删除失败");
                        crate::copy::REMOVE_FAILED.to_owned()
                    }
                },
            },
        };
        Some(msg)
    }
}

#[async_trait::async_trait]
impl<S: Store, D: TurnDriver> ApprovalGate for ConversationActor<S, D> {
    async fn ask(
        &self,
        conv: &ConversationId,
        call: &CallId,
        tool: &str,
        args: &serde_json::Value,
        role: ActorRole,
        scheduled: bool,
    ) -> Result<crate::runner::GateOutcome, String> {
        use crate::runner::GateOutcome;
        let domain = self
            .tools
            .get(tool)
            .map(|t| t.domain())
            .unwrap_or(crate::policy::Domain::Sandbox);
        let entry = self.tools.get(tool);
        // "结构上有界"由工具自己核对数据后声明（D22 / 命令条目 D31）；
        // "家人也能免审"必须额外显式声明，默认 false（否则 host 的 always 路径会漏给家人）。
        let bounded = entry.as_ref().is_some_and(|t| t.preapproved_for(args, role));
        let member_safe = entry.as_ref().is_some_and(|t| t.member_safe());
        // 命令条目（D31）：命中且对当前主体开放 → 免审；是条目工具但这条不合法 →
        // 直接 Blocked（不是发卡）。其余工具返回 NotApplicable，走原来的判定。
        let entry = match entry.map(|t| t.command_entry(args, role)) {
            Some(crate::tool::EntryCheck::Allowed) => true,
            Some(crate::tool::EntryCheck::Denied(reason)) => {
                tracing::info!(tool, %reason, "command entry rejected");
                return Ok(GateOutcome::Blocked {
                    reason: "NotAuthorized".into(),
                    hint: reason,
                });
            }
            _ => false,
        };
        match self.cfg.policy.decide(role, tool, domain, bounded, entry, member_safe) {
            crate::policy::GateDecision::Allow => {
                if bounded && role == ActorRole::Owner {
                    tracing::info!(tool, "preapproved by data (grant=always / command entry)");
                }
                return Ok(GateOutcome::Allowed);
            }
            crate::policy::GateDecision::Deny(reason) => {
                tracing::info!(tool, %reason, "denied by policy");
                return Ok(GateOutcome::Denied { reason });
            }
            crate::policy::GateDecision::Blocked { reason, hint } => {
                // 家人到域上限：不建审批行、不发卡，直接把结构化原因交回（D30 §8）。
                tracing::info!(tool, ?reason, "blocked by policy");
                if reason == crate::policy::BlockedReason::MemberCeiling {
                    self.note_blocked(tool, domain).await;
                }
                return Ok(GateOutcome::Blocked {
                    reason: format!("{:?}", reason),
                    hint,
                });
            }
            crate::policy::GateDecision::Ask => {
                if scheduled {
                    // 到点没人能点：发卡只会白等 10 分钟，还会把整轮拖垮。
                    // 直接跳过这一步，并告诉 owner"这条任务需要审批"（D30 §7）。
                    tracing::warn!(tool, "scheduled run needs approval; skipped");
                    self.notice_scheduled_needs_approval(tool, conv).await;
                    return Ok(GateOutcome::Denied {
                        reason: "定时任务里不能请求审批，这一步已跳过".into(),
                    });
                }
            }
        }
        let hint = self.tools.get(tool).and_then(|t| t.approval_hint(args));
        let brief = summarize_args(args);
        // 模型给的"人话"（`_approval` 是保留字段，执行前会被剥掉，见 runner）
        let why = args
            .pointer("/_approval/why")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let impact = args
            .pointer("/_approval/impact")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // 账本里记"人话"，事后翻审批记录才看得懂
        let action = match (why, &hint) {
            (Some(w), _) => format!("{tool} · {w}"),
            (None, Some(h)) => format!("{tool} {h}"),
            (None, None) => format!("{tool} {brief}"),
        };
        let id = self
            .store
            .create_approval(NewApproval {
                conv: conv.clone(),
                call: call.clone(),
                action,
                scope: "workspace".into(),
                ttl_s: APPROVAL_TTL_S,
                // 这条是"执行这一次动作"：短 TTL，批准后由 runner 继续执行。
                kind: crate::record::ApprovalKind::Confirm,
                // 门只有会话键，拿不到发送者；审计用 raw actor 只会是一串 chat id，
                // 所以这里留空，真正的发起者在 `run.started` 里。
                requester: String::new(),
                entry_name: None,
                entry_hash: None,
            })
            .await
            .map_err(|e| e.to_string())?;

        let chat = conv.0.split(':').nth(1).unwrap_or_default().to_owned();
        // 三段式：做什么 / 影响面 / 命令。给不看代码的人判断（D28）
        let mut text = format!("{}\n\n", crate::copy::APPROVAL_ASK);
        match why {
            Some(w) => {
                text.push_str(w);
                text.push('\n');
            }
            None => text.push_str("（模型未说明这条要做什么）\n"),
        }
        if let Some(i) = impact {
            text.push_str(&format!("影响：{i}\n"));
        }
        if let Some(h) = &hint {
            text.push_str(&format!("说明：{h}\n"));
        }
        // 审批卡保留工具名：它只有主人能看到，而"批准哪一项"必须可辨认（D28 三段式）。
        // 给用户看的**通知**（不是审批卡）不写实现名词，见 `copy`。
        text.push_str(&format!("工具：{tool}\n"));
        if !brief.is_empty() {
            text.push_str(&format!("命令：{brief}\n"));
        }
        // 短码审批：同一会话同一时刻只有一条待审批，用会话键记下来
        self.pending_approval
            .lock()
            .unwrap()
            .insert(Self::pending_key(&conv.0), id.0.clone());
        let ch = self.channel_for(&ChannelId(
            conv.0.split(':').next().unwrap_or_default().to_owned(),
        ));
        let card = ch
            .deliver_prompt(
                &chat,
                crate::view::Prompt {
                    text,
                    choices: vec![
                        crate::view::Choice {
                            id: id.0.clone(),
                            label: "✅ 允许".into(),
                            value: "y".into(),
                        },
                        crate::view::Choice {
                            id: id.0.clone(),
                            label: "❌ 拒绝".into(),
                            value: "n".into(),
                        },
                    ],
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        self.store
            .attach_approval_card(&id, &chat, &card)
            .await
            .map_err(|e| e.to_string())?;

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.approvals.lock().unwrap().insert(id.0.clone(), tx);
        match tokio::time::timeout(Duration::from_secs(APPROVAL_TTL_S), rx).await {
            Ok(Ok(true)) => Ok(GateOutcome::Allowed),
            Ok(Ok(false)) => Ok(GateOutcome::Denied { reason: "未获批准".into() }),
            _ => {
                self.approvals.lock().unwrap().remove(&id.0);
                self.clear_pending(&conv.0, &id.0);
                let _ = self.store.resolve_approval(&id, false, "timeout").await;
                let _ = ch
                    .clear_prompt(&chat, &card, "⏱ 审批超时，已拒绝执行。")
                    .await;
                Ok(GateOutcome::Denied { reason: "审批超时".into() })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentScope, RunScope, RunningAgent, attachment_lines, cache_suffix, model_usage_line,
        pick_pending, resume_brief, summarize_args, usage_line, wake_blocked, wake_target,
    };
    use crate::record::UsageTotal;

    /// 早退（`?` / panic）时也必须停 typing、摘掉 runs 条目，
    /// 否则：界面一直"正在输入"、`/status` 永远"运行中"。
    #[test]
    fn run_scope_cleans_up_on_drop() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use tokio_util::sync::CancellationToken;

        let runs = Arc::new(Mutex::new(HashMap::new()));
        let token = CancellationToken::new();
        runs.lock().unwrap().insert("1000".to_owned(), token.clone());
        let typing = CancellationToken::new();
        {
            let _scope = RunScope {
                runs: Arc::clone(&runs),
                typing_map: Arc::new(Mutex::new(HashMap::new())),
                conversation: "1000".to_owned(),
                typing: typing.clone(),
                typing_task: None,
            };
        }
        assert!(runs.lock().unwrap().is_empty(), "drop 后 runs 条目应被摘掉");
        assert!(typing.is_cancelled(), "drop 后 typing 应停止");
        assert!(!token.is_cancelled(), "不该动 run 自己的取消令牌");
    }

    #[test]
    fn attachments_are_listed_with_sandbox_paths() {
        let items = vec![crate::Attachment {
            path: "/home/u/media/abc.pdf".into(),
            name: "通知.pdf".into(),
            mime: "application/pdf".into(),
            digest: "abc".into(),
            bytes: 2048,
        }];
        let text = attachment_lines(&items);
        assert!(text.contains("/media/abc.pdf"), "{text}");
        assert!(text.contains("application/pdf"), "{text}");
        assert!(text.contains("原名 通知.pdf"), "{text}");
        assert!(attachment_lines(&[]).is_empty());
    }

    #[test]
    fn summarize_prefers_argv_and_flattens_newlines() {
        let args = serde_json::json!({ "argv": ["ls", "-la", "/inbox"] });
        assert_eq!(summarize_args(&args), "ls -la /inbox");

        let args = serde_json::json!({ "script": "echo a\necho b" });
        assert_eq!(summarize_args(&args), "echo a echo b");
    }

    #[test]
    fn summarize_falls_back_to_json_and_truncates() {
        let args = serde_json::json!({ "k": 1 });
        assert!(summarize_args(&args).contains("\"k\""));
        let long = serde_json::json!({ "text": "x".repeat(300) });
        assert!(summarize_args(&long).ends_with('…'));
    }

    #[test]
    fn usage_shows_cache_hit_rate_only_when_reported() {
        let with_cache = UsageTotal {
            prompt_tokens: 20_000,
            completion_tokens: 500,
            cache_hit_tokens: 12_400,
            cache_write_tokens: 0,
            cost_est: 0.0,
            requests: 0,
        };
        assert_eq!(cache_suffix(&with_cache), " · 缓存命中 62.0%（12.4k/20.0k）");
        let line = usage_line("今日", &with_cache, 0);
        assert!(line.contains("12.4k/20.0k"), "{line}");
        assert!(line.contains("金额未统计"), "{line}");

        // 服务商不上报时不要写 0%：那会把"没上报"说成"没命中"。
        let no_cache = UsageTotal {
            prompt_tokens: 20_000,
            completion_tokens: 500,
            cache_hit_tokens: 0,
            cache_write_tokens: 0,
            cost_est: 0.0,
            requests: 0,
        };
        assert!(cache_suffix(&no_cache).is_empty());
        assert!(!usage_line("今日", &no_cache, 0).contains("缓存命中"));
    }

    /// 次数与平均输入是判断"命中率为什么低"的两个关键数：
    /// 同样的命中率，"20 次 × 2k" 和 "3 次 × 60k" 是两种完全不同的用法。
    #[test]
    fn usage_line_shows_requests_and_avg_prompt() {
        let u = UsageTotal {
            prompt_tokens: 100_000,
            completion_tokens: 5_000,
            cache_hit_tokens: 40_000,
            cache_write_tokens: 0,
            cost_est: 0.0,
            requests: 20,
        };
        let line = usage_line("最近 7 天", &u, 0);
        assert!(line.contains("20 次"), "{line}");
        assert!(line.contains("均 5.0k 输入"), "{line}");
        assert!(line.contains("缓存命中 40.0%"), "{line}");

        // 次数未知（老账本 / 没上报）时不许写"0 次"——那会把"没统计"说成"没调用"
        let unknown = UsageTotal::default();
        assert!(!usage_line("今日", &unknown, 0).contains("次"), "{}", usage_line("今日", &unknown, 0));
    }

    #[test]
    fn model_line_keeps_models_separate() {
        let a = UsageTotal {
            prompt_tokens: 1_000,
            completion_tokens: 100,
            cache_hit_tokens: 800,
            cache_write_tokens: 0,
            cost_est: 0.0,
            requests: 0,
        };
        let b = UsageTotal {
            prompt_tokens: 1_000,
            completion_tokens: 100,
            cache_hit_tokens: 100,
            cache_write_tokens: 0,
            cost_est: 0.0,
            requests: 0,
        };
        assert!(model_usage_line("glm-5.3-flash", &a).contains("80.0%"));
        assert!(model_usage_line("deepseek-v4.1-flash", &b).contains("10.0%"));
    }

    #[test]
    fn pending_tasks_are_picked_fifo() {
        let doc = |id: &str, created: i64, status: &str| crate::record::Doc {
            id: crate::ids::DocId(id.into()),
            kind: "agent_task".into(),
            scope: "task".into(),
            payload: serde_json::json!({ "created_at": created, "status": status }),
            version: 1,
            valid_from: 0,
            valid_to: None,
        };
        // list_docs 按 valid_from DESC 返回：数组里后派的在前
        let docs = vec![
            doc("task-200-2", 200, "pending"),
            doc("task-100-1", 100, "pending"),
            doc("task-50-0", 50, "done"),
        ];
        assert_eq!(pick_pending(&docs).unwrap().id.0, "task-100-1", "先派的要先跑");
        assert!(pick_pending(&[]).is_none());
        assert!(pick_pending(&[doc("task-1-1", 1, "running")]).is_none(), "只挑 pending");
    }

    #[test]
    fn agent_scope_clears_entries_on_drop() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let running = Arc::new(Mutex::new(HashMap::new()));
        let progress = Arc::new(Mutex::new(HashMap::new()));
        running.lock().unwrap().insert(
            "sub:c#1".to_owned(),
            RunningAgent {
                parent_conv: "c".into(),
                task: "t".into(),
                started_ms: 0,
                cancel: tokio_util::sync::CancellationToken::new(),
            },
        );
        progress.lock().unwrap().insert("sub:c#1".to_owned(), "第 1 轮".into());
        {
            let _scope = AgentScope {
                running: Arc::clone(&running),
                progress: Arc::clone(&progress),
                key: "sub:c#1".into(),
            };
        }
        assert!(running.lock().unwrap().is_empty(), "Drop 必须摘掉运行登记");
        assert!(progress.lock().unwrap().is_empty(), "Drop 必须摘掉进度");
    }

    #[test]
    fn resume_brief_collects_finished_unreported_tasks() {
        fn task(id: &str, status: &str, reported: bool, chat: &str) -> crate::record::Doc {
            crate::record::Doc {
                id: crate::ids::DocId(id.into()),
                kind: "agent_task".into(),
                scope: "task".into(),
                payload: serde_json::json!({
                    "text": format!("{id} 的委托书"),
                    "status": status,
                    "chat": chat,
                    "reported": reported,
                    "result": { "summary": "定位完成，产出 outline.json" },
                }),
                version: 1,
                valid_from: 0,
                valid_to: None,
            }
        }
        let docs = vec![
            task("task-1-1", "done", false, "telegram:42"),
            task("task-2-2", "done", true, "telegram:42"),   // 已上报：不重复
            task("task-3-3", "running", false, "telegram:42"), // 还在跑：不算
            task("task-4-4", "done", false, "telegram:99"),  // 别的 chat：不算
        ];
        let (ids, msg) = resume_brief(&docs, "telegram:42").expect("应有可上报任务");
        assert_eq!(ids, vec!["task-1-1".to_string()]);
        assert!(msg.contains("原任务：task-1-1 的委托书"), "{msg}");
        assert!(msg.contains("结论：定位完成"), "{msg}");
        assert!(!msg.contains("task-2-2"), "已上报的不该再出现：{msg}");
        assert!(!msg.contains("task-4-4"), "别的会话不该混进来：{msg}");

        assert!(resume_brief(&docs, "telegram:77").is_none());
    }

    #[test]
    fn tool_execution_gets_a_much_longer_stall_window() {
        assert_eq!(super::stall_limit(false).as_secs(), 180);
        assert_eq!(super::stall_limit(true).as_secs(), 30 * 60);
    }

    #[test]
    fn wake_waits_for_pending_or_really_running_tasks() {
        use std::collections::HashSet;
        fn task(id: &str, status: &str, chat: &str) -> crate::record::Doc {
            crate::record::Doc {
                id: crate::ids::DocId(id.into()),
                kind: "agent_task".into(),
                scope: "task".into(),
                payload: serde_json::json!({ "status": status, "chat": chat }),
                version: 1,
                valid_from: 0,
                valid_to: None,
            }
        }
        let docs = vec![
            task("task-1-1", "running", "telegram:42"), // 僵尸：doc 说 running，实际没在跑
            task("task-2-2", "done", "telegram:42"),
        ];
        let none = HashSet::new();
        assert!(!wake_blocked(&docs, &none, "telegram:42"), "僵尸不应阻塞唤醒");

        let mut running = HashSet::new();
        running.insert("task-1-1".to_string());
        assert!(wake_blocked(&docs, &running, "telegram:42"), "真在跑要等");

        let pending = vec![task("task-3-3", "pending", "telegram:42")];
        assert!(wake_blocked(&pending, &none, "telegram:42"), "排队的要等");
        assert!(!wake_blocked(&pending, &none, "telegram:99"), "别的会话不阻塞");
    }

    #[test]
    fn resume_brief_includes_failure_advice() {
        let d = crate::record::Doc {
            id: crate::ids::DocId("task-9-9".into()),
            kind: "agent_task".into(),
            scope: "task".into(),
            payload: serde_json::json!({
                "text": "写报告",
                "status": "budget",
                "chat": "telegram:42",
                "reported": false,
                "result": { "error": "tokens 1033191/1000000" },
            }),
            version: 1,
            valid_from: 0,
            valid_to: None,
        };
        let (_, msg) = resume_brief(&[d], "telegram:42").unwrap();
        assert!(msg.contains("tokens 1033191/1000000"), "{msg}");
        assert!(msg.contains("不要原样重派"), "失败任务要给处理建议：{msg}");
    }

    #[test]
    fn wake_target_takes_channel_from_conv_and_addr_from_chat() {
        // 真实形状：chat 只有地址，conv 才是 telegram:<addr>:<epoch>
        let (ch, addr) = wake_target("81865154", "telegram:81865154:22").unwrap();
        assert_eq!(ch, "telegram");
        assert_eq!(addr, "81865154");

        assert!(wake_target("", "telegram:81865154:22").is_none());
        assert!(wake_target("81865154", "").is_none());
    }
}
