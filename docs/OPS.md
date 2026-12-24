# 运维基础

> 这一页是"把系统跑起来并维持住"的最小集：配置、密钥、单元、时间、重试、备份、磁盘。
> 设计依据见 `DESIGN.md`，数据结构见 `DATA-MODEL.md`。

---

## 1. 配置

**单一入口**：`~/.config/chuan/chuan.toml`（或 `/etc/chuan/chuan.toml`，用 `--config` 指定）。
优先级：**CLI > 环境变量 > TOML > 内置默认**。

```toml
[app]
name = "home"
# 定时任务用的本地时区偏移（不做 DST）
utc_offset = "+08:00"
timezone = "Asia/Shanghai"

[telegram]
stale_after_s = 300
token_file = "~/.config/chuan/secrets/telegram_token"

[engine]
provider = "zai"                     # echo | zai | opencode-go | openai（通用，需 base_url+model）
model    = "glm-5.3-flash"
api_key_file = "~/.config/chuan/secrets/zai_key"
# system 指令两段式（D21）：核心段写死 → 本项追加。只能追加，不能替换核心。
# 旧名 system_prompt_extra_file 仍可用（会提示改名）；system_prompt_file 已废弃并直接报错，
# 因为它过去是"整体替换"，静默改成追加会让人误以为核心已被覆盖。
# `/prompt` 可查看最终生效的全文。
# system_prompt_append_file = "~/.config/chuan/prompts/persona.md"
# base_url = "..."                   # 覆盖预设；以 /chat/completions 结尾则原样用
# proxy = "http://127.0.0.1:7890"    # 模型走代理；不写=直连
# system_prompt_file = "~/.config/chuan/prompts/system.md"
# 上下文窗口：不写 = 查内置表（models.dev 快照，见 §1.1）。认不出这个模型时才需要手写。
# context_window = 1000000
# 自动预算占窗口的比例（0.1–1.0，默认 0.5）：留一半吸收标称窗口与实际可用量的偏差。
# context_ratio = 0.5

[actor]
max_turns = 8
# 0 = 不限（长任务优先）：卡住靠 单轮 HTTP 超时(180s) / 工具超时 / max_turns / 手工 /cancel 收口
wall_clock_ms = 0
# workspace 清理：/ws 是草稿区，不是档案库；0 = 该维度不设限
workspace_keep_days = 7
workspace_max_mb = 256
# 一轮的 token 总预算（system + 工具说明 + 历史 + 当前消息）；中文按 1 字≈1 token 估算。
# 0 = 自动：按模型窗口 × [engine] context_ratio（D43）。显式写数字则优先，用于临时收紧。
context_budget_tokens = 0
workspace = "~/.local/share/chuan/workspaces"

[lanes]
# 并发配额（D11）：按资源类型限流，不按请求数。0 会被抬到 1。
# 整板约 0.3–0.6 核，调大只会让 TG 长轮询与 timer 抖动。
io = 2          # 文件、短命令、轻工具
compile = 1     # 编译/装包/技能 dry-run（run_skill / publish_skill / install_deps）
external = 1    # 模型请求（也是 provider 限流的第一道闸）
agent = 1       # 子 agent 派生（P4.1 起生效）

[agents]
# 子 agent 闸门（DECISIONS.md D19/D20）。enabled = false 时 delegate 一律拒绝。
enabled = true
max_per_run = 2          # 单个 run 最多派几个子 agent
# tools = ["read", "write", "exec", "playbook", "web_fetch", "keep", "files",
#          "kb_ingest", "kb_search", "kb_read", "kb_list", "kb_select",
#          "kb_outline", "kb_outline_set", "kb_file"]   # 默认值（不含 kb_forget）
#   子 agent 能看到的工具。默认只给免审批域；放宽这里不等于放宽权限（审批域仍会拦）。
max_turns = 6            # 单个子 agent 的轮数上限
max_tokens = 20000       # 单个子 agent 的 token 预算（prompt+completion）
wall_ms = 120000         # 单个子 agent 的墙钟上限
# 并发由 [lanes] agent 控制（默认 1）。
# 前台 delegate 会阻塞父 run；父 run 的"卡住判定"在工具执行期间放宽到 30 分钟
# （模型阶段仍是 180s）。更长的活请用 background=true。
# 后台任务**全部**跑完后叫醒父 agent 收尾：消息里带原任务、子 agent 结论与待办，
# 落到**当前** epoch（/new 之后也能收到）。同一批只唤醒一次；由唤醒产生的 run
# 再派的任务不再唤醒，避免链式。关掉就是"只推一条完成通知，等你发话"。
resume_on_done = true
# 前台静默多少秒后才启动后台任务；0 = 不等（会与前台抢模型车道，首字变慢）
# 任务 tick 是 5s 一次（提醒仍是 30s），所以最坏等待 ≈ background_idle_s + 5s
background_idle_s = 5
#
# 角色：模型只能点名；内容可以写在主配置里，也可以由 agent 用 role 工具写进 roles_dir。
# 工具只能比上面的 tools 更窄。
roles_dir = "~/.config/chuan/roles"   # install.sh 的示例配置用 /etc/chuan/roles（agent 可写）
# [agents.roles.coder]
# system_prompt_file = "~/.config/chuan/prompts/coder.md"
# model = "deepseek-v4.1-flash"      # 可选，缺省继承 [engine]
# tools = ["read", "write", "exec", "playbook"]
# max_turns = 10
# max_tokens = 40000
# wall_ms = 300000
#
# [agents.roles.tutor]
# system_prompt_file = "~/.config/chuan/prompts/tutor.md"
# tools = ["read", "write", "web_fetch"]
# max_turns = 4
#
# 现成角色（coder / tutor / researcher / ops）与日常话术见 ROLES.md。
# roles_dir 里的布局（agent 用 role 工具维护，热加载、不用重启）：
#   <roles_dir>/coder.toml   description/model/tools/max_*
#   <roles_dir>/coder.md     角色提示词（原样追加在父 system 之后）
# 同名时以主配置为准（防止"改了配置却不生效"）。
# 注册后父会话的机会清单里会多一行"可派子 agent 的角色：…"，模型据此决定 role。
# 子 agent 默认继承 [engine]；要给某个角色换便宜模型，就在该角色里写 model（只能更窄，不能越过白名单）。

[budget]
# 0 = 不限。按本地自然日/自然月统计，超限直接拒绝（run 入口 + delegate 前各查一次），
# 不排队、不静默降级；拒绝文案里会写清"用了多少 / 上限多少 / 改哪个字段"。
daily_tokens = 0
monthly_tokens = 0

# [pricing]：金额口径**尚未实现**（D20 只做了 token 闸门）。
# 现在 cost_est 恒为 0，`/usage` 会显示"金额未配 [pricing]"。
# 落地时再加：单位 元/百万 token，按 model 查表，查不到记 0 并打 warning。

[storage]
db = "~/.local/share/chuan/chuan.db"
lock = "~/.local/share/chuan/chuan.lock"

[skills]
dir = "~/.local/share/chuan/skills"
# 沉淀 SOP（可选）；默认读 ~/.config/chuan/prompts/distill.md，找不到用内置
distill_prompt_file = "~/.config/chuan/prompts/distill.md"
# 操作规范目录（playbook），可覆盖内置 SOP
playbooks_dir = "~/.config/chuan/playbooks"

[identity]
# 主人是谁（D30）：owner = 下面某个 user 的 id。**不写 = 没有主人**，启动报错退出（退出码 2）。
owner = "owner"
# 白名单唯一来源（D26）。一人可以绑多个账号（同一通道也行），也可以写多个人。
# 未绑定的地址会收到「未授权」，不跑模型；没有 default_user 兜底。
[[identity.user]]
id = "owner"
name = "主人"
channels = [
  "telegram:123456789",
  # "telegram:987654321",          # 同一个人的第二个 TG 号
  # "weixin:o9cq...@im.wechat",    # 扫码后 weixin-login 会打印主人的 id
]

# [[identity.user]]
# id = "kid"
# name = "小孩"
# channels = ["telegram:555555555"]

# 除 owner 外，其余已绑定的人一律是 **member**（fail closed）：
# 不发审批卡、不能跑 host / install / 发技能；只能沙盒、出网、看宿主状态，
# 以及 who = "anyone" 的命令条目（打印、查墨量）。给家人开口子用条目，不要放松 [policy]。

[policy]
# 审批轴是"执行域"（能力越界），不是命令黑名单：
#   sandbox      沙盒内（/ws 可写、宿主不可见、无网络）→ 问也没用
#   self_modify  改自身（装/回滚技能、改配置）        → 该问
#   outbound     出网：真正的闸是域名白名单          → 白名单内免问
#   host         宿主执行（L1，chuan 身份）           → 默认逐条问
#   host_elevated 宿主提权（L2，经 chuan hostd）      → 默认关闭
#   host_observe 宿主只读观测（/proc、systemctl status）→ 免问
sandbox = "allow"
self_modify = "ask"
outbound = "allow"
lan = "ask"        # 内网调试（有网卡，局域网+公网都可达）
install = "ask"    # 装依赖（pip/npm，供应链动作）
host_observe = "allow"
host = "ask"
host_elevated = "deny"
# 额外加严的工具名（只能加严，不能放松 host_elevated = "deny"）
require_approval = []

# 角色上限（D30）：除 sandbox / outbound / host_observe 外，member 一律 Blocked
# （不是 Ask，也不发卡）。给家人开放动作请用命令条目（见下面「命令条目 commands.d」），
# 不要靠放松这里是 allow——那等于对所有人生效。

# 命名服务（可选）。kind = "http"（默认）或 "mcp"。
# token 只放凭据文件：LoadCredential 用 0400 root:root，服务 token 用 0440 root:chuan
# [services.dida]
# kind = "mcp"
# base = "https://mcp.dida365.com"
# token_file = "~/.config/chuan/secrets/dida_token"
# tools = ["create_task", "list_undone_tasks_by_time_query"]

# 取文件本体（`http(service=…, path=…, save_to="file.bin")`）。
# 端点是 3xx 时，宿主只跟随**白名单里的主机**，且第二跳不带服务的鉴权头；
# 临时凭证与响应体都不进上下文、不进日志。不配 redirect_hosts 就一律不跟随（默认最严）。
# [services.storage]
# base = "https://storage.example.com"
# token_file = "~/.config/chuan/secrets/storage_token"
# redirect_hosts = ["*.cdn.example.com"]
#
# 有的网盘对直链有 UA 要求（百度 >20MB 必须 User-Agent: pan.baidu.com）。
# 这类头**按目标主机**配置，不会跟着服务发给别家 CDN：
# [[services.storage.redirect]]
# hosts = ["*.pcs.baidu.com", "*.baidupcs.com"]
# headers = [["User-Agent", "pan.baidu.com"]]
#
# 上传文件本体（流式、不走内存；请求头里可以放目标路径这类参数）：
# http(service="storage", method="PUT", path="/api/fs/put",
#      upload_from="dir/file.pdf", headers={"File-Path": "/dir/file.pdf"})
```

