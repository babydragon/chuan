//! 统一配置：**CLI > 环境变量 > TOML > 内置默认**。
//!
//! 密钥只允许通过 `*_file` 引用，不写进 TOML；prompt 同理只给路径。

use std::path::{Path, PathBuf};

use harness_kernel::{ApprovalPolicy, Verdict};
use serde::Deserialize;

#[derive(Debug, Default)]
pub struct Cli {
    /// 位置子命令（目前只有 `weixin-login`）
    pub command: Option<String>,
    pub config: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub db: Option<String>,
    pub backup: bool,
}

impl Cli {
    pub fn parse<I: Iterator<Item = String>>(mut args: I) -> Result<Self, String> {
        // 跳过程序名
        let _ = args.next();
        let mut cli = Cli::default();
        while let Some(a) = args.next() {
            match a.as_str() {
                "backup" => cli.backup = true,
                "weixin-login" => cli.command = Some("weixin-login".into()),
                "--config" => cli.config = args.next().map(PathBuf::from),
                "--provider" => cli.provider = args.next(),
                "--model" => cli.model = args.next(),
                "--db" => cli.db = args.next(),
                "-h" | "--help" => return Err(usage()),
                other => {
                    if let Some(v) = other.strip_prefix("--config=") {
                        cli.config = Some(v.into());
                    } else if let Some(v) = other.strip_prefix("--provider=") {
                        cli.provider = Some(v.into());
                    } else if let Some(v) = other.strip_prefix("--model=") {
                        cli.model = Some(v.into());
                    } else if let Some(v) = other.strip_prefix("--db=") {
                        cli.db = Some(v.into());
                    } else {
                        return Err(format!("未知参数 {other}\n\n{}", usage()));
                    }
                }
            }
        }
        Ok(cli)
    }
}

fn usage() -> String {
    "用法: chuan [--version] [backup] [weixin-login] [oauth-mcp ...] [secrets ...] [--config <toml>] [--provider <p>] [--model <m>] [--db <path>]\n\
     \n\
     \x20 weixin-login   扫码登录微信（ClawBot/iLink），凭据写入 [weixin] credential_file\n\
     \x20 oauth-mcp      OAuth provider manifest / 授权 / 刷新 / 本地 MCP 服务\n\
     \x20 secrets        统一主密钥与凭据信封管理（init-master / set / status / migrate / rekey）".into()
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct FileConfig {
    #[serde(default)]
    pub app: AppFile,
    #[serde(default)]
    pub channels: ChannelsFile,
    #[serde(default)]
    pub telegram: TelegramFile,
    #[serde(default)]
    pub weixin: WeixinFile,
    #[serde(default)]
    pub engine: EngineFile,
    #[serde(default)]
    pub actor: ActorFile,
    #[serde(default)]
    pub lanes: LanesFile,
    #[serde(default)]
    pub agents: AgentsFile,
    #[serde(default)]
    pub budget: BudgetFile,
    #[serde(default)]
    pub storage: StorageFile,
    #[serde(default)]
    pub backup: BackupFile,
    #[serde(default)]
    pub policy: PolicyFile,
    #[serde(default)]
    pub skills: SkillsFile,
    #[serde(default)]
    pub runtime: RuntimeFile,
    #[serde(default)]
    pub net: NetFile,
    #[serde(default)]
    pub lan: LanFile,
    #[serde(default)]
    pub identity: IdentityFile,
    #[serde(default)]
    pub media: MediaFile,
    #[serde(default)]
    pub proxy: ProxyFile,
    #[serde(default)]
    pub vision: VisionFile,
    #[serde(default)]
    pub sandbox: SandboxFile,
    #[serde(default)]
    pub library: LibraryFile,
    /// 长期记忆注入
    #[serde(default)]
    pub memory: MemoryFile,
    /// 回收站（自改与被删资料）保留多久
    #[serde(default)]
    pub trash: TrashFile,
    /// 命名 HTTP 服务：`http(service, …)` 用
    #[serde(default)]
    pub services: std::collections::HashMap<String, ServiceFile>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ServiceFile {
    /// "http"（默认）、"mcp" 或 "ssh"
    #[serde(default = "default_service_kind")]
    pub kind: String,
    #[serde(default)]
    pub base: String,
    pub token_file: Option<String>,
    /// 默认 `Authorization: Bearer {token}`
    #[serde(default = "default_auth_header")]
    pub header: String,
    #[serde(default)]
    pub extra_headers: Vec<(String, String)>,
    /// MCP：只用这些工具（空 = 全部）
    #[serde(default)]
    pub tools: Vec<String>,
    /// MCP：目录形态 names（默认）/ full / summary
    pub catalog: Option<String>,
    /// 凭据文件里用哪个键（`key = value`）；不写取第 1 行
    pub token_key: Option<String>,
    /// 查询参数注入，值可用 `{token}` `{sign}` `{ts_s}` `{ts_ms}`
    #[serde(default)]
    pub query: std::collections::BTreeMap<String, String>,
    /// 请求体字段注入（飞书加签放这里）
    #[serde(default)]
    pub body: std::collections::BTreeMap<String, String>,
    /// HMAC-SHA256 签名
    pub sign: Option<SignFile>,
    /// `http(save_to)` 允许跟随的重定向主机（`["*.aliyundrive.com"]`）；空 = 不跟随
    #[serde(default)]
    pub redirect_hosts: Vec<String>,
    /// 跟随重定向时按**目标主机**补的静态头（百度 >20MB 要 `User-Agent: pan.baidu.com`）
    #[serde(default)]
    pub redirect: Vec<RedirectRuleFile>,
    /// 技能网关（D41）：是否允许技能调用这个服务。默认 false。
    #[serde(default)]
    pub expose_to_skills: bool,
    /// 技能可用的 HTTP 方法（空 = 不开放）
    #[serde(default)]
    pub allow_methods: Vec<String>,
    /// 技能可用的路径（以 / 结尾按前缀匹配）
    #[serde(default)]
    pub allow_paths: Vec<String>,
    /// 技能可设置的请求头及取值白名单
    #[serde(default)]
    pub header_allow: std::collections::BTreeMap<String, Vec<String>>,
    /// MCP 服务对谁开放："owner"（默认）或 "anyone"（家人可用）
    #[serde(default)]
    pub who: Option<String>,
    /// SSH 主机配置字段（`kind = "ssh"`）
    pub host: Option<String>,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub user: Option<String>,
    pub key_file: Option<String>,
    pub host_key: Option<String>,
    pub timeout_s: Option<u64>,
    #[serde(default)]
    pub allow_commands: Vec<String>,
    #[serde(default)]
    pub auto_approve: Vec<String>,
}

fn default_ssh_port() -> u16 {
    harness_capabilities::ssh::DEFAULT_SSH_PORT
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct RedirectRuleFile {
    /// 目标主机通配（与 `redirect_hosts` 同一套规则）；空 = 永不命中
    #[serde(default)]
    pub hosts: Vec<String>,
    /// `[["User-Agent", "pan.baidu.com"]]`；字面值，不支持 `{token}`
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct SignFile {
    /// secret 在凭据文件里的键名；不写取第 2 行
    pub secret_key: Option<String>,
    /// 待签串模板，默认 `{ts_ms}\n{secret}`（钉钉）；飞书用 `{ts_s}\n{secret}`
    pub canonical: Option<String>,
    /// base64（默认）/ base64url / hex
    pub encode: Option<String>,
}

fn default_service_kind() -> String {
    "http".into()
}

fn default_auth_header() -> String {
    "Authorization: Bearer {token}".into()
}

/// `[memory]`：长期记忆（facts）如何注入 system。
#[derive(Clone, Debug, Deserialize)]
pub struct MemoryFile {
    /// 最多注入多少条（0 = 用默认 1000）。
    #[serde(default = "default_memory_limit")]
    pub inject_limit: usize,
}
impl Default for MemoryFile {
    fn default() -> Self {
        Self { inject_limit: default_memory_limit() }
    }
}
fn default_memory_limit() -> usize {
    1000
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct LibraryFile {
    /// 文件库（永久保存的产物）
    pub dir: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct ProxyFile {
    /// 宿主上的 HTTP 代理，如 http://127.0.0.1:7890
    pub url: Option<String>,
    /// 沙盒脚本默认是否带代理：auto（按需）/ always / never
    pub sandbox: Option<String>,
    /// web_fetch 默认：auto（直连失败再试代理）/ always / never
    pub web_fetch: Option<String>,
    /// http/mcp 服务默认是否走代理：never / always
    pub services: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct VisionFile {
    /// 开启后，聊天里的图片会以多模态内容发给模型厂商。
    /// `None` = 按模型能力自动（内置模型表里输入模态含图片就开）。
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct SandboxFile {
    /// 主人显式授权的额外挂载（把宿主服务暴露进沙盒）
    #[serde(default)]
    pub mounts: Vec<MountFile>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct MountFile {
    pub src: String,
    pub dst: String,
    #[serde(default = "default_true")]
    pub ro: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct MediaFile {
    /// 通道收到的附件落盘目录（沙盒里以 /media 只读可见）
    pub dir: Option<String>,
    /// 保留天数（0 = 不按时间删）
    pub keep_days: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct IdentityFile {
    /// 主人是哪个 user（D30）。**必填**：没有主人就没人能批审批，启动直接报错。
    pub owner: Option<String>,
    /// **已废弃**（D26）：只用于启动时提示删除，不再参与任何判定
    pub default_user: Option<String>,
    #[serde(default)]
    pub user: Vec<UserFile>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UserFile {
    pub id: String,
    pub name: Option<String>,
    /// "channel:addr"，例如 "telegram:81865154"
    #[serde(default)]
    pub channels: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct NetFile {
    /// 出网访问记录（JSONL，供 net_log 审计）
    pub log: Option<String>,
}

/// 内网 lane 的审计文件（命令条目每次执行写一行，D31）。
#[derive(Clone, Debug, Deserialize, Default)]
pub struct LanFile {
    pub log: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct RuntimeFile {
    /// 依赖装在哪（venv / node_modules）
    pub dir: Option<String>,
    /// pip 源（国内更快；不给用系统配置）
    pub pip_index: Option<String>,
    /// npm registry
    pub npm_registry: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct SkillsFile {
    pub dir: Option<String>,
    /// 沉淀流程说明（不给则用内置 DISTILL）
    pub distill_prompt_file: Option<String>,
    /// 操作规范目录（playbook）：`<name>.md` 可覆盖内置文本
    pub playbooks_dir: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PolicyFile {
    /// 额外要求逐条确认的工具名（只能加严，不能放松域级 Deny）
    #[serde(default)]
    pub require_approval: Vec<String>,
    /// 沙盒内：/ws 可写、宿主不可见、无网络
    #[serde(default = "verdict_allow")]
    pub sandbox: Verdict,
    /// 改自身：装/回滚技能、改配置
    #[serde(default = "verdict_ask")]
    pub self_modify: Verdict,
    /// 出网：真正的闸是域名白名单
    #[serde(default = "verdict_allow")]
    pub outbound: Verdict,
    /// 内网调试（有网卡）
    #[serde(default = "verdict_ask")]
    pub lan: Verdict,
    /// 装依赖（供应链）
    #[serde(default = "verdict_ask")]
    pub install: Verdict,
    /// 宿主执行（L1，chuan 身份）：默认逐条问
    #[serde(default = "verdict_ask")]
    pub host: Verdict,
    /// 宿主提权（L2，经 chuan hostd）：默认关闭
    #[serde(default = "verdict_deny")]
    pub host_elevated: Verdict,
    /// 宿主只读观测（L3：/proc、systemctl status）：默认放行
    #[serde(default = "verdict_allow")]
    pub host_observe: Verdict,
    /// 远端运维（SSH）：默认逐条确认
    #[serde(default = "verdict_ask")]
    pub remote: Verdict,
    /// 已退役（D22）：只用于提示改名，不参与判定
    #[serde(default)]
    pub host_exec: Option<Verdict>,
}

impl Default for PolicyFile {
    fn default() -> Self {
        Self {
            require_approval: Vec::new(),
            sandbox: Verdict::Allow,
            self_modify: Verdict::Ask,
            outbound: Verdict::Allow,
            lan: Verdict::Ask,
            install: Verdict::Ask,
            host: Verdict::Ask,
            host_elevated: Verdict::Deny,
            host_observe: Verdict::Allow,
            remote: Verdict::Ask,
            host_exec: None,
        }
    }
}

fn verdict_allow() -> Verdict {
    Verdict::Allow
}
fn verdict_ask() -> Verdict {
    Verdict::Ask
}
fn verdict_deny() -> Verdict {
    Verdict::Deny
}

#[derive(Clone, Debug, Deserialize)]
pub struct AppFile {
    #[serde(default = "default_name")]
    pub name: String,
    /// 定时任务用的本地时区偏移，如 "+08:00"（不做 DST）
    #[serde(default = "default_utc_offset")]
    pub utc_offset: String,
    #[serde(default = "default_tz")]
    pub timezone: String,
}
impl Default for AppFile {
    fn default() -> Self {
        Self { name: default_name(), utc_offset: default_utc_offset(), timezone: default_tz() }
    }
}

/// `[channels]`：可以同时开多条（同一个会话仍然只跑一个 run）
#[derive(Clone, Debug, Deserialize, Default)]
pub struct ChannelsFile {
    /// 例如 `["telegram", "weixin"]`；空 = telegram
    #[serde(default)]
    pub enabled: Vec<String>,
    /// 外部适配器（D44）。`[[channels.adapter]]`
    #[serde(default)]
    pub adapter: Vec<AdapterFile>,
}

/// 一个外部通道适配器（D44）。socket 由核心监听，适配器作为客户端连入。
#[derive(Clone, Debug, Deserialize)]
pub struct AdapterFile {
    pub id: String,
    /// 默认 `/run/chuan/channels/<id>.sock`
    #[serde(default)]
    pub socket: Option<String>,
    /// 期望的对端 uid（数字或用户名）；不写 = 不校验（socket 仍为 0600）
    #[serde(default)]
    pub uid: Option<String>,
    /// 适配器写附件的目录；不写 = 不接受附件
    #[serde(default)]
    pub media_dir: Option<String>,
    #[serde(default = "default_adapter_media_mb")]
    pub max_media_mb: u64,
}

fn default_adapter_media_mb() -> u64 {
    20
}

/// `[weixin]`：ClawBot / iLink（docs/WEIXIN.md）
#[derive(Clone, Debug, Deserialize, Default)]
pub struct WeixinFile {
    /// 扫码登录写下的凭据文件（JSON，0600）
    pub credential_file: Option<String>,
    /// 允许的发送者（`xxx@im.wechat`）；空 = 不限制（仅调试）
    #[serde(default)]
    pub allowed_users: Vec<String>,
    #[serde(default = "default_stale")]
    pub stale_after_s: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TelegramFile {
    #[serde(default)]
    pub allowed_users: Vec<i64>,
    #[serde(default = "default_stale")]
    pub stale_after_s: i64,
    pub token_file: Option<String>,
    pub token: Option<String>,
}
impl Default for TelegramFile {
    fn default() -> Self {
        Self { allowed_users: vec![], stale_after_s: default_stale(), token_file: None, token: None }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct EngineFile {
    #[serde(default = "default_provider")]
    pub provider: String,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_file: Option<String>,
    pub api_key: Option<String>,
    /// 模型调用走代理；不设则直连
    pub proxy: Option<String>,
    /// 追加到 system prompt 末尾（**不替换**内置核心段，D21）；改完重启即生效
    pub system_prompt_append_file: Option<String>,
    /// @deprecated 旧名，等价于 `system_prompt_append_file`（保留别名，避免静默丢配置）
    pub system_prompt_extra_file: Option<String>,
    /// @deprecated 曾是"整体替换"；语义已改为追加，必须人工改名（见 load()）
    pub system_prompt_file: Option<String>,
    #[serde(default = "default_retries")]
    pub max_retries: u32,
    /// 模型上下文窗口（token）。0 = 自动（查内置模型表，见 `scripts/gen-model-windows.py`）。
    /// 表里认不出这个模型时才需要手写；写错了只会让预算偏小/偏大，不影响正确性。
    #[serde(default)]
    pub context_window: u64,
    /// 自动预算占窗口的比例（0.1–1.0，默认 0.5）。
    /// 不取 1.0：窗口标称值与实际可用量各家都有出入，留一半吸收误差与输出预留。
    #[serde(default = "default_ctx_ratio")]
    pub context_ratio: f64,
    #[serde(default = "default_backoff")]
    pub retry_backoff_ms: u64,
}
impl Default for EngineFile {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            base_url: None,
            model: None,
            api_key_file: None,
            api_key: None,
            proxy: None,
            system_prompt_append_file: None,
            system_prompt_extra_file: None,
            system_prompt_file: None,
            max_retries: default_retries(),
            retry_backoff_ms: default_backoff(),
            context_window: 0,
            context_ratio: default_ctx_ratio(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ActorFile {
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_wall")]
    pub wall_clock_ms: u64,
    pub workspace: Option<String>,
    /// 用户投递目录（只读挂到沙盒 /inbox）
    pub inbox: Option<String>,
    /// 一轮的 token 总预算（system + 工具说明 + 历史 + 当前消息）。
    /// 中文按 1 字 ≈ 1 token 估算，不再按英文的 3 字符折算。
    /// **0 = 自动**：按模型窗口 × `[engine] context_ratio` 算（D43）。
    #[serde(default)]
    pub context_budget_tokens: usize,
    /// workspace 清理：超过这么多天的文件删掉（0 = 不按时间删）
    #[serde(default = "default_ws_keep_days")]
    pub workspace_keep_days: u64,
    /// workspace 总量上限（MB，0 = 不限）
    #[serde(default = "default_ws_max_mb")]
    pub workspace_max_mb: u64,
}
impl Default for ActorFile {
    fn default() -> Self {
        Self {
            max_turns: default_max_turns(),
            wall_clock_ms: default_wall(),
            workspace: None,
            inbox: None,
            context_budget_tokens: 0,
            workspace_keep_days: default_ws_keep_days(),
            workspace_max_mb: default_ws_max_mb(),
        }
    }
}

/// 并发车道（D11）。按资源类型限流，不按请求数；0 会被抬到 1。
#[derive(Clone, Debug, Deserialize)]
pub struct LanesFile {
    #[serde(default = "default_lane_io")]
    pub io: usize,
    #[serde(default = "default_lane_one")]
    pub compile: usize,
    #[serde(default = "default_lane_one")]
    pub external: usize,
    #[serde(default = "default_lane_one")]
    pub agent: usize,
}

impl Default for LanesFile {
    fn default() -> Self {
        Self {
            io: default_lane_io(),
            compile: default_lane_one(),
            external: default_lane_one(),
            agent: default_lane_one(),
        }
    }
}

fn default_lane_io() -> usize {
    2
}

/// 子 agent 闸门与默认预算（D19/D20）。
#[derive(Clone, Debug, Deserialize)]
pub struct AgentsFile {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 子 agent 可见的工具（默认见 `harness_kernel::agent::DEFAULT_CHILD_TOOLS`）
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default = "default_two")]
    pub max_per_run: usize,
    #[serde(default = "default_agent_turns")]
    pub max_turns: u32,
    #[serde(default = "default_agent_tokens")]
    pub max_tokens: u64,
    #[serde(default = "default_agent_wall")]
    pub wall_ms: u64,
    /// 前台静默多少秒后才启动后台任务（0 = 不等待）
    #[serde(default = "default_bg_idle")]
    pub background_idle_s: u64,
    /// 角色：`[agents.roles.coder]`。只能收窄工具、不能扩权。
    #[serde(default)]
    pub roles: std::collections::HashMap<String, RoleFile>,
    /// 后台任务全部跑完后叫醒父 agent（默认开）
    #[serde(default = "default_true")]
    pub resume_on_done: bool,
    /// 可热加载的角色目录（agent 用 `role` 工具往这里写）
    pub roles_dir: Option<String>,
}

/// 一个角色。提示词从文件读（改完 restart 生效，不需要重新编译）。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RoleFile {
    pub system_prompt_file: Option<String>,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub max_turns: u32,
    #[serde(default)]
    pub max_tokens: u64,
    #[serde(default)]
    pub wall_ms: u64,
}

impl Default for AgentsFile {
    fn default() -> Self {
        Self {
            enabled: true,
            tools: None,
            max_per_run: 2,
            max_turns: 6,
            max_tokens: 20_000,
            wall_ms: 120_000,
            background_idle_s: 5,
            resume_on_done: true,
            roles: std::collections::HashMap::new(),
            roles_dir: None,
        }
    }
}

fn default_two() -> usize {
    2
}
fn default_agent_turns() -> u32 {
    6
}
fn default_agent_tokens() -> u64 {
    20_000
}
fn default_agent_wall() -> u64 {
    120_000
}
fn default_bg_idle() -> u64 {
    5
}

/// token 预算（D20）。0 = 不限；金额口径等 `[pricing]` 落地后再加。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct BudgetFile {
    #[serde(default)]
    pub daily_tokens: u64,
    #[serde(default)]
    pub monthly_tokens: u64,
}
fn default_lane_one() -> usize {
    1
}

/// `[trash]`：删除的东西先留这里，过期再真删（0 = 永不清理）。
#[derive(Clone, Debug, Deserialize)]
pub struct TrashFile {
    #[serde(default = "default_trash_keep_days")]
    pub keep_days: u64,
}
impl Default for TrashFile {
    fn default() -> Self {
        Self { keep_days: default_trash_keep_days() }
    }
}
fn default_trash_keep_days() -> u64 {
    // 30 天：够覆盖"当时觉得没用、过两周要用"，又不至于长期占盘
    30
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct StorageFile {
    pub db: Option<String>,
    pub lock: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BackupFile {
    #[serde(default = "default_backup_dir")]
    pub dir: String,
    #[serde(default = "default_keep_days")]
    pub keep_days: u64,
    #[serde(default = "default_keep_min")]
    pub keep_min: usize,
    #[serde(default = "default_max_mb")]
    pub max_total_mb: u64,
}
impl Default for BackupFile {
    fn default() -> Self {
        Self {
            dir: default_backup_dir(),
            keep_days: default_keep_days(),
            keep_min: default_keep_min(),
            max_total_mb: default_max_mb(),
        }
    }
}

fn default_name() -> String { "home".into() }
fn default_utc_offset() -> String {
    "+08:00".into()
}
fn default_tz() -> String { "Asia/Shanghai".into() }
fn default_stale() -> i64 { 300 }
fn default_provider() -> String { "echo".into() }
fn default_max_turns() -> u32 { 8 }
fn default_retries() -> u32 { 3 }
/// 预算 / 窗口 / 视觉的解析规则（D43）。抽成纯函数是为了能测：
/// 优先级 = 显式配置 > 内置表 > 兜底；查不到时绝不猜一个大窗口。
fn resolve_context(
    explicit_window: u64,
    explicit_budget: usize,
    ratio: f64,
    info: Option<crate::model_window::Info>,
) -> (u64, usize, &'static str) {
    let window = if explicit_window > 0 {
        explicit_window
    } else {
        info.map(|i| i.context).unwrap_or(0)
    };
    let ratio = if ratio.is_finite() { ratio.clamp(0.1, 1.0) } else { default_ctx_ratio() };
    // 第三个返回值是"这个预算哪来的"：拼错配置时，日志里能一眼看出来。
    let (budget, from) = if explicit_budget > 0 {
        (explicit_budget, "配置显式")
    } else if window > 0 {
        ((window as f64 * ratio) as usize, "窗口 × 比例")
    } else {
        (FALLBACK_CTX_TOKENS, "兜底")
    };
    (window, budget, from)
}

fn default_ctx_ratio() -> f64 { 0.5 }
/// 模型认不出来时的兜底预算：宁可小，不要让请求被供应商以 400 顶回来。
const FALLBACK_CTX_TOKENS: usize = 24_000;
fn default_ws_keep_days() -> u64 { 7 }
fn default_ws_max_mb() -> u64 { 256 }
fn default_backoff() -> u64 { 1000 }
// 0 = 不限：长任务优先，靠 max_turns 与手工 /cancel 收口
fn default_wall() -> u64 { 0 }
fn default_backup_dir() -> String {
    format!("{}/.local/share/chuan/backups", std::env::var("HOME").unwrap_or_default())
}
fn default_keep_days() -> u64 { 7 }
fn default_keep_min() -> usize { 2 }
fn default_max_mb() -> u64 { 256 }

pub struct Config {
    pub app_name: String,
    pub timezone: String,
    /// 启用的通道（按顺序；第一个是默认通道）
    pub enabled_channels: Vec<String>,
    /// 外部通道适配器（D44）
    pub channel_adapters: Vec<harness_channels::socket::AdapterConfig>,
    pub weixin_credential: String,
    pub weixin_stale_s: i64,
    pub stale_after_s: i64,
    pub token: String,
    pub provider: String,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: String,
    pub llm_proxy: Option<String>,
    pub system_prompt: String,
    pub max_turns: u32,
    pub wall_clock_ms: u64,
    pub workspace: String,
    pub inbox: String,
    pub db: String,
    pub lock: String,
    pub backup_dir: String,
    pub backup_keep_days: u64,
    pub backup_keep_min: usize,
    pub backup_max_mb: u64,
    pub policy: ApprovalPolicy,
    pub max_retries: u32,
    pub retry_backoff_ms: u64,
    /// 历史/上下文的 token 预算（已按窗口 × 比例算好，不会是 0）
    pub context_budget_tokens: usize,
    /// 预算的来源：配置显式 / 窗口 × 比例 / 兜底。启动行会打印。
    pub context_budget_source: &'static str,
    /// 模型窗口（0 = 认不出这个模型）。`/usage` 与每轮上下文占比都要用。
    pub context_window: u64,
    /// 内置模型表查到的能力（窗口/输出/输入模态）；认不出则为 None
    pub model_info: Option<crate::model_window::Info>,
    /// 这个窗口是怎么来的（精确命中 / 同名均值(3 家) / 未知），启动行会打印
    pub model_window_source: String,
    pub skills_dir: String,
    pub distill_prompt: String,
    pub playbooks_dir: String,
    pub tz_offset_min: i32,
    pub identity: std::sync::Arc<harness_kernel::Directory>,
    pub net_log: String,
    /// `lan_command` 的审计（条目名 + 解析后 argv + 指纹）
    pub lan_log: String,
    /// 命令条目目录（`<config>/commands.d`，与 services.d 同构）
    pub commands_dir: std::path::PathBuf,
    pub media_dir: String,
    pub media_keep_days: u64,
    /// 长期记忆最多注入多少条
    pub memory_inject_limit: usize,
    /// 回收站保留天数（0 = 永不清理）
    pub trash_keep_days: u64,
    pub sandbox_mounts: Vec<harness_capabilities::Mount>,
    pub vision: bool,
    pub proxy: harness_capabilities::ProxyConfig,
    pub library_dir: String,
    pub services: Vec<harness_capabilities::Service>,
    pub mcp_servers: Vec<std::sync::Arc<harness_capabilities::McpServer>>,
    pub ssh_hosts: Vec<harness_capabilities::SshHost>,
    pub ssh_log: String,
    pub config_dir: std::path::PathBuf,
    pub runtime_dir: String,
    pub pip_index: Option<String>,
    pub npm_registry: Option<String>,
    pub workspace_keep_days: u64,
    pub workspace_max_mb: u64,
    pub lane_limits: harness_kernel::LaneLimits,
    pub agents: harness_kernel::AgentLimits,
    pub budget: harness_kernel::BudgetLimits,
    /// 角色目录（热加载；agent 可写）
    pub roles_dir: std::path::PathBuf,
    /// 实际使用的配置文件路径（`[host]` 授权表就从这个文件热加载）
    pub config_path: Option<std::path::PathBuf>,
    /// 统一凭据信封加解密句柄
    pub secrets: harness_capabilities::SecretStore,
}

/// "+08:00" / "-05:30" / "8" → 分钟
pub fn parse_offset(s: &str) -> Result<i32, String> {
    let s = s.trim();
    let (sign, rest) = match s.strip_prefix('-') {
        Some(r) => (-1, r),
        None => (1, s.strip_prefix('+').unwrap_or(s)),
    };
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h, m),
        None => (rest, "0"),
    };
    let hh: i32 = h.trim().parse().map_err(|_| format!("时区偏移不合法：{s}"))?;
    let mm: i32 = m.trim().parse().map_err(|_| format!("时区偏移不合法：{s}"))?;
    if !(0..=14).contains(&hh) || !(0..60).contains(&mm) {
        return Err(format!("时区偏移超出范围：{s}"));
    }
    Ok(sign * (hh * 60 + mm))
}

pub fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        PathBuf::from(format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()))
    } else {
        PathBuf::from(p)
    }
}

fn read_secret(
    inline: &Option<String>,
    file: &Option<String>,
    label: &str,
    secrets: &harness_capabilities::SecretStore,
) -> Result<String, String> {
    if let Some(v) = inline {
        if !v.trim().is_empty() {
            return Ok(v.trim().to_owned());
        }
    }
    if let Some(f) = file {
        let p = expand_tilde(f);
        return secrets
            .read_token_file(&p)
            .map(|s| s.trim().to_owned())
            .map_err(|e| format!("读取 {label} 失败 {}: {e}", p.display()));
    }
    Err(format!("缺少 {label}（用 *_file 引用）"))
}

/// `chuan secrets` 子命令所需的路径与引导凭据列表（不触发全量通道校验）。
#[derive(Clone, Debug)]
pub struct SecretsPathsConfig {
    pub secrets_dir: PathBuf,
    pub oauth_dir: PathBuf,
    pub weixin_credential: PathBuf,
    /// 通过 systemd `LoadCredential=` 注入的引导文件，migrate 默认跳过它们。
    pub bootstrap_files: Vec<PathBuf>,
}

pub fn secrets_paths_config(explicit_config: Option<PathBuf>) -> Result<SecretsPathsConfig, String> {
    let cli = Cli { config: explicit_config, ..Default::default() };
    let path = find_config(&cli);
    let mut file = FileConfig::default();
    if let Some(p) = &path {
        let text = std::fs::read_to_string(p)
            .map_err(|e| format!("读取配置 {}: {e}", p.display()))?;
        file = toml::from_str(&text).map_err(|e| format!("解析 {}: {e}", p.display()))?;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let config_dir = path
        .as_ref()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from(format!("{home}/.config/chuan")));
    let secrets_dir = config_dir.join("secrets");
    let db_path = file
        .storage
        .db
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(|| PathBuf::from(format!("{home}/.local/share/chuan/chuan.db")));
    let state_root = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/var/lib/chuan"));
    let oauth_dir = state_root.join("oauth");
    let weixin_credential = expand_tilde(
        file.weixin
            .credential_file
            .as_deref()
            .unwrap_or("~/.config/chuan/secrets/weixin.json"),
    );
    let mut bootstrap_files = Vec::new();
    for opt in [&file.telegram.token_file, &file.engine.api_key_file] {
        if let Some(p) = opt {
            bootstrap_files.push(expand_tilde(p));
        }
    }
    Ok(SecretsPathsConfig {
        secrets_dir,
        oauth_dir,
        weixin_credential,
        bootstrap_files,
    })
}

/// 查找配置文件：CLI > CHUAN_CONFIG > ~/.config/chuan/chuan.toml > /etc/chuan/chuan.toml
/// `weixin-login` 专用：只读 `[weixin]` 与 `[proxy]`。
///
/// 登录发生在"配置还没填全"的时候（身份、通道、telegram token 都可能缺），
/// 所以不能走 `load()` 的全量校验——否则第一次绑定永远卡在无关的报错上。
pub struct LoginConfig {
    pub credential_file: String,
    pub proxy: Option<String>,
}

pub fn login_config(cli: &Cli) -> Result<LoginConfig, String> {
    let path = find_config(cli);
    let mut file = FileConfig::default();
    if let Some(p) = &path {
        let text = std::fs::read_to_string(p)
            .map_err(|e| format!("读取配置 {}: {e}", p.display()))?;
        file = toml::from_str(&text).map_err(|e| format!("解析 {}: {e}", p.display()))?;
    }
    Ok(LoginConfig {
        credential_file: expand_tilde(
            file.weixin
                .credential_file
                .as_deref()
                .unwrap_or("~/.config/chuan/secrets/weixin.json"),
        )
        .to_string_lossy()
        .into_owned(),
        proxy: std::env::var("CHUAN_PROXY").ok().or(file.proxy.url.clone()),
    })
}

fn find_config(cli: &Cli) -> Option<PathBuf> {
    if let Some(p) = &cli.config {
        return Some(p.clone());
    }
    if let Ok(p) = std::env::var("CHUAN_CONFIG") {
        return Some(expand_tilde(&p));
    }
    let user = expand_tilde("~/.config/chuan/chuan.toml");
    if user.exists() {
        return Some(user);
    }
    let etc = PathBuf::from("/etc/chuan/chuan.toml");
    if etc.exists() {
        return Some(etc);
    }
    None
}

pub fn load(cli: &Cli) -> Result<Config, String> {
    let path = find_config(cli);
    let mut file = FileConfig::default();
    if let Some(p) = &path {
        let text = std::fs::read_to_string(p)
            .map_err(|e| format!("读取配置 {}: {e}", p.display()))?;
        file = toml::from_str(&text).map_err(|e| format!("解析 {}: {e}", p.display()))?;
    }

    // ---- 运行期新增的服务（services.d/*.toml，agent 用 service 工具写的）----
    let config_dir = path
        .as_ref()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| {
            std::path::PathBuf::from(format!(
                "{}/.config/chuan",
                std::env::var("HOME").unwrap_or_default()
            ))
        });
    let svc_dir = config_dir.join("services.d");
    if let Ok(rd) = std::fs::read_dir(&svc_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("toml") {
                continue;
            }
            let Some(name) = p.file_stem().and_then(|s| s.to_str()) else { continue };
            match std::fs::read_to_string(&p)
                .map_err(|e| e.to_string())
                .and_then(|t| toml::from_str::<ServiceFile>(&t).map_err(|e| e.to_string()))
            {
                Ok(svc) => {
                    file.services.insert(name.to_owned(), svc);
                }
                Err(e) => eprintln!("跳过服务配置 {}：{e}", p.display()),
            }
        }
    }

    // ---- 环境变量覆盖 ----
    let mut provider = file.engine.provider.clone();
    let mut base_url = file.engine.base_url.clone();
    let mut model = file.engine.model.clone();
    let mut api_key_file = file.engine.api_key_file.clone();
    let mut api_key_inline = file.engine.api_key.clone();
    let mut llm_proxy = file.engine.proxy.clone();
    // system 指令只有一个追加口。旧的两个名字保留兼容，但不再各有语义。
    if let Some(old) = &file.engine.system_prompt_file {
        return Err(format!(
            "配置项 [engine] system_prompt_file 已废弃：它过去是「整体替换」，现在是「只能追加」（D21）。\n             请把内容并进 system_prompt_append_file（旧名 system_prompt_extra_file 仍可用），\n             否则核心规则会被误以为已覆盖。当前值：{old}"
        ));
    }
    let mut prompt_append_file = file.engine.system_prompt_append_file.clone();
    if prompt_append_file.is_none() {
        if let Some(old) = &file.engine.system_prompt_extra_file {
            eprintln!("config: [engine] system_prompt_extra_file 已更名为 system_prompt_append_file（旧名仍可用）");
            prompt_append_file = Some(old.clone());
        }
    }
    let mut token = file.telegram.token.clone();
    let mut token_file = file.telegram.token_file.clone();
    let mut allowed = file.telegram.allowed_users.clone();
    let mut db = file.storage.db.clone();
    let mut lock = file.storage.lock.clone();
    let mut workspace = file.actor.workspace.clone();
    let mut require_approval = file.policy.require_approval.clone();
    // D22：一个 host_exec 拆成三个域。旧键从未实现过工具，直接忽略并提示改名，
    // 不静默映射（否则"我明明写了 deny，为什么 host 还是 ask"会成为长期的困惑）。
    if let Some(old) = file.policy.host_exec {
        eprintln!(
            "config: [policy] host_exec 已退役（D22），本次忽略 {old:?}；\
             请改用 host（L1，默认 ask）/ host_elevated（L2，默认 deny）/ host_observe（L3，默认 allow）"
        );
    }

    if let Ok(v) = std::env::var("CHUAN_PROVIDER") { provider = v; }
    if let Ok(v) = std::env::var("CHUAN_BASE_URL") { base_url = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_MODEL") { model = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_KEY_FILE") { api_key_file = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_API_KEY") { api_key_inline = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_LLM_PROXY") { llm_proxy = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_SYSTEM_PROMPT_APPEND_FILE") { prompt_append_file = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_SYSTEM_PROMPT_EXTRA_FILE") {
        prompt_append_file = Some(v);
    }
    if std::env::var("CHUAN_SYSTEM_PROMPT_FILE").is_ok() {
        return Err(
            "环境变量 CHUAN_SYSTEM_PROMPT_FILE 已废弃（过去是整体替换，现在只能追加，D21）；             请改用 CHUAN_SYSTEM_PROMPT_APPEND_FILE"
                .into(),
        );
    }
    if let Ok(v) = std::env::var("CHUAN_TELEGRAM_TOKEN") { token = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_TELEGRAM_TOKEN_FILE") { token_file = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_ALLOWED_USERS") {
        allowed = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
    }
    if let Ok(v) = std::env::var("CHUAN_DB") { db = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_LOCK") { lock = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_WORKSPACE") { workspace = Some(v); }
    if let Ok(v) = std::env::var("CHUAN_REQUIRE_APPROVAL") {
        require_approval = v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
    }

    // ---- CLI 覆盖 ----
    if let Some(v) = &cli.provider { provider = v.clone(); }
    if let Some(v) = &cli.model { model = Some(v.clone()); }
    if let Some(v) = &cli.db { db = Some(v.clone()); }

    // 未显式配置时用约定路径
    let token_file = token_file.or_else(|| {
        Some(format!("{}/.config/chuan/secrets/telegram_token", std::env::var("HOME").unwrap_or_default()))
    });
    let identity = std::sync::Arc::new(harness_kernel::Directory {
        owner: file.identity.owner.clone(),
        users: file
            .identity
            .user
            .iter()
            .map(|u| harness_kernel::User {
                id: u.id.clone(),
                name: u.name.clone(),
                channels: u
                    .channels
                    .iter()
                    .filter_map(|c| harness_kernel::Binding::parse(c))
                    .collect(),
            })
            .collect(),
    });

    // 身份必须能判出"谁是主人"（D30）：没有审批人 = 所有越界动作都只能拒绝，而且是静默的。
    // 空表允许（内核保持中立），但配了人就必须指明 owner 且它确实是个 user。
    if !identity.users.is_empty() {
        if let Some(problem) = identity.owner_problem() {
            return Err(format!("配置错误：{problem}"));
        }
    }

    // 白名单只有一个来源：`[identity]` 绑定（D26）。通道级白名单已废弃，明确报错而不是静默忽略。
    if !file.telegram.allowed_users.is_empty() {
        return Err("配置错误：[telegram] allowed_users 已废弃；请改用 [identity] 的 channels = [\"telegram:<id>\"]".into());
    }
    if !file.weixin.allowed_users.is_empty() {
        return Err("配置错误：[weixin] allowed_users 已废弃；请改用 [identity] 的 channels = [\"weixin:<addr>\"]".into());
    }
    if file.identity.default_user.is_some() {
        eprintln!(
            "config: [identity] default_user 已废弃并忽略——未绑定的地址现在会收到「未授权」，             不再被当成主人（D26）。请删掉这一行。"
        );
    }

    // 外部适配器（D44）：先建配置，再校验 enabled 里引用的 id。
    let mut channel_adapters = Vec::new();
    let mut adapter_ids = std::collections::HashSet::new();
    for a in &file.channels.adapter {
        let id = a.id.trim().to_lowercase();
        if id.is_empty() {
            return Err("[channels.adapter] 里有一条 id 为空".into());
        }
        if !adapter_ids.insert(id.clone()) {
            return Err(format!("[channels.adapter] 里 id 重复：{id}"));
        }
        let socket = a
            .socket
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(|| PathBuf::from(format!("/run/chuan/channels/{id}.sock")));
        let media_dir = a.media_dir.as_deref().map(expand_tilde);
        channel_adapters.push(harness_channels::socket::AdapterConfig::new(
            id,
            socket,
            a.uid.as_deref(),
            media_dir,
            a.max_media_mb,
        )?);
    }

    // 通道列表：环境变量 CHUAN_CHANNEL 可以临时收成单通道（调试用）
    let mut enabled_channels: Vec<String> = std::env::var("CHUAN_CHANNEL")
        .ok()
        .map(|v| vec![v])
        .unwrap_or_else(|| file.channels.enabled.clone());
    if enabled_channels.is_empty() {
        enabled_channels.push("telegram".into());
    }
    for c in &mut enabled_channels {
        *c = c.trim().to_lowercase();
        if !matches!(c.as_str(), "telegram" | "weixin") && !adapter_ids.contains(c.as_str()) {
            let known: Vec<&str> = adapter_ids.iter().map(String::as_str).collect();
            return Err(format!(
                "[channels] enabled 里有不认识的通道 \"{c}\"（可选 telegram / weixin / {}）",
                if known.is_empty() { "（未配置 adapter）".to_owned() } else { known.join(" / ") }
            ));
        }
    }
    let secrets = harness_capabilities::SecretStore::from_env()?;
    enabled_channels.dedup();
    // 只开微信时不需要 Telegram token：缺了不该挡住启动
    let token = match read_secret(&token, &token_file, "telegram token", &secrets) {
        Ok(t) => t,
        Err(e) if !enabled_channels.iter().any(|c| c == "telegram") => {
            eprintln!("config: 未配置 telegram token（当前通道={enabled_channels:?}，忽略）：{e}");
            String::new()
        }
        Err(e) => return Err(e),
    };
    let api_key = if provider == "echo" {
        String::new()
    } else {
        read_secret(&api_key_inline, &api_key_file, "模型 api key", &secrets)?
    };

    // ---- 模型窗口 / 上下文预算 / 视觉能力（D43）----
    //
    // 预算不再硬编码 24k：窗口来自内置快照表（models.dev，脚本生成），
    // 预算 = 窗口 × ratio。三者的优先级都是"显式配置 > 表 > 兜底"，
    // 绝不因为查不到就猜一个大窗口——猜大了就是供应商 400。
    // 省略 model 时，预设会补一个默认模型（zai / opencode-go）；不先解析的话查表拿到空串，
    // 预算会直接落回 24k 兜底——"我明明用的是 1M 的模型却只有 24k"就是这么来的。
    let model_id = model
        .clone()
        .or_else(|| crate::any_driver::preset(&provider).map(|p| p.model.to_owned()))
        .unwrap_or_default();
    let picked = crate::model_pick::pick(&provider, &model_id);
    let info = picked.map(|p| p.info);
    let (context_window, context_budget_tokens, context_budget_source) = resolve_context(
        file.engine.context_window,
        file.actor.context_budget_tokens,
        file.engine.context_ratio,
        info,
    );
    // 显式预算远小于窗口时给一句提示：这一行踩过坑——从示例配置继承来的 24000
    // 会让"自动预算"看起来生效了，其实一次都没用上。
    if file.actor.context_budget_tokens > 0
        && context_window > 0
        && (context_budget_tokens as u64) * 10 < context_window
    {
        eprintln!(
            "config: [actor] context_budget_tokens = {} 是显式值，只有模型窗口 {} 的 {:.1}%；\
             想按窗口自动算就改成 0",
            context_budget_tokens,
            context_window,
            context_budget_tokens as f64 * 100.0 / context_window as f64
        );
    }
    let model_source = picked.map(|p| p.describe()).unwrap_or_else(|| "未知（兜底）".into());
    if info.is_none() && file.engine.context_window == 0 {
        eprintln!(
            "config: 内置表里没有 {provider}/{model_id} 的上下文窗口，历史预算退回 {FALLBACK_CTX_TOKENS}；\
             需要更大就在 [engine] 写 context_window = <窗口 token>"
        );
    }
    let vision = file
        .vision
        .enabled
        .unwrap_or_else(|| info.is_some_and(|i| i.supports_image()));

    // 核心段写死，配置只能在其后追加（见 system_prompt.rs 顶部说明）。
    // 显式配置但文件不存在 → 报错，不静默跳过（否则你以为改生效了，其实没有）。
    let append = match prompt_append_file {
        Some(f) => Some(
            std::fs::read_to_string(expand_tilde(&f))
                .map_err(|e| format!("读取追加 prompt {f}: {e}"))?,
        ),
        None => None,
    };
    let system_prompt = compose_prompt(crate::system_prompt::DEFAULT, append);

    let home = std::env::var("HOME").unwrap_or_default();
    let db_resolved = db.unwrap_or_else(|| format!("{home}/.local/share/chuan/chuan.db"));
    let ssh_log = Path::new(&db_resolved)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("ssh-access.jsonl").to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{home}/.local/share/chuan/ssh-access.jsonl"));
    let secrets_dir = config_dir.join("secrets");
    let ssh_hosts: Vec<harness_capabilities::SshHost> = file
        .services
        .iter()
        .filter(|(_, s)| s.kind.eq_ignore_ascii_case("ssh"))
        .filter_map(|(name, s)| {
            let host = match s.host.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                Some(h) => h.to_owned(),
                None => {
                    eprintln!("跳过 SSH 主机 {name}：缺少 host");
                    return None;
                }
            };
            if s.port == 0 {
                eprintln!("跳过 SSH 主机 {name}：port 不能为 0");
                return None;
            }
            let user = match s.user.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                Some(u) => u.to_owned(),
                None => {
                    eprintln!("跳过 SSH 主机 {name}：缺少 user");
                    return None;
                }
            };
            let host_key = match s.host_key.as_deref().map(str::trim) {
                Some(hk) => {
                    if let Err(e) = harness_capabilities::ssh::validate_host_key(hk) {
                        eprintln!("跳过 SSH 主机 {name}：{e}");
                        return None;
                    }
                    hk.to_owned()
                }
                None => {
                    eprintln!("跳过 SSH 主机 {name}：缺少 host_key（必须固定 SHA256 指纹）");
                    return None;
                }
            };
            let kf_raw = match s.key_file.as_deref() {
                Some(k) => k,
                None => {
                    eprintln!("跳过 SSH 主机 {name}：缺少 key_file");
                    return None;
                }
            };
            let key_file = match harness_capabilities::ssh::validate_key_path(kf_raw, &secrets_dir) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("跳过 SSH 主机 {name}：{e}");
                    return None;
                }
            };
            Some(harness_capabilities::SshHost {
                name: name.clone(),
                host,
                port: s.port,
                user,
                key_file,
                host_key,
                timeout_s: s
                    .timeout_s
                    .unwrap_or(harness_capabilities::ssh::DEFAULT_TIMEOUT_S)
                    .clamp(1, harness_capabilities::ssh::MAX_TIMEOUT_S),
                allow_commands: s.allow_commands.clone(),
                auto_approve: s.auto_approve.clone(),
                secrets: secrets.clone(),
            })
        })
        .collect();
    Ok(Config {
        app_name: file.app.name,
        enabled_channels,
        channel_adapters,
        weixin_credential: expand_tilde(
            file.weixin
                .credential_file
                .as_deref()
                .unwrap_or("~/.config/chuan/secrets/weixin.json"),
        )
        .to_string_lossy()
        .into_owned(),
        weixin_stale_s: file.weixin.stale_after_s,
        timezone: file.app.timezone,
        stale_after_s: file.telegram.stale_after_s,
        token,
        provider,
        base_url,
        model: (!model_id.is_empty()).then(|| model_id.clone()),
        api_key,
        llm_proxy,
        system_prompt,
        max_turns: file.actor.max_turns,
        wall_clock_ms: file.actor.wall_clock_ms,
        workspace: workspace.unwrap_or_else(|| format!("{home}/.local/share/chuan/workspaces")),
        inbox: file
            .actor
            .inbox
            .clone()
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/inbox")),
        db: db_resolved,
        lock: lock.unwrap_or_else(|| format!("{home}/.local/share/chuan/chuan.lock")),
        backup_dir: file.backup.dir,
        backup_keep_days: file.backup.keep_days,
        backup_keep_min: file.backup.keep_min,
        backup_max_mb: file.backup.max_total_mb,
        policy: ApprovalPolicy {
            sandbox: file.policy.sandbox,
            self_modify: file.policy.self_modify,
            outbound: file.policy.outbound,
            lan: file.policy.lan,
            install: file.policy.install,
            host: file.policy.host,
            host_elevated: file.policy.host_elevated,
            host_observe: file.policy.host_observe,
            remote: file.policy.remote,
            extra_tools: require_approval,
        },
        max_retries: file.engine.max_retries,
        retry_backoff_ms: file.engine.retry_backoff_ms,
        context_budget_tokens,
        context_budget_source,
        context_window,
        model_info: info,
        model_window_source: model_source,
        skills_dir: file
            .skills
            .dir
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/skills")),
        workspace_keep_days: file.actor.workspace_keep_days,
        workspace_max_mb: file.actor.workspace_max_mb,
        lane_limits: harness_kernel::LaneLimits {
            io: file.lanes.io,
            compile: file.lanes.compile,
            external: file.lanes.external,
            agent: file.lanes.agent,
        },
        roles_dir: expand_tilde(
            &file
                .agents
                .roles_dir
                .clone()
                .unwrap_or_else(|| format!("{home}/.config/chuan/roles")),
        ),
        budget: harness_kernel::BudgetLimits {
            daily_tokens: file.budget.daily_tokens,
            monthly_tokens: file.budget.monthly_tokens,
        },
        agents: harness_kernel::AgentLimits {
            enabled: file.agents.enabled,
            roles: {
                let mut roles = std::collections::HashMap::new();
                for (name, r) in &file.agents.roles {
                    let system_prompt = match r.system_prompt_file.as_deref() {
                        Some(f) => {
                            let path = expand_tilde(f);
                            let text = std::fs::read_to_string(&path).map_err(|e| {
                                format!("读取角色 {name} 的 prompt {}: {e}", path.display())
                            })?;
                            Some(text)
                        }
                        None => None,
                    };
                    roles.insert(
                        name.clone(),
                        harness_kernel::RoleSpec {
                            description: None,
                            system_prompt,
                            model: r.model.clone(),
                            tools: r.tools.clone(),
                            max_turns: r.max_turns,
                            max_tokens: r.max_tokens,
                            wall_ms: r.wall_ms,
                        },
                    );
                }
                roles
            },
            tools: file
                .agents
                .tools
                .unwrap_or_else(|| harness_kernel::AgentLimits::default().tools),
            max_per_run: file.agents.max_per_run,
            max_turns: file.agents.max_turns,
            max_tokens: file.agents.max_tokens,
            wall_ms: file.agents.wall_ms,
            background_idle_s: file.agents.background_idle_s,
            resume_on_done: file.agents.resume_on_done,
        },
        distill_prompt: match file.skills.distill_prompt_file.as_deref() {
            Some(f) => std::fs::read_to_string(f)
                .map_err(|e| format!("读取沉淀 prompt {f}: {e}"))?,
            None => {
                let f = format!("{home}/.config/chuan/playbooks/distill.md");
                match std::fs::read_to_string(&f) {
                    Ok(s) if !s.trim().is_empty() => s,
                    _ => crate::system_prompt::DISTILL.to_owned(),
                }
            }
        },
        // 默认跟配置目录走（与 services.d / roles 一致）：install.sh 建的是 <config>/playbooks。
        // 以前默认是 `{home}/.config/chuan/playbooks`，服务账号的 HOME 是 /var/lib/chuan，
        // 于是"人放进 /etc/chuan/playbooks、daemon 读 /var/lib/chuan/.config/chuan/playbooks"
        // ——文件明明在，工具却说没有（2026-10-29 板上踩过）。
        playbooks_dir: file
            .skills
            .playbooks_dir
            .unwrap_or_else(|| config_dir.join("playbooks").to_string_lossy().into_owned()),
        tz_offset_min: parse_offset(&file.app.utc_offset)?,
        identity: std::sync::Arc::clone(&identity),
        net_log: file
            .net
            .log
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/net-access.jsonl")),
        lan_log: file
            .lan
            .log
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/lan-access.jsonl")),
        commands_dir: config_dir.join("commands.d"),
        media_dir: file
            .media
            .dir
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/media")),
        media_keep_days: file.media.keep_days.unwrap_or(30),
        memory_inject_limit: if file.memory.inject_limit == 0 {
            default_memory_limit()
        } else {
            file.memory.inject_limit
        },
        trash_keep_days: file.trash.keep_days,
        config_dir,
        config_path: path.clone(),
        mcp_servers: file
            .services
            .iter()
            .filter(|(_, s)| s.kind.eq_ignore_ascii_case("mcp"))
            .filter_map(|(name, s)| {
                harness_capabilities::McpServer::new(
                    name.clone(),
                    s.base.clone(),
                    s.token_file.as_ref().map(|p| expand_tilde(p)),
                    s.header.clone(),
                    s.extra_headers.clone(),
                    s.tools.clone(),
                    s.catalog.clone().unwrap_or_else(|| "names".into()),
                    match (
                        harness_capabilities::ProxyMode::parse(
                            file.proxy.services.as_deref().unwrap_or("never"),
                        ),
                        file.proxy.url.as_ref(),
                    ) {
                        (harness_capabilities::ProxyMode::Always, Some(url)) => {
                            harness_capabilities::proxy_for(url)
                        }
                        _ => None,
                    },
                )
                .map(|srv| {
                    srv.set_secrets(secrets.clone());
                    if s.who.as_deref().is_some_and(|w| w.eq_ignore_ascii_case("anyone")) {
                        srv.set_who(harness_capabilities::commands::Who::Anyone);
                    }
                    srv
                })
                .map_err(|e| tracing::warn!(service = %name, error = %e, "mcp 初始化失败"))
                .ok()
            })
            .collect(),
        services: file
            .services
            .iter()
            .filter(|(name, s)| {
                if s.kind.eq_ignore_ascii_case("mcp") || s.kind.eq_ignore_ascii_case("ssh") {
                    return false;
                }
                if s.base.trim().is_empty() {
                    eprintln!("跳过 HTTP 服务 {name}：缺少 base");
                    return false;
                }
                true
            })
            .map(|(name, s)| harness_capabilities::Service {
                name: name.clone(),
                base: s.base.clone(),
                token_file: s.token_file.as_ref().map(|p| expand_tilde(p)),
                token_key: s.token_key.clone(),
                header: s.header.clone(),
                extra_headers: s.extra_headers.clone(),
                query: s.query.clone(),
                body: s.body.clone(),
                sign: s.sign.as_ref().map(|g| harness_capabilities::auth::SignConfig {
                    secret_key: g.secret_key.clone(),
                    canonical: g
                        .canonical
                        .clone()
                        .unwrap_or_else(|| "{ts_ms}\n{secret}".into()),
                    encode: harness_capabilities::auth::Encode::parse(
                        g.encode.as_deref().unwrap_or("base64"),
                    ),
                }),
                redirect_hosts: s.redirect_hosts.clone(),
                redirect_rules: s
                    .redirect
                    .iter()
                    .map(|r| harness_capabilities::services::RedirectRule {
                        hosts: r.hosts.clone(),
                        headers: r.headers.clone(),
                    })
                    .collect(),
                expose_to_skills: s.expose_to_skills,
                allow_methods: s.allow_methods.clone(),
                allow_paths: s.allow_paths.clone(),
                header_allow: s.header_allow.clone(),
                secrets: secrets.clone(),
            })
            .collect(),
        ssh_hosts,
        ssh_log,
        secrets,
        library_dir: file
            .library
            .dir
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/files")),
        vision,
        proxy: harness_capabilities::ProxyConfig {
            // 没写配置就沿用标准环境变量（守护进程通常从 systemd 环境继承）
            url: file
                .proxy
                .url
                .clone()
                .or_else(|| std::env::var("https_proxy").ok())
                .or_else(|| std::env::var("http_proxy").ok())
                .filter(|u| !u.trim().is_empty()),
            sandbox: harness_capabilities::ProxyMode::parse(
                file.proxy.sandbox.as_deref().unwrap_or("auto"),
            ),
            web_fetch: harness_capabilities::ProxyMode::parse(
                file.proxy.web_fetch.as_deref().unwrap_or("auto"),
            ),
            services: harness_capabilities::ProxyMode::parse(
                file.proxy.services.as_deref().unwrap_or("never"),
            ),
        },
        sandbox_mounts: file
            .sandbox
            .mounts
            .iter()
            .map(|m| harness_capabilities::Mount {
                src: expand_tilde(&m.src),
                dst: std::path::PathBuf::from(&m.dst),
                ro: m.ro,
            })
            .collect(),
        runtime_dir: file
            .runtime
            .dir
            .unwrap_or_else(|| format!("{home}/.local/share/chuan/rt")),
        pip_index: file.runtime.pip_index,
        npm_registry: file.runtime.npm_registry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A（D43）：预算跟着模型窗口走，而不是永远 24k。
    #[test]
    fn context_budget_follows_window() {
        let info = crate::model_pick::pick("opencode-go", "deepseek-v4.1-flash").unwrap().info;
        assert_eq!(info.context, 1_000_000);
        let (window, budget, from) = resolve_context(0, 0, 0.5, Some(info));
        assert_eq!(window, 1_000_000);
        assert_eq!(budget, 500_000);
        assert_eq!(from, "窗口 × 比例");

        // 显式窗口 > 表；显式预算 > 窗口
        let (window, _, _) = resolve_context(200_000, 0, 0.5, Some(info));
        assert_eq!(window, 200_000);
        let (_, budget, from) = resolve_context(0, 12_000, 0.5, Some(info));
        assert_eq!(budget, 12_000);
        assert_eq!(from, "配置显式", "日志必须能看出预算是人手写死的");

        // 认不出的模型：退回兜底，不猜大窗口
        let (window, budget, from) = resolve_context(0, 0, 0.5, None);
        assert_eq!(window, 0);
        assert_eq!(budget, FALLBACK_CTX_TOKENS);
        assert_eq!(from, "兜底");

        // 部署里实际在用的两个模型都要能认出来，且视觉能力跟着表走
        let glm = crate::model_pick::pick("zai", "glm-5.3-flash").unwrap().info;
        assert_eq!(glm.context, 1_000_000);
        assert!(glm.supports_image(), "glm-5.3-flash 是原生多模态，视觉应自动打开");
        assert_eq!(resolve_context(0, 0, 0.5, Some(glm)).1, 500_000);

        // 比例越界要收口（写 0 或 3 都不该把预算算成 0 或整窗）
        let (_, a, _) = resolve_context(1_000_000, 0, 0.0, None);
        assert_eq!(a, 100_000);
        let (_, b, _) = resolve_context(1_000_000, 0, 9.0, None);
        assert_eq!(b, 1_000_000);
    }

    #[test]
    fn expands_tilde() {
        let p = expand_tilde("~/x/y");
        assert!(p.to_string_lossy().ends_with("/x/y"));
        assert!(!p.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn parses_cli() {
        let args = vec![
            "chuan".to_string(),
            "--provider=zai".into(),
            "--model".into(),
            "glm-5.3-flash".into(),
            "backup".into(),
        ];
        let cli = Cli::parse(args.into_iter()).unwrap();
        assert_eq!(cli.provider.as_deref(), Some("zai"));
        assert_eq!(cli.model.as_deref(), Some("glm-5.3-flash"));
        assert!(cli.backup);
    }

    #[test]
    fn parses_toml() {
        let text = r#"
[telegram]
allowed_users = [1, 2]
[engine]
provider = "zai"
model = "glm-5.3-flash"
api_key_file = "~/k"
[backup]
keep_days = 3
"#;
        let f: FileConfig = toml::from_str(text).unwrap();
        assert_eq!(f.telegram.allowed_users, vec![1, 2]);
        assert_eq!(f.engine.provider, "zai");
        assert_eq!(f.backup.keep_days, 3);
        assert_eq!(f.backup.keep_min, 2);
    }

    #[test]
    fn rejects_unknown_arg() {
        let args = vec!["chuan".to_string(), "--nope".to_string()];
        assert!(Cli::parse(args.into_iter()).is_err());
    }

    #[test]
    fn parses_ssh_service_fragment() {
        let text = r#"
kind = "ssh"
host = "192.0.2.10"
user = "ops"
key_file = "/etc/chuan/secrets/ssh/node-a"
host_key = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
allow_commands = ["uptime"]
auto_approve = ["uptime"]
"#;
        let s: ServiceFile = toml::from_str(text).unwrap();
        assert_eq!(s.kind, "ssh");
        assert_eq!(s.port, 22);
        assert_eq!(s.host.as_deref(), Some("192.0.2.10"));
        assert_eq!(s.user.as_deref(), Some("ops"));
        assert_eq!(s.allow_commands, vec!["uptime"]);
        assert_eq!(s.auto_approve, vec!["uptime"]);
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("app_name", &self.app_name)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("db", &self.db)
            .field("mcp_servers", &self.mcp_servers.len())
            .finish_non_exhaustive()
    }
}

/// 把追加 prompt 接到基础 prompt 末尾（不替换内置规则）。空白内容视为没有。
/// 两段拼接：核心（写死）→ 追加段。空段直接跳过。
///
/// 核心永不缺席：这样"默认规则是什么"永远可回答（`/prompt` 可查）。
/// 只有一个追加口——两个入口（一个"替换"+一个"追加"）当年只是历史包袱，
/// 语义统一后必须合并，否则同一件事有两种说法。
fn compose_prompt(core: &str, append: Option<String>) -> String {
    let mut out = core.trim_end().to_owned();
    if let Some(seg) = append {
        let seg = seg.trim();
        if !seg.is_empty() {
            out.push_str("\n\n");
            out.push_str(seg);
        }
    }
    out
}

#[cfg(test)]
mod prompt_tests {
    use super::compose_prompt;

    #[test]
    fn extra_is_appended_not_replacing() {
        let core = "内置规则";
        assert_eq!(compose_prompt(core, None), "内置规则");
        assert_eq!(compose_prompt(core, Some("  \n ".into())), "内置规则");
        assert_eq!(
            compose_prompt(core, Some("我的追加段".into())),
            "内置规则\n\n我的追加段"
        );
    }

    #[test]
    fn core_is_always_first() {
        let out = compose_prompt("核心", Some("追加段".into()));
        assert!(out.starts_with("核心"), "{out}");
        // 主段不能顶掉核心
        assert!(out.len() > "核心".len());
    }
}