### 让技能调用有鉴权的服务（D41）

技能脚本**不拿密码、也不开网卡**：`run_skill` 在宿主侧为本次执行起一个 unix socket，
脚本按一行 JSON 的协议请求，宿主校验后注入凭据、代发、留痕。三张白名单缺一不可：

```toml
# [services.router]
# base = "http://192.0.2.1"
# token_file = "~/.config/chuan/secrets/router_admin"   # 一行 base64("user:password") 或令牌
# header = "X-Auth: Basic {token}"                       # 宿主注入；脚本设不了鉴权头
# extra_headers = [["Content-Type", "text/plain"]]
# expose_to_skills = true
# allow_methods = ["POST"]
# allow_paths = ["/api/"]                                # 以 / 结尾 = 前缀匹配
# [services.router.header_allow]
# "X-Action" = ["GetStatus", "SetWifi"]                  # 动作白名单；表外拒绝
```

技能侧：`skill.json` 写 `"services": ["router"]`，脚本从 stdin 的 `_gateway` 取 socket 路径：

```json
{"method":"POST","path":"/api/","headers":{"X-Action":"GetStatus"},"body":{}}
```

宿主回一行 `{"status":200,"body":"…"}`；被拒时回 `{"error":"…"}`。约束：
`network: true` 与 `services` 互斥；每服务每次执行最多 64 次转发、请求体 ≤64KB、
响应 ≤1MB、单请求 20s。**删除服务即收回入口**。

这套配置不必手写：让 agent 用 `service` 工具提出，审批卡会列出
「目的地 / 方法 / 路径 / 可设置的头（动作）/ 凭据文件」；批准后立即生效并写入
`services.d/<name>.toml`，重启不丢。安装技能时 `publish_skill` 的 `services` 参数
必须与 `skill.json` 一致，卡上同样会列出这份清单。

给 agent 的完整步骤在**内置规程** `playbook("service-gateway")` 里（凭据格式、开通参数、
脚本协议、排错对照）；可用 `<config>/playbooks/service-gateway.md` 覆盖。

## 定时任务（提醒）的三种形态

`remind` 建的是"到点做什么"，形态由参数决定，**优先级 `message` > `skill` > `text`**：

| 形态 | 参数 | 到点行为 | 谁能建 |
|---|---|---|---|
| 静态 | `message` | 只发这句话（不跑模型、不跑脚本） | 任何人 |
| 钉住脚本 | `skill`（不带 `polish`） | 跑已安装技能，stdout 发回 | 任何人 |
| 脚本 + 加工 | `skill` + `polish` | 先跑脚本，**再跑一轮模型**加工输出 | 任何人 |
| 跑模型 | 只有 `text` | 把 `text` 当用户消息重新跑一轮（**带着工具面**） | 任何人 |

后两种会跑模型，但**执行时继承创建者自己的权限范围**（不是 owner 的），所以家人建它
也做不了超出自己权限的事。家人建成这类任务后，owner 会收到一条通知（内容 + 下次时间 +
怎么取消），只通知一次，不弹卡。

- **`message` 与 `text` 互斥**：一旦有 `message`，`text` 里的指令永远不会执行。
  "到点调钉钉"这类必须是 `text` 形态（或 `skill`），别同时给 `message`。
- 到点对外发消息（钉钉机器人等）走**出网工具**（`http(service="dingtalk")`），不是"投递目标"：
  `service` 只是配置，调用属于出网域（默认免问）。
- 多通道：建提醒时记下 `channel` / `chat`（或 `targets` 数组）。静态形态逐个目标投递；
  `text` 形态只把**模型回复**发回创建时的那个会话，其它目标要靠模型自己调 `http` 发。
- 家人也能用 `text` / `skill` + `polish`；到点那一轮继承创建者的权限，owner 会收到一条
  通知（可见性用于兜底，不靠拦）。
- **到点那一轮不弹卡**：`text` / `polish` 的 run 遇到需要审批的步骤（`host` / `install` /
  `lan` / `service` 这类）会**直接跳过**并立刻给 owner 一条"有条定时任务需要审批"，
  不会建卡、不会白等 10 分钟。想让任务真正做完，就该用默认免问的路径：
  `exec`（沙盒）、`http`（出网）、`read/write`、`keep`。
- **失败不再无声**：定时任务整轮没跑成（失败 / 被挡 / 取消）→ owner 也会收到一条结果通知，
  创建者那边照常收到那一轮自己的回复。
- **创建时就有预告**：建 `text` / `skill`+`polish` 的提醒时，回执会写明"到点没有人在场，
  需要审批的步骤会被跳过"——这是唯一能提前给出的诚实预告（那一轮具体调什么由模型决定）。

## 命令条目（`commands.d`，D31）

打印、查墨量这类**家人也要用**的动作不弹审批卡，而是走"命令条目"：一条 = 一个名字 +
执行环境 + argv 模板 + 封闭参数域。写进表就免审批（`[policy]` 的 `deny` 仍是天花板）。

- 目录：`<config>/commands.d/<name>.toml`，**一文件一条**；权限 `0770 root:chuan`
  （同 `services.d`，否则重启后加载不到），并列入强制遮蔽。
- 谁写：**只有内核在主人批准后写**。agent 走 `capability(action="propose_command", command={...})`
  提交提案（只写草稿，且先自校验）；你不批，它不会落盘。`command.summary` 是**一句人话**
  （"这个能力做什么"），审批通知只显示它，不显示命令与参数。批准方式：agent 提完后，
  你的每个通道会收到一条“命令条目提案（新增/删除）… 批准：`/approve <id>`”的消息；
  批准后内核原子写入 `commands.d/` 并记 `command.installed`，下一次调用即时生效（按 mtime）。
  删除同样是提案：`capability(action="remove_command", name="print_file")`。
- 坏了怎么办：单个文件解析失败**只废那一条**（其余照常），日志里有一行
  `命令条目解析失败（只废这一条）`，指名是哪个文件、为什么。
- **改 ipptool 定义时注意兼容性**：`requested-attributes` 的值必须**单行逗号分隔**，
  `STATUS` 必须是 IPP 关键字（`successful-ok`）。板上 CUPS 2.4.12 对这两点都比开发机严格，
  写错分别报 `Unexpected token …` / `Bad STATUS code`。
- **墨量只能走 IPP**：`lpstat -l` 在板上实测 exit=0 但**不报** marker-levels，
  所以默认的 `supplies` 用 `ipptool -t ipp://localhost/printers/{printer} /etc/chuan/ipptool/supplies.test`。
  `/etc/chuan/ipptool/supplies.test` 是**定向查询**：状态、能力、`media-supported`（支持哪些纸型）、
  `sides-supported`、marker-* 都查，但不含 `media-col-database` 这类几十 KB 的块。
  要临时全量排查，仍可以用 `lan_exec`（会审批）。
  IPP 没有"默认打印机"的 URI，所以条目带一个 `printer` 枚举；安装脚本首次安装时
  会用 `lpstat -e` 把枚举填成本机队列名（换机器就手改这一行）。
- 模型怎么知道有条目：每轮 system 会注入**已生效条目的签名**（名字 + 参数域，
  不含命令原文），并写明"有对应条目就用它"。不注入的话它只会用 `lan_exec`（每次都要审批）。
- 审计：每次执行写一行到 `[lan] log`（默认 `<data>/lan-access.jsonl`）：
  条目名、解析后 argv、指纹、exit、耗时、发起者。

```toml
# commands.d/print_file.toml
env = "lan"                  # lan（v1）| host（触发式）。install 永不进表
argv = ["/usr/bin/lp", "-d", "{printer}", "-o", "media={media}", "{file}"]
timeout_ms = 20000
who = "anyone"               # owner（默认）| anyone —— 家人要用这条就写 anyone
[params]
printer = { enum = ["HP-DeskJet-2720"] }
media   = { enum = ["A4", "B5", "photo_4x6"] }
file    = { file = ["/ws"] }
```

参数域只有四种：`enum` / `file`（v1 的根只有 `/ws`；执行时 canonicalize，拒绝符号链接逃逸）/
`int { min, max }` / 封闭 `pattern`（`{ chars = "A-Za-z0-9 _-", min = 1, max = 12 }`）。
**没有"自由字符串"**——那正是免审批的前提。要打聊天里的图片，模型会先 `cp` 到 `/ws`：
`lan` lane 不挂 `/media`，这是故意的。
`argv[0]` 必须绝对路径。`install`（包名是开放域）与 `host_elevated`（双真相）不进表，
理由与触发条件见 `DECISIONS.md` D31 §12。

### 1.1 内置模型表（窗口 / 输出 / 输入模态）

`apps/home/src/model_window.rs` 是 **models.dev 的离线快照**，由脚本生成、随二进制编译进去。
运行期**不联网**查表：出网只有两条路（不变量 9），启动时偷偷请求 models.dev 会绕过审计。

```bash
python3 scripts/gen-model-windows.py                 # 联网拉 api.json 并重写表
python3 scripts/gen-model-windows.py --input api.json # 用本地快照（403 时这么办）
```

表里只有数据；"provider 对不上怎么退"在 `apps/home/src/model_pick.rs`，四级：
**① provider+model 精确 → ② 同 provider 去版本（`-1017`/日期/`-latest`）→
③ 同名跨 provider 均值 → ④ 去版本同名跨 provider 均值**，都不中才退回兜底。
provider 有别名表（`zhipu/glm → zai`、`dashscope/bailian/qwen → alibaba`、`kimi → moonshotai` 等），
model 侧也接受 `vendor/` 前缀、`-1017` 日期尾巴、`:free` 变体这类写法；
启动行会写清是哪种命中（`来源 精确匹配` / `来源 同名均值(3 家)` / `来源 未知（兜底）`）。
均值和实测不符就覆盖：

```toml
[engine]
context_window = 262144    # 只有这一家的真实窗口是 256k 时，一行覆盖
```

**默认覆盖 38 个第一方提供方 / 867 个模型**（中国厂商及其订阅入口、主流海外厂商、
opencode 系列）。刻意**不收**聚合站与中转站（openrouter / nano-gpt / llmgateway / vercel / kilo …）：
它们列的九成是别家的同一个模型，收进来只会撑大文件并把均值带偏——用它们的人走
"provider 对不上 → 同名模型均值"这条回退即可。同理不收 amazon-bedrock / azure（id 带区域命名空间）。
要临时加：`python3 scripts/gen-model-windows.py --providers a,b,c`。

只收对话模型：输出不含 text 的（画图、语音合成）和窗口 < 4096 的（embedding / whisper /
prompt-guard）在生成阶段就被滤掉，免得"窗口可疑"的断言变成噪音。

这三项数据的用途：

1. `[actor] context_budget_tokens = 0` 时按 `窗口 × context_ratio` 算历史预算（D43）；
2. `[vision] enabled` 不写时，按"输入模态是否含图片"自动开关；
3. 每轮结束那行"上下文 x%"的分母（`config` 启动行会打印窗口、预算**来源**与模型能力，
   认不出会明说；来源是「配置显式」说明这条预算是人手写死的，不会跟着窗口变）。

**用中转站 / 云厂商兼容模式**：`provider = "openai"` + 显式 `base_url` 与 `model`（走标准
OpenAI 兼容面，不加任何厂商专属头）。表里认不出这个 `model` 时按"同名均值"或兜底处理，
启动行会写明是哪一种。

> 升级后预算仍是 24000、且启动行写着「配置显式」：说明 `/etc/chuan/chuan.toml` 里还留着
> 老的 `context_budget_tokens = 24000`（旧示例配置带的）。删掉那一行或改成 `0`，重启即按窗口算；
> 显式值只有窗口 10% 以下时，启动日志会额外提示一句。

**换模型后如果启动行显示"窗口 未知（用兜底 24000）"**：先重跑脚本；models.dev 还没有它，
就在 `[engine] context_window` 写死一个数。不要靠"看起来没报错"推断它生效了。

## 视觉（图片理解）

```toml
[vision]
# enabled = true      # 不写 = 自动（内置模型表里该模型输入含图片就开）
```

- 开启后，聊天里的图片（jpeg/png/webp）作为多模态内容随当轮消息发给模型，**能被"看见"**；
- 默认按模型能力自动判断：表来自 `models.dev` 快照（`apps/home/src/model_window.rs`），
  认不出模型时不猜，按"关"处理并只给路径；
- 限制：每轮最多 4 张、单张 ≤4MB；历史里只保留 `/media/...` 路径，旧图不会重复上传；
- 隐私：**开这个等于把图片发给模型提供商**。家里有小孩照片，想清楚再开；
- 关闭时模型只拿到文件路径，会明确说"看不到图片内容"。

## 微信多账号（每个家人一个 bot）

ClawBot 是"每人一个"：一个 bot 只服务扫码的那个微信号。所以加人 = **让他自己扫一次码**。

```json
{ "accounts": [
    { "bot_token": "…", "bot_id": "f381…@im.bot", "user_id": "o9cq80_…@im.wechat", "base_url": "https://ilinkai.weixin.qq.com" },
    { "bot_token": "…", "bot_id": "a72b…@im.bot", "user_id": "o9cqXY_…@im.wechat", "base_url": "https://ilinkai.weixin.qq.com" }
] }
```

流程：

1. `sudo chuan --config /etc/chuan/chuan.toml weixin-login`，让对方用**他自己的手机**扫；
2. 成功后 `accounts` 里自动多一条（同一个人重扫是**覆盖**那一条，不会重复）；
3. 把打印的 `user_id` 写进 `[identity]` 对应人的 `channels`：`"weixin:o9cq…@im.wechat"`；
4. `systemctl restart chuan`。

- **加新人不用停服务**（服务还不认识新 token，互不影响）。
- **重扫已有的人要先停**：旧 token 可能被作废，而服务把 token 读在内存里。
- 每个账号的游标独立（`wx.buf:<bot_id>`），额度也按各自会话算，互不挤占。

## 启动失败与退出码

| 退出码 | 含义 | 行为 |
|---|---|---|
| `0` | 正常退出（收到 SIGTERM / Ctrl-C） | — |
| `1` | 运行期错误（网络、数据库等） | `Restart=always` 会重试 |
| **`2`** | **配置错误**（`[identity]` 为空、凭据缺失、通道名不认识、废弃字段） | **不重试**（unit 里 `RestartPreventExitStatus=2`），只留一条 `配置错误: …` 在 journal 里 |

配置错了重启一万次也没用，所以直接停住——否则会瞬间打满 `StartLimitBurst`，
表现成"服务反复崩"，掩盖真正的原因。

## 代理（proxy）

板子在国内、GitHub/Telegram/境外 API 都要过代理时，**一处配置全用它**：

```toml
[proxy]
url = "http://127.0.0.1:7890"   # 留空则读 https_proxy / http_proxy
sandbox   = "auto"    # auto = 只在 lan_exec(proxy=true) 时注入 / always / never
web_fetch = "auto"    # auto = 直连失败再试代理 / always / never
services  = "never"   # http/mcp 默认直连（国内服务绕代理更慢）
```

用到它的地方：

| 位置 | 行为 |
|---|---|
| Telegram | `CHUAN_PROXY` 优先，其次 `[proxy].url`，都没有则 reqwest 读环境变量 |
| 模型（LLM） | 只看 `[engine] proxy` / `CHUAN_LLM_PROXY`，与 `[proxy]` 无关 |
| 联网 lane | `lan_exec(proxy=true)` 或 `sandbox="always"` 时注入 `http_proxy/https_proxy/all_proxy` + `no_proxy` |
| 离线 lane | **不注入**：没有网卡，注入了也连不上；`exec` 因此不提供 `proxy` 参数 |
| `web_fetch` | 双客户端；`auto` 先直连、失败再走代理；`proxy=true/false` 可显式覆盖 |
| `install_deps` | **总是**带代理（pip/npm 几乎一定要出网） |
| `http` / `mcp` | 仅 `services="always"` 时走代理 |

**不需要**在 systemd unit 里加 `Environment=https_proxy=...`——配置里写了就够了（除非你只是想让 `[proxy].url` 留空、靠环境变量兜底）。

注意：联网 lane（`lan_exec`、`network: true` 技能）**不隔离 netns**，所以里面的 `127.0.0.1` 就是宿主 loopback，能直接连本地代理；离线 lane（`exec`）连 `lo` 之外什么都没有，DNS 都不通，代理无从谈起。

**安装阶段**的代理是另一回事（下载 GitHub 资产）：见 README 第 0 节，用 `curl -x "$P" ... | sudo https_proxy="$P" bash`，或 `sudo ./install.sh --proxy "$P"`。

## 凭据与路径

| 东西 | 位置 | 谁创建 |
|---|---|---|
| 凭据（token/key） | `<config>/secrets/<name>`，目录 `0750 root:chuan`，文件见下 | **主人**（agent 只使用，永不读取内容） |
| 微信凭据 | `<weixin.credential_file>`（`chuan weixin-login` 写，0640，**归属跟随目录**），`accounts` 数组，每项一个 bot（bot_token / bot_id / 主人 id） | 扫码登录 |
| 主配置 | `<config>/chuan.toml` | 主人 |
| 运行期新增服务 | `<config>/services.d/<name>.toml`（目录 `0770 root:chuan`） | agent 通过 `service` 工具写；安装脚本预建，缺了会导致"本进程可用、重启丢失" |
| playbook（SOP/API 说明） | `<config>/playbooks/<topic>.md`（目录 `0770 root:chuan`） | agent 通过 `publish_playbook`；主人也可手写 |
| 技能 | `<skills>/<name>/` | agent 通过 `publish_skill` |
| 文件库（长期） | `<library>/<digest>/<name>` | agent 通过 `keep` |
| 聊天附件 | `<media>/<digest>.<ext>` | 通道自动落盘（30 天） |
| 工作区（沙盒 `/ws`） | `<workspace>/` | agent（7 天清理） |

规则：

- agent 传给 `service` 的 `token_file` 必须是**宿主机绝对路径**（允许 `~/`），
  且 `canonicalize` 后必须落在 `<config>/secrets/` 内——防止把任意宿主文件当 token 发出去；
- **权限分两种**，别一律 `0400 root:root`：
  - `LoadCredential` 注入的（`telegram_token`、模型 key）：`0400 root:root`——systemd 以 root 读，进程拿 fd；
  - `service` 的 `token_file`（dida365、weread…）：`0440 root:chuan`——**daemon 自己以 chuan 身份读**。
    目录本身也必须 `0750 root:chuan`，否则光是 `x` 位缺失就会 `Permission denied`（不是文件权限问题）；
- 凭据内容只由宿主在发请求时读取，**不进上下文、不进日志、不进技能**；
- 带签名的 webhook（钉钉/飞书）用 `sign` 在宿主侧算 HMAC-SHA256，见 README「带签名的 webhook」；
- 工具输出在进上下文与账本前会过一遍泄漏检测（`harness_kernel::leak`），命中打码并记 `warn`；
- 这些路径会按实际配置注入 system prompt，所以可以直接问 agent「key 该放哪」；
- **可写目录必须同时在 unit 的 `ReadWritePaths` 里**：`ProtectSystem=strict` 下 `/etc` 整体只读，
  只改目录权限不够。agent 会写的四个子目录（`playbooks` / `services.d` / `roles` / `commands.d` /
  `capabilities`）已写进 `deploy/chuan.service`；遗漏的表现是"目录权限看着没问题，但工具报
  `Read-only file system`/写临时文件被拒"。`scripts/check-install.sh` 会断言这一条。

### 统一落盘加密（`chuan secrets`，Phase 1）

除了启动引导凭据（`telegram_token`、`zai_key` 继续由 systemd `LoadCredential=` 注入），业务凭据（`<config>/secrets/<name>`、`weixin.json`、`oauth` 状态与 token、未来的 `secrets/ssh/<name>`）均已支持统一 32B `chuan_master` + `CHUAN_SEC_V1`（AES-256-GCM + AAD）加密存储，且运行期兼容已有明文。常用运维命令如下（完整安全模型见 `docs/SECURITY.md §4`）：

```bash
chuan --config /etc/chuan/chuan.toml secrets init-master      # 生成 32B 主密钥并给出 systemd drop-in 步骤
chuan --config /etc/chuan/chuan.toml secrets status           # 查看主密钥指纹与各凭据加密/校验状态
chuan --config /etc/chuan/chuan.toml secrets set <name>       # 无回显读入 token 或 SSH 私钥并加密写盘
chuan --config /etc/chuan/chuan.toml secrets migrate --dry-run
chuan --config /etc/chuan/chuan.toml secrets migrate          # 原地加密已有明文（留 .bak 后原子替换）
chuan --config /etc/chuan/chuan.toml secrets rekey --old-key <old> --new-key <new>
```

通过 systemd drop-in（`/etc/systemd/system/chuan.service.d/master-key.conf` 与 `chuan-oauth-mcp.service.d/master-key.conf`）写入 `LoadCredentialEncrypted=chuan_master:/etc/chuan/secrets/chuan_master.cred`，后续升级 `install.sh` 不会覆盖该 drop-in，并会自动同步修正 `chuan_master*` / `*.cred` / `*.bak*` 的 `0400 root:root` 权限。已删除明文 `chuan_master` 且仅保留 `chuan_master.cred` 时，以 `sudo chuan secrets set/status/migrate` 运行会在未显式传 `--master-key` 时自动调用 `systemd-creds decrypt` 解密加载主密钥（也可通过 `--master-key <file.cred>` 显式指定）。

### 远端运维主机（`kind = "ssh"`，Phase 2）

远端 SBC/VPS 通过 `services.d/<name>.toml`（`kind = "ssh"`）接入，属于高危域 `Domain::Remote`（`[policy] remote = "ask"`，成员不可用）。私钥必须先由主人录入 `<config>/secrets/ssh/<name>`，并固定远端 `SHA256:...` 公钥指纹：

```bash
ssh-keyscan -t ed25519 192.0.2.10 | ssh-keygen -lf -   # 获取远端主机指纹 SHA256:...
chuan --config /etc/chuan/chuan.toml secrets set node-a --kind ssh
```

对应的 `services.d/node-a.toml`（也可在聊天里走 `service(action="add", kind="ssh", ...)` 审批写入）：

```toml
kind = "ssh"
host = "192.0.2.10"
port = 22
user = "ops"
key_file = "/etc/chuan/secrets/ssh/node-a"
host_key = "SHA256:..."
timeout_s = 30
# allow_commands = ["uptime", "systemctl status"]   # 可选命令前缀白名单（拒 shell 拼接符）
# auto_approve = ["uptime"]                         # 可选：仅对主人免审批的精确只读命令
```

工具 `ssh` 支持 `exec` / `list` / `put` / `get`。`put`（上传）与 `get`（下载）由框架在宿主
进程内流式传输，agent 只提交路径和校验码：

```json
{"action":"put","host":"node-a","local":"scripts/deploy.sh","remote":"/tmp/deploy.sh","sha256":"<64位hex>"}
{"action":"get","host":"node-a","remote":"/var/log/app.log","local":"inbox/app.log","sha256":"<可选>"}
```

- `local` 一律是**相对 `/ws` 的路径**（不能绝对路径/`..`/软链逃逸）；`remote` 必须是远端绝对文件路径。
- `put` 必填 `sha256`：先校验本地文件，再上传到远端临时文件并用远端 `sha256sum` 复核，通过后
  `mv` 原子替换；`get` 可选 `sha256`：总会比对远端哈希与下载内容，返回实际 `sha256`/字节数。
  校验失败/超时/取消会清理临时文件，不留下半截目标。
- 一次传输只弹一张审批卡（只含主机、路径、校验码等元数据）；大小上限 512MB，`timeout_s`
  为整次传输总时限。远端需要 `sh`、`cat`、`mv`、`sha256sum`。
- 审计仍写 `<state>/ssh-access.jsonl`，每次 put/get 记录 action、路径、字节数、期望/实际
  sha256、状态与错误（错误过 `leak::redact`）。
- `allow_commands` / `auto_approve` 只约束 `exec`；`put`/`get` 保持 `Domain::Remote` 的逐次审批。

`<config>` 默认 `~/.config/chuan`，`<skills>/<library>/<media>` 默认在 `~/.local/share/chuan/` 下。

```toml
[memory]
# 长期记忆（facts）最多注入多少条；默认 1000。超限时只保留最近的，
# 更聪明的筛选（2-gram + IDF）见 MEMORY-RANK.md，尚未实现。
# 记忆整理由主人发 /curate 触发：模型先看 memory_list，再用
# remember(..., replaces=[旧编号]) 原子合并替换；`/facts` 会标出家庭/个人。
inject_limit = 1000

[library]
# 文件库：keep 存下来的产物（永久）
dir = "~/.local/share/chuan/files"

[trash]
# 回收站：被删的资料原件（files/.trash）与被删的服务/角色/规范配置
# （<config>/services.d/.trash 等）。过期才真删；0 = 永不清理。
keep_days = 30

[sandbox]
# 显式授权给沙盒的宿主挂载（默认空）。例：让技能能用 CUPS
# mounts = [{ src = "/run/cups", dst = "/run/cups", ro = true }]
# ⚠ ro = false 同样受 unit 的 ReadWritePaths 限制：源路径在本进程里是只读时，
# bwrap 只能继承 ro。启动日志会 warn「沙盒挂载标了可写，但源路径所在的挂载…是只读」。

[net]
# 出网访问记录（JSONL，8MB 自动轮转），net_log 用它做审计
log = "~/.local/share/chuan/net-access.jsonl"

[runtime]
dir = "~/.local/share/chuan/rt"
# venv 带 --system-site-packages：apt 装的 python 包可直接用；
# pip 装进 /py 的包优先命中。大件优先 apt，缺的再用 install_deps。
# pip_index = "https://mirrors.tuna.tsinghua.edu.cn/pypi/web/simple"

[backup]
dir = "~/.local/share/chuan/backups"
keep_days = 7
keep_min = 2
max_total_mb = 256
```

**优先级示例**（已实测）：

| 来源 | provider |
|---|---|
| TOML 写 `zai`，无其它覆盖 | `zai` |
| `CHUAN_PROVIDER=echo` | `echo` |
| `CHUAN_PROVIDER=echo` + `--provider zai` | `zai`（CLI 赢） |

**环境变量覆盖**（保留兼容名）：

| 变量 | 覆盖 |
|---|---|
| `CHUAN_CONFIG` | 配置文件路径 |
| `CHUAN_PROVIDER` / `CHUAN_MODEL` / `CHUAN_BASE_URL` | `[engine]` |
| `CHUAN_KEY_FILE` / `CHUAN_API_KEY` | `[engine]` 密钥 |
| `CHUAN_LLM_PROXY` | `[engine]` 代理 |
| `CHUAN_TELEGRAM_TOKEN` / `_FILE` | Telegram token |
| `CHUAN_ALLOWED_USERS` | 逗号分隔 |
| `CHUAN_DB` / `CHUAN_LOCK` / `CHUAN_WORKSPACE` | 路径 |
| `CHUAN_SYSTEM_PROMPT_FILE` | system prompt（整体替换） |
| `CHUAN_SYSTEM_PROMPT_EXTRA_FILE` | 追加到内置 system prompt 末尾（推荐） |

**命令行**：

```bash
chuan                                   # 用 TOML
chuan --config /path/chuan.toml          # 指定配置
chuan --provider echo                    # 临时覆盖
chuan backup                             # 备份 + 按策略清理
```

**密钥不写进 TOML**：只允许 `token_file` / `api_key_file` 引用（CLI 与环境变量中的明文仅用于临时调试）。

## 宿主执行与授权（P4.6）

> **现状**：P4.6-A 已实现（`host` / `sys` / `capability` 三个工具 + 授权表热加载）；
> **P4.6-B（user timer 上板验证）与 P4.6-C（`chuan hostd` 提权）未做**。
> 设计见 `DECISIONS.md` D22、`INTERFACES.md §6.4`。

三条边界，都不含领域语义：

| 边界 | 身份 | 用途 |
|---|---|---|
| L1 `host` | `chuan` | 宿主上的普通命令：`systemctl --user`、读日志、跑 timer 脚本 |
| L2 `hostd` | `root` | 极少数需要 root 的动作：`apt-get`、系统 unit 生命周期 |
| L3 `sys` | 进程内 | 只读 `/proc`、`/sys`：load、内存、进程、cgroup |

```toml
# 路径按实际安装位置替换（`<state>` 默认 /var/lib/chuan；`/run/user/<uid>` 用 `id -u chuan`）
[host]
net = "host"        # 共享宿主 netns：能连 127.0.0.1 的代理与 D-Bus
# 默认「极小」——要新目录就加一行，不用改代码、不用重启（按 mtime 热加载）
[host.path]
"/usr"   = { mode = "ro" }
"/lib"   = { mode = "ro" }
"/lib64" = { mode = "ro" }
"/bin"   = { mode = "ro" }
"/sbin"  = { mode = "ro" }
"/etc"   = { mode = "ro" }
"/proc"  = { mode = "ro" }
"/sys"   = { mode = "ro" }
"/var/log/journal"     = { mode = "ro" }   # journalctl 读日志（配合 systemd-journal 组）
"/run/systemd/system"  = { mode = "ro" }   # sd_booted() 就看这个目录；缺了 systemctl 直接报 "not booted with systemd"
"/run/dbus"            = { mode = "ro" }   # 系统总线（systemctl 用）
"/run/dbus/system_bus_socket" = { mode = "ro" }
"/run/user/1000"              = { mode = "ro" }   # systemctl --user 的控制 socket（只连不写）
"/var/lib/chuan/.config"      = { mode = "rw" }   # user unit 文件（XDG_CONFIG_HOME）
"/var/lib/chuan/timers"       = { mode = "rw" }   # timer 要跑的脚本

# 默认 approval = "always"：写进这张表就是"默认挂载 + 免问"。
# 写 "once" 表示**默认不挂**、必须每次在 host(grant=[...]) 里点名（只读、弹审批卡）：
# "/home" = { mode = "ro", approval = "once" }
# rw 只能配 always（临时挂载永远只读）：
# "/var/lib/chuan/share" = { mode = "rw" }

# ⚠ rw 有两道门：`mode = "rw"` 只决定 bwrap 用 `--bind`；**能不能真写由服务单元决定**。
# `ProtectSystem=strict` 下整棵树是只读的，而 `--bind` 只继承源的 `MS_RDONLY`
# （user namespace 里 `mount -o remount,rw` 会 EPERM；2026-10-29 / 2026-11-16 两次实测）。
# 出厂 unit 已把通用挂载点**一次性**放开：`/mnt` `/media` `/srv` `/run/media`——
# 所以 NAS、U 盘、/srv 下的数据，加可写目录**只改这张表**，不用动 unit。
# 数据在别处（例如 /home 下）时才需要再加一行 `ReadWritePaths=-/那条路径`。
# 写错的表现是"配置对、写不进去"：启动日志 warn「授权标了 rw，但它所在的挂载在
# 本进程里是只读」、`capability list` 在该条后跟 ⚠、`host` 命令失败时输出末尾贴「权限提示」。

# 提权授权（argv 前缀，无 shell）。被 /etc/sudoers 取代的是这张表，不是脚本。
# 提权授权：argv 前缀（不带 shell）。换发行版只改这里，不改代码。
[[host_elevated.grant]]
argv     = ["/usr/bin/apt-get", "install"]
approval = "once"
snapshot_argv = ["/usr/bin/dpkg", "--get-selections"]   # 变更前存清单（旧写法 snapshot="dpkg" 等价）
note     = "装系统包，替代 pip 编译"

# Gentoo 的写法（示意）：预览免问，真装逐条问
# [[host_elevated.grant]]
# argv     = ["/usr/bin/emerge", "--pretend"]
# approval = "always"
# [[host_elevated.grant]]
# argv     = ["/usr/bin/emerge"]
# approval = "once"
# snapshot_argv = ["/usr/bin/qlist", "-I"]

[host.conversation]
ttl_s = 1800        # 审批卡勾「本对话有效」时的上限
[host.ephemeral]
max = 8             # 单次调用最多带几条临时挂载（只读）
```

**强制遮蔽（写死在代码里，配置改不动）**：

| 路径 | 为什么 |
|---|---|
| `/etc/chuan/secrets` | token 就是 chuan 自己读的（`0440 root:chuan`），不遮等于白做 D18 |
| `/etc/chuan/services.d` | 里面写着 `token_file` 的宿主路径 |
| `<config>/*/.backup/` | 自改前的历史版本（保留 5 份），回滚用；不要手工清理正在用的那份 |
| `<config>/*/.trash/` | 被删除的配置（软删除），确认不需要再清理 |
| `/etc/chuan/commands.d` | 命令条目表就是授权面：能写一条等于能造一条免审批动作（D31） |
| `/etc/chuan/chuan.toml` | 完整策略与身份绑定（`[identity]`） |

`roles/`、`playbooks/` 保留可见（agent 自己要读）。`$CREDENTIALS_DIRECTORY` 永不可见（D15）。

实现方式：**目录**用空 tmpfs + 重挂只读；**文件**（`chuan.toml` 这种）绑一个 0 字节普通文件。
不要用 `/dev/null`——设备节点在 user namespace 里 `cat` 会 `EACCES`（能 `ls` 到、读不出来，
2026-10-29 实测）。

**三条防逃逸**（代码里，配置改不动）：

- `..`、相对路径、NUL 一律拒绝；`//`、`.` 会被规整掉；
- **授权根不得经过符号链接**（加载时 + 每次建挂载集时各查一次）：`timers -> /` 这种会让
  `--bind` 跟着软链把根挂进来。目录**内部**的软链是正常的（`/usr/bin/sh -> bash`），
  因为遮蔽按路径生效，指向遮蔽路径的软链进去只能看到空的 tmpfs；
- `/` 不能授权；`secrets` / `services.d` / `chuan.toml` / `/run/credentials` 及其子路径不能授权。
  硬链接理论上可绕过路径遮蔽，但 `chuan.toml` 属主是 root（`0640 root:chuan`），
  在 `fs.protected_hardlinks=1`（发行版默认）下 chuan 无法硬链，实际不构成通道。

**三条规则**（细节见 `INTERFACES.md §6.4`）：

1. **临时挂载只读**：调用参数里带的 `grant[]` 永远 `ro`、≤ 8 条、不落盘；要 `rw` 必须写表
   （`rw` 只能配 `always`，因为临时挂载永远是只读）。**路径必须已存在**——点名一个不存在的
   路径只会白弹一次审批卡、然后 `cat` 报 "No such file"，人会误以为是权限问题。
2. **免问靠工具自校验**：`host` 在没有 `grant[]`、且授权表未坏时声明"这条不用问"；
   `hostd` 的 `always` 只对完全相同的 argv 前缀生效。策略域设成 `deny` 时一律不生效。
3. **自毁防护**：`chuan.service` 的 `restart` 排队到本轮结束后执行；`stop`/`disable` 直接拒绝。

**审计**：`<state>/host-access.jsonl`，**L1 与 L2 写同一个文件**，一个 `jq` 就能看全：

| 字段 | 来源 | 说明 |
|---|---|---|
| `at` / `ms` | 两者 | 毫秒时间戳 / 耗时 |
| `via` | 仅 L1 | 固定 `host`（L2 的行没有这个字段） |
| `argv` | 两者 | 实际执行的命令（数组，不是拼好的字符串） |
| `grants` | 仅 L1 | 本次挂载集 `路径:ro|rw` |
| `ephemeral` | 仅 L1 | 是否用了临时挂载（= 那次弹过卡） |
| `grant_index` | 仅 L2 | 命中的第几条提权授权 |
| `code` / `error` | 两者 | 退出码 / 被拒原因（含 `NotGranted`） |

权限 `0600`（命令里可能带敏感参数），超过 8MB 滚一份 `.1`。

**部署前置**（P-B / P-C 上线时由 `install.sh` 落实）：

- `SupplementaryGroups=lp systemd-journal`——否则 `journalctl -u` 读不到别人的日志；
- `loginctl enable-linger chuan`——`systemctl --user` 与 `systemd-run --user` 的前提（`§3` 已有此条）；
- `/run/chuan/host.sock`：`0660 root:chuan`，`chuan hostd` 负责创建（目录 0755 让 chuan 穿得进来，
  真正的闸是 socket 权限 + `SO_PEERCRED`）；socket 存在但 hostd 没跑 → **拒绝**，不是降级；
- **只有 `User=chuan` 的 unit 才能声明 `StateDirectory=chuan`，且必须写 `StateDirectoryMode=0750`**
  （`chuan.service` 与 `chuan-backup.service` 都满足；漏写 mode 会被默认的 0755 放宽）；
- **`chuan-hostd.service` 不能写 `StateDirectory=chuan`**：systemd 会把该目录 chown 给
  本 unit 的 `User=`（= root），`/var/lib/chuan` 变成 `root:root 0750`，chuan 失去 `x` 位
  → 沙盒与宿主 lane 绑 `/ws` 时 `bwrap: Can't chdir to /ws: Permission denied`
  （2026-10-30 板上真实事故）。hostd 以 root 写审计即可，不需要拥有该目录；
- `chuan-hostd.service`：`User=root`，**有 `[Install] WantedBy=multi-user.target`**
  （没有它 `systemctl enable` 会失败、开机不自启——`--now` 只是当场起一次）；
  是否开提权通道由 `install.sh` 是否 enable 决定；不需要就
  `systemctl disable --now chuan-hostd`（不影响聊天，只影响 `elevated`）；
- **`/run/user` 只读就够**：`systemctl --user` 只需要**连** `/run/user/<uid>/systemd/private`
  （socket `srw-rw-rw-`，只读挂载也能连），unit 文件写在 `/var/lib/chuan/.config`（`StateDirectory` 已放开）。
  **不要**在 unit 里写 `ReadWritePaths=/run/user/%U`——system 单元里 `%U` 恒为 `0`
  （指"运行 service manager 的用户"），会变成 `/run/user/0`，启动直接 `226/NAMESPACE`；
  真要可写就写死实际 uid。bwrap 的 `--bind` 也不清除继承的 `MS_RDONLY`（实测），
  所以"挂成 rw"本身在只读父挂载下不成立。
- **`%U` 按服务账号展开**：`hostd` 以 root 运行也读同一份 TOML，若用"读的人"的 uid 会展开成
  `/run/user/0`，命中强制遮蔽 → **整张表**判解析失败（连 `host_elevated` 一起废）；
  现在 `hostd` 用 `--allow-uid` 展开；
- **两段独立失效**：`[host.path]` 与 `[[host_elevated.grant]]` 分别解析、分别作废——
  路径段写坏只废 `host`，提权段写坏只废 `elevated`，不再"一处错、整表死"。
  语法层面的 TOML 错误仍然是整份不可用（那种情况没法判断哪段是好的）；
- 热加载：授权表按 mtime 读，改完**不用** `systemctl restart chuan`——重启会打断 agent 正在跑的那一轮。
  每次（重新）加载都会写一行 `INFO ... host 授权表已加载/重新加载 path=… paths=N elevated=M`；
  解析失败写 `WARN ... 加载失败（全部拒绝）`。排查"改了没生效"先看这一行，再用
  `capability(list)` 看它读的是哪个文件、mtime、条目数（`list` 第一行就是来源）。

**看得见**：`/status` 打印生效授权条数，以及其中 `always` 的清单（最多 5 条 + 总数）。
"什么时候放开的"不该靠翻文件才能回答。

**排查记录（2026-10-29，结论已修正）**：

- 现象：只挂 `/run/dbus` 时，沙盒里 `systemctl` 报
  `System has not been booted with systemd as init system (PID 1)` + `Host is down`，
  而宿主上正常、socket 是 `srw-rw-rw-`、沙盒内 `id -u` 仍是 996。
- 原因：`systemctl` 连 bus **之前**先做 `sd_booted()`，实现是 `access("/run/systemd/system/")`。
  该目录没挂 → 直接返回 `-EHOSTDOWN`。**不是 D-Bus 的问题**。
- 处置：授权表加 `/run/systemd/system`（ro，unit 符号链接目录，不是控制通道）。
  自此 `host` lane 里 `systemctl status/show` 可用；`sys(units)` 仍走 daemon 直连
  （少一层挂载、少一次审批，且不需要 agent 在场）。
- `systemctl --user` 一直可用（走 `/run/user/<uid>` 的控制 socket，与系统总线无关）。

## 2. 密钥

### 2.1 三种方式的安全性排序

| 方式 | 静态保护 | 运行时暴露面 | 结论 |
|---|---|---|---|
| `LoadCredentialEncrypted=` | **加密**（主机/TPM 密钥） | 仅凭据目录，服务停止即销毁 | **最推荐** |
| `LoadCredential=` | 文件 root-only，服务用户不可读 | 凭据目录 fd 路径，不进 environ | 推荐 |
| `0440 root:<svc>` + 应用读取（daemon 自己读） | 组可读 | 同用户进程可读——**所以沙盒里这个目录必须遮蔽**（D18） | 仅用于服务 token |
| `EnvironmentFile=` / `Environment=` | 依赖文件权限 | **`/proc/<pid>/environ` 同用户可读、子进程继承** | **不推荐** |

关键点：**同 uid 下权限位挡不住读取**（daemon 与沙盒都是服务用户），所以凭据目录在沙盒里是空的只读 tmpfs，而不是靠 chmod。**环境变量不是"放进文件就安全了"**。`EnvironmentFile` 只是让 systemd 把内容读进进程环境，任何同用户进程都能从 `/proc/<pid>/environ` 拿到，且会被子进程继承（沙盒里我们 `--clearenv` 清掉，但宿主侧执行不会）。

### 2.2 推荐写法

```bash
# 一次性：把明文文件加密成凭据（绑定本机）
systemd-creds encrypt --name=telegram_token /etc/chuan/secrets/telegram_token /etc/chuan/secrets/telegram_token.cred
systemd-creds encrypt --name=zai_key        /etc/chuan/secrets/zai_key        /etc/chuan/secrets/zai_key.cred
chmod 600 /etc/chuan/secrets/*.cred
```

```ini
[Service]
LoadCredentialEncrypted=telegram_token:/etc/chuan/secrets/telegram_token.cred
LoadCredentialEncrypted=zai_key:/etc/chuan/secrets/zai_key.cred
# %d = 凭据目录，仅本服务可读，服务停止即销毁
Environment=CHUAN_TELEGRAM_TOKEN_FILE=%d/telegram_token
Environment=CHUAN_KEY_FILE=%d/zai_key
```

没有 TPM 的机器也可以用 `LoadCredential=`（明文文件放 `/etc/chuan/secrets`，root `0400`，服务用户不可读）。

### 2.3 轮换

替换 `.cred` → `systemctl restart chuan`；无需重新编译。Telegram token 泄露时先在 BotFather `/revoke`，再更新凭据。

### 2.4 与应用的关系

应用只在启动时读一次并常驻内存；不会写回、不会进日志、不会进沙盒（`--clearenv`）。`chuan backup` 子命令不需要任何密钥。

### 2.5 第三方 OAuth（设计，D45）

- 授权码与 refresh token 由独立 helper 持有：`/var/lib/chuan-oauth/<provider>-<account>/`
  （`tokens.json` 0600，只有 helper 可读）。内核**不经手**这些机密。
- 内核只读 helper 产出的 `access_token`（0640 `helper:chuan`），在 `[[service]] token_file` 里指向它；
  `http` 服务每次请求重读，刷新对内核透明。
- 刷新：helper 每 10 分钟检查，剩余有效期 <10 分钟就刷新；`invalid_grant` 标记 `expired`，
  停止重试，等下一次交互提示重新授权。
- 回调：优先 Cloudflare Worker 中继 + helper 主动轮询（PKCE，中继只见 `code`）；
  无公网时 `chuan auth finish` 从 stdin 粘贴，**不要粘进聊天**。
- `chuan backup` **不包含**该目录；恢复后需要重新授权。
- 提供方限制（测试态 7 天、长期不用、改密撤销、令牌上限）见 `EXTENSIONS.md §2.9` 与附录 A。

**实现状态（0.4.0-rc.3）**：目录是 `<state>/oauth/<provider>/`（不是上面的
`/var/lib/chuan-oauth/<provider>-<account>/`）；provider 清单在
`<config>/oauth/providers.d/<id>.toml`（D48：配置进 `/etc/chuan`，状态进 `/var/lib/chuan`）。
`chuan oauth-mcp serve` 每 60 秒检查一次，剩余有效期不足 10 分钟就用 refresh token 换新
（失败记 journald，同一 provider 至少隔 15 分钟再试），**不需要人催**。
接入流程由 agent 走 `oauth_manifest` → `auth_begin` → `service add` 完成，全程不需要
SSH 或重启（`playbook(topic="oauth-provider")`）。

## 3. systemd 单元

```ini
[Unit]
Description=chuan home assistant
After=network-online.target
Wants=network-online.target
# StartLimit* 必须在 [Unit] 段，写在 [Service] 不生效（systemd >= 229）
StartLimitIntervalSec=600
StartLimitBurst=5

[Service]
Type=simple
User=chuan
Group=chuan
SupplementaryGroups=lp            # CUPS 打印；P4.6-B 起追加 systemd-journal
ExecStart=/usr/local/bin/chuan --config /etc/chuan/chuan.toml
Restart=always
RestartSec=2
LoadCredential=telegram_token:/etc/chuan/secrets/telegram_token
LoadCredential=llm_api_key:/etc/chuan/secrets/llm_api_key
StateDirectory=chuan
StateDirectoryMode=0750
Environment=MALLOC_ARENA_MAX=2
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths=/var/lib/chuan
# 通用可写挂载点一次性放开：之后加可写目录只改 [host.path]，不用再动 unit
ReadWritePaths=-/mnt -/media -/srv -/run/media
# P4.6-B 起加：ReadWritePaths=/run/user/%U（见「宿主执行与授权」）
# 崩溃循环熔断：5 分钟内 5 次 → failed（由 OnFailure 告警）
OnFailure=chuan-alert@%n.service
MemoryMax=1G

[Install]
WantedBy=multi-user.target
```

### 加固项与 bwrap 的冲突（板上真实事故）

**不要**给这个 unit 加 `ProtectKernelTunables=yes`、`ProtectKernelLogs=yes`、`ProtectHostname=yes`。

它们会让 systemd 先动服务的 `/proc`（或 UTS namespace），之后 bwrap 在自己的 mount namespace 里挂全新 procfs 被内核拒绝：

```
bwrap: Can't mount proc on /proc: Operation not permitted
```

阴险之处在于 **daemon 照常启动、日志一切正常**，只有第一次 `exec` 才暴露——而且沙盒与联网 lane 会同时失效（两者都走 bwrap）。实测在 x86_64 + systemd 253 上可复现，与架构无关。

用这些替代（收益接近，且与 bwrap 兼容）：

```ini
ProtectSystem=strict
ProtectHome=read-only
ProtectKernelModules=yes
ProtectClock=yes
ProtectControlGroups=yes
```

`scripts/check-sandbox-unit.sh` 会从 unit 里抽出全部加固项，用 `systemd-run` 真跑一次 bwrap 验证——CI 里跑，别只靠 review。
带上配置文件时它还会对每条 `rw` 路径**真写一次**（`bash scripts/check-sandbox-unit.sh /etc/chuan/chuan.toml`），
专抓"`ProtectSystem=strict` 没放开、bwrap 只能继承 ro"这类只在写入时暴露的问题。

资源限制走 `systemd-run --user --scope -p MemoryMax=`（已验证 `rc=137`）。系统服务内调用它需要 **user manager 在跑**：`loginctl enable-linger chuan`。若不可用，降级为 `prlimit`（对 Python 不可靠，需在 `/status` 标记）。

`Delegate=yes` 只在需要自建子 cgroup 时使用，当前不用。

---

## 4. 单实例

`/var/lib/chuan/chuan.lock`（`flock` 独占，非阻塞）。拿不到锁直接退出并记录。

理由：单写者 SQLite + 调度器要求绝对单实例；`flush` 时若不慎启动第二个进程，会出现双写与重复推送。

---

## 5. 启动顺序

```
1. 读配置 → 校验（含 store/retriever 组合合法性）
2. 单实例锁
3. store.migrate（失败则拒绝启动）
4. 孤儿回收（扫描 CHUAN_TURN= 标记的残留进程）
5. 打开 channel（长轮询开始）
6. 启动调度器（扫描到期任务）
7. 就绪日志 + 自检报告
```

任一阶段失败 → 非零退出，让 systemd 决定重启；**不要带病运行**。

---

## 6. 时间与时区

| 用途 | 规则 |
|---|---|
| 存储 | 一律 **UTC epoch 毫秒** |
| 展示 | 按 `app.timezone`（IANA，如 `Asia/Shanghai`） |
| 自然语言时间 | 由模型解析 + 显式时区注入 prompt，**不自己写解析器** |
| 租约 | 存储用**墙钟 UTC ms**（要跨重启）；进程内另持单调钟计算已过时长 |
| 提醒 | 存 `due_at_utc`；到点判定用 `now >= due_at`，重启即补 |
| 墙钟跳变 | 若 `now` 比上次记录小 > 5 分钟：记 **Log**（不进 Journal）；把现有租约按回跳量延长，避免被误判过期；不重发已发提醒 |

**RTC 注意**：SBC 可能无电池，开机时间可能是 1970。启动时若 `now < 2024-01-01`，等待 NTP 同步（最多 30s）或标记 `clock_untrusted`，在此期间不发定时消息。

---

## 7. 重试与退避

| 场景 | 次数 | 退避 | 计入预算 |
|---|---|---|---|
| LLM 5xx / 超时 | 3 | 1s → 2s → 4s，±20% jitter | ✅（每次成功或失败都记 usage/attempt） |
| LLM 流中断（已收到部分） | 1 | 立即重发整轮，丢弃半截文本 | ✅ |
| TG 429 | — | 按 `retry_after` 全局等待，不做次数上限 | 否 |
| OAuth access token | — | helper 每 60s 检查，剩余 <10 分钟自动刷新 | 否 |
| TG / 微信 5xx（502/503/504） | 3（单次投递内） | 1s 起，单次封顶 2s | 否 |
| 终稿投递 | 8 | 按窗口退避，总预算 90s | 否 |
| 普通提示（命令回复/错误说明） | 3 | 单次封顶 10s，总预算 20s | 否 |
| 工具超时 | 0 | 不重试（由模型决定重新调用） | 否 |
| 任务租约丢失 | 由调度器 | 按 `miss_policy`（补跑/跳过） | ✅ |

**流中断的判定**：收到 `finish_reason` 之前连接关闭 = 中断；已收到 = 正常结束。半截文本永不落库。

### 7.0 通道不可用时的失败提示

通道挂掉时，"失败提示"和正文走同一条发送路径，所以提示本身也会失败。2026-11-26 的 502
事故就是这样：发送失败把整轮 run 打死，本该解释失败的那句话也没发出去，用户只能翻日志才发现。

现在的约定（D47）：

- **界面投递不决定 run 成败**：进度发送/编辑失败只跳过这一拍，run 继续；
- 终稿重试用尽后，写一条 `kind = "notice"` 的 doc 留底（**只存提示，不存正文**），
  每会话最多一条；
- 补发时机：下一条入站到达前、进程启动时、每 2 分钟一拍；
- 超过 24h 或重试 20 次仍发不出去就丢弃，只留日志（太旧的提示比没有更让人困惑）。

排查：`sqlite3 chuan.db "select id,payload from docs where kind='notice'"`；
日志关键字 `失败提示已补发` / `失败提示补发失败`。

### 7.1 Token 计数

- **真实计费以 provider 返回的 `usage` 为准**（`usage.recorded` 事件的唯一来源）。
- 压缩阈值需要**估算**：起步用 `字节数 / 3.5`（中英混排）并留 15% 余量；不引入 tiktoken（riscv64 上依赖与性能未知）。
- 估算误差通过"压缩阈值取保守值（如 context 的 70%）"吸收，不追求精确。

---

## 8. 备份与恢复

| 项 | 做法 |
|---|---|
| 每日备份 | `VACUUM INTO /var/lib/chuan/backup-YYYYMMDD.db`，保留 7 份 |
| 迁移前 | 备份到 `backup-pre-migrate-<version>.db`，失败则拒绝启动 |
| 恢复 | 停服务 → 用备份覆盖 → 启动（会跑迁移，因为备份可能是旧版本） |
| 恢复演练 | 每季度一次：在 `/tmp` 起一个实例指向备份，验证能读到最近 10 条会话 |

**不支持二进制回滚**：旧版代码读不了新 schema。所以升级前必须确认备份可读。

每日备份由 timer 触发：

保留策略走环境变量（SBC 上磁盘比天数更紧，两者同时约束）：

| 变量 | 默认 | 含义 |
|---|---|---|
| `CHUAN_BACKUP_DIR` | `/var/lib/chuan/backups` | 备份目录 |
| `CHUAN_BACKUP_KEEP_DAYS` | 7 | 超过天数删除（但至少保留 `KEEP_MIN` 份） |
| `CHUAN_BACKUP_KEEP_MIN` | 2 | 最近 N 份永不删 |
| `CHUAN_BACKUP_MAX_MB` | 256 | 总量上限，超出从最旧删起 |

```ini
# chuan-backup.service
[Service]
Type=oneshot
ExecStart=/usr/local/bin/chuan backup
Environment=CHUAN_BACKUP_DIR=/var/lib/chuan/backups
Environment=CHUAN_BACKUP_KEEP_DAYS=7
Environment=CHUAN_BACKUP_KEEP_MIN=2
Environment=CHUAN_BACKUP_MAX_MB=256

# chuan-backup.timer
[Timer]
OnCalendar=*-*-* 03:30:00
Persistent=true
[Install]
WantedBy=timers.target
```

`chuan backup` **可在守护进程运行时执行**（VACUUM INTO 读快照，不抢单实例锁）。
迁移前另有一次自动备份：`<db>.pre-migrate-v<旧版本>.db`。

---

## 9. 磁盘与寿命

| 项 | 设置 |
|---|---|
| WAL | `journal_size_limit=32MB`，每 5 分钟 `wal_checkpoint(TRUNCATE)` |
| SQLite 缓存 | `cache_size=-8000`（8MB） |
| 备份 | 保留 7 份，超出删除最旧 |
| workspace | TTL 24h，启动与每小时各清理一次 |
| artifacts | 按 sha256 去重；90 天未引用则删除（journal 保留 tombstone） |
| 告警 | 磁盘使用 > 85% 发 TG 告警 |

---

## 10. 日志字段

所有日志（journald）至少包含：

```
ts, level, component, event,
conv_id, turn_id (opt), run_id, call_id (opt),
lane (io|compile|external|agent),
outcome (ok|error|timeout|cancelled),
latency_ms, tokens_in, tokens_out, cost_est
```

- **不记录**消息正文、工具参数、密钥；需要正文时记 `sha256` 与长度。
- 保留期由 journald `SystemMaxUse=200M` 控制。
- Trace 与 Log 的分工：Trace 存执行结构（可回放），Log 存运维事件。

---

## 11. 降级模式

| 触发 | 行为 |
|---|---|
| 沙盒自检失败 | 拒绝执行 `exec`，只保留只读工具；TG 告知主人 |
| LLM 连续失败 N 次 | 进入只读（不调模型），保留定时提醒 |
| 磁盘 > 95% | 停止备份、停止 media 下载，只保留文本 |
| 时钟不可信 | 暂停定时消息，等待同步 |

降级必须**可见**（`/status` 与启动日志），不允许静默。

---

## 12. 成本与配额观测（P4）

命令（P4 落地）：

| 命令 | 输出 | 状态 |
|---|---|---|
| `/prompt` | 打印实际生效的 system 指令（核心段 + 追加段，3000 字/条） | ✅ |
| `/usage` | 今日 / 最近 3 天 / 最近 7 天 / 本月 token 与**缓存命中率**、请求次数与平均输入、额度、子 agent 拆分、按模型分行（金额待 `[pricing]`） | ✅ |
| `/agents` | 运行中的子 agent（任务首行、已耗时、当前轮次/工具）；`cancel <id>`、`show <id>` 看子会话最近正文与工具轨迹 | ✅ |
| `/tasks` | 后台任务（pending / running / done / interrupted）；`/tasks cancel <id>`；`/tasks retry <id>`（带上次进展重排） | ✅ |
| `/cancel` | 前台 run + 本会话的 pending/running 后台任务一起停，回报数量 | ✅ |

模型侧有同名能力的工具（`tier=1`）：`delegate`（派活）、`role`（注册角色）、`task`（查/停后台任务），
主人不需要记这些参数——用自然语言即可。

口径：

- `prompt_tokens` 含 system 指令与工具 schema，所以**一切按整请求算**，不按消息正文算。
- 子 agent 的 token 同时计入自己的会话明细与**父 run 汇总**（D20）；日/月额度是全局的。
- 金额**尚未实现**：`[pricing]` 只有配置位，`cost_est` 恒 0，`/usage` 会显示"金额未配 [pricing]"。
  落地时由内核按 model 查表计算，查不到记 0 并打 warning。

实测基线（2026-10-28，开发机账本 39 run / 93 turn / 88 次模型请求，`glm-5.3-flash`）：

| 指标 | 值 |
|---|---|
| 单请求 prompt | 中位 **3.7k**，p80 6.5k，最大 9.5k |
| 每个 run | 均 **9.4k prompt + 0.6k completion**，峰值 33.9k |
| 每 run 轮数 | ≈ 2.4 |

由此得两条运维口径：

1. **一次委托 ≈ 一次普通 run 的 token**。委托常态下更贵（子 agent 要重付前缀，+10~30%），
   只有"读大材料"或"父历史接近 `context_budget_tokens`"时才省——不要用"省 token"解释多 agent。
2. 派发次数就是放大倍数。`max_per_run` 与 `[budget]` 是硬闸门，调大前先看 `/usage` 的日曲线。

告警：单 run 子 agent token > 3× 均值 → 一条 warning；日额度用掉 80% → TG 提示；用尽 → 拒绝新委托。

后台任务与前台的关系（别误解"并行"）：

- 后台任务**只在**"没有 run 在跑 + 前台静默 `background_idle_s`"时才启动，不会抢答你的消息。
- 启动后它与前台**共用 `external` 车道（默认 1）**：你新发消息会立刻开跑自己的 run，
  但发往模型的那一步要等子 agent **当前这一轮**请求返回（通常几秒到十几秒）。
- 完成结果除了推一条消息给你，还会写一条 `msg.synthetic(agent_task_done)` 进父会话账本——
  这样你下一句问"刚才那个任务怎样了"，模型是知道的。
- 进度查询目前只有 `/tasks`（命令）；模型没有对应工具，别指望它自己说"进行到 40%"。

> 用包月/Coding Plan 时把 `[budget]` 全留 0：只记录、不拦截，`/usage` 仍然按天/按月统计，
> 需要时再填额度即可（无需重启之外的额外操作）。
