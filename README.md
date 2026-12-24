<p align="center">
  <img src="docs/logo.png" alt="chuan logo" width="260">
</p>

# chuan（川）· 家庭智能管家 Harness

跑在单板机（RISC-V SBC / riscv64 / 8GB）上的个人助理。Telegram 交互，能执行命令、读写工作区、定时提醒，并支持把调试成功的脚本沉淀为技能。

- **设计文档**：`docs/README.md`（架构 / 契约 / 决策 / 路线）
- **许可证**：MIT
- **运维手册**：`docs/OPS.md`（配置 / 密钥 / systemd / 备份 / 降级）
- **实测基线**：`docs/PLATFORM.md`

---

## 0. 安装（release）

```bash
# 安装最新正式版
curl -fsSL https://github.com/babydragon/chuan/releases/latest/download/install.sh | sudo bash

# 固定版本（预发布、回滚、或 latest 不可用时）：脚本与包都从同一个 tag 取
V=v0.1.0
curl -fsSL "https://github.com/babydragon/chuan/releases/download/$V/install.sh" \
  | sudo CHUAN_VERSION="$V" bash
```

> `/releases/latest/` 只指向**正式版**；预发布（`v0.1.0-rc.NN`）不会成为 latest，必须显式给版本。

或手动下载 `chuan-<tag>-<arch>-linux-gnu.tar.gz` 解开后 `sudo ./install.sh`。
脚本只装文件、**不自动启动**；放密钥与启用步骤会打印在末尾。

安装脚本是**幂等**的：重跑一次就会建好缺的目录、校正已有目录与凭据文件的权限
（`/etc/chuan` 0750、`services.d` 0770、`LoadCredential` 凭据 0400 root、服务 token 0440 root:chuan）。
升级或"权限被我改乱了"时，直接重跑它即可，不会覆盖 `chuan.toml`。

**下载需要代理时**（GitHub 慢或被墙）：外层 `curl` 取脚本、内层 `curl` 下 tar 包是两次独立请求，都要给代理：

```bash
P=http://127.0.0.1:7890
curl -fsSL -x "$P" https://github.com/babydragon/chuan/releases/latest/download/install.sh \
  | sudo https_proxy="$P" bash
```

- 外层 `-x "$P"`：取 install.sh 本身；
- `sudo https_proxy=...`：sudo 会清空环境变量，所以要**显式写在 sudo 后面**，最终由内层 `curl` 继承；
- 也可以先下 tar 包再本地装：`curl -x "$P" -LO <tar.gz> && tar xzf <tar.gz> && sudo ./install.sh --proxy "$P"`；
- `install.sh` 认 `--proxy URL` / `CHUAN_PROXY` / `https_proxy` / `http_proxy`，任一个即可；`CHUAN_BASE_URL` 可换镜像源。

> 运行阶段（Telegram、web_fetch、沙盒脚本、装包）用配置里的 `[proxy] url`，**不需要**在 systemd unit 里加 `Environment=`，见 [代理（proxy）](#代理proxy)。

从源码构建：

```bash
cargo zigbuild --release --target riscv64gc-unknown-linux-gnu   # 需要 zig
sudo deploy/install.sh
```

### 版本与发布

| 你想做的 | 做法 | 结果 |
|---|---|---|
| 试一下、不发布 | push 到分支 / 开 PR / 手动 Run workflow | 只有 Actions artifact（14 天），**不产生 Release** |
| 预发布（RC、beta、调试版） | 打 tag `v0.2.0-rc.1` | Release 标记为 **pre-release**；**不会**成为 `latest` |
| 正式发布 | 打 tag `v0.1.0` | Release 成为 `latest`，`/releases/latest/download/` 指向它 |

装预发布版要显式指定版本：

```bash
curl -fsSL https://github.com/babydragon/chuan/releases/download/v0.2.0-rc.1/install.sh \
  | sudo CHUAN_VERSION=v0.2.0-rc.1 bash
```

> 环境变量要放在 `sudo` 后面（`sudo VAR=x bash`），写在 `curl` 前面是无效的。
> 二进制按 glibc 2.28 基线构建，目标系统 ≥ 2.28 即可。

---

## 1. 它能做什么

| 能力 | 说明 |
|---|---|
| 对话 | 流式输出，同一条消息里原地更新，不是"处理中…" |
| 工具 | `exec`（bwrap 沙盒）· `read` `write`（仅工作区）· `remember` `memory_list` · `remind` `reminders` · `web_fetch` · `send_file` · `keep` `files` · `playbook` · `install_deps` · `run_skill` `publish_skill` · `http` `mcp` `service` · `ssh`（远端执行/上传/下载）· `delegate` `role` `task`（编排） |
| 过程可见 | 状态行显示 `第 N 轮 · 思考/执行`，工具轨迹带参数与耗时 |
| 分工 | `delegate` 派子 agent（独立上下文、只回传结论、不能再派）；可按角色（`coder`/`tutor`…）派；
  长活走后台任务，重启只通知不重跑；接手时带上次结论，不必从零开始。配置与日常话术见 [`docs/ROLES.md`](docs/ROLES.md) |
| 安全 | 沙盒无网络、`/home` 与宿主 `/tmp` 不可见、`/tmp` 限 256MB、超时 killpg（服务级 `MemoryMax=1G` 兜底） |
| 指令 | `/new` `/cancel` `/status` `/usage` `/prompt` `/agents` `/tasks` `/facts` `/curate` `/reminders` `/forget` `/approve` `/deny` `/help` |
| 通道 | Telegram 与**微信（ClawBot/iLink）**可同时开；一人可绑多个账号，也可多人。白名单只认 `[identity]`，未绑定会收到「未授权」 |

家庭成员默认只能会话级使用；宿主/提权执行需要主人显式授权并逐条审批（见 `docs/DECISIONS.md` D15）。

---

## 2. 快速开始

### 2.1 构建

```bash
# 本机调试
cargo build --release

# 交叉编译到目标板（需要 cargo-zigbuild + zig）
cargo zigbuild --release --target riscv64gc-unknown-linux-gnu --bin chuan
```

### 2.2 准备密钥

密钥只放在文件里，**不要**写进配置或聊天：

```bash
mkdir -p ~/.config/chuan/secrets && chmod 700 ~/.config/chuan/secrets
printf '%s' '<telegram-bot-token>' > ~/.config/chuan/secrets/telegram_token
printf '%s' '<llm-api-key>'       > ~/.config/chuan/secrets/zai_key
chmod 600 ~/.config/chuan/secrets/*_key ~/.config/chuan/secrets/telegram_token
```

生产环境建议改用 systemd `LoadCredential`（见 §5）。

### 2.3 配置

`~/.config/chuan/chuan.toml`（完整示例见 `deploy/chuan.toml.example`）：

```toml
# 谁能用：白名单唯一来源。一人可以绑多个账号，也可以写多个人。
[[identity.user]]
id = "owner"
name = "主人"
channels = ["telegram:123456789"]     # 以后加 "weixin:o9cq...@im.wechat" 就是同一个人的第二个入口

# 开哪些通道（可以同时开；第一个是默认通道）
[channels]
enabled = ["telegram"]

[telegram]
token_file = "~/.config/chuan/secrets/telegram_token"

[engine]
provider = "zai"                     # echo | zai | opencode-go
model    = "glm-5.3-flash"
api_key_file = "~/.config/chuan/secrets/zai_key"

[storage]
db = "~/.local/share/chuan/chuan.db"
```

**优先级**：CLI > 环境变量 > TOML > 内置默认。

> `[identity]` **不能为空**：没有绑定就没人能用，启动会直接报错。
> 通道级的 `allowed_users` 与 `default_user` 已移除（见 D26），写了会报错/告警。

### 2.3.1 让 agent 处理本地文件

沙盒里只有两个路径：`/ws`（工作区，可写）和 `/inbox`（只读）。

```bash
cp ~/some.pdf ~/.local/share/chuan/inbox/   # 投递给 agent
```

宿主 `/tmp`、`/home` **不会**挂进沙盒——这是刻意的隐私边界。数量多时建议用 `cp` 而不是挂载。

沙盒里的 `/tmp` 是 tmpfs：**限 256MB**，且**每次调用都是全新容器**——上一个 `exec` 写的 `/tmp/x`，
下一个 `exec` 里不存在；要留下来就写 `/ws`（宿主磁盘，跨调用保留）。

### 2.4 运行

```bash
chuan --config ~/.config/chuan/chuan.toml
```

首次启动会：迁移数据库 → 恢复上次未完成的调用 → 注册指令 → 开始长轮询。

### 2.5 对话

给 bot 发任意消息。常用指令：

| 指令 | 作用 |
|---|---|
| `/new` | 开启新会话（保留长期记忆） |
| `/cancel` | 停掉前台任务 + 本会话的后台任务 |
| `/status` | 空闲/运行中、会话 epoch、车道占用 |
| `/usage` | 今日/本月用量（含子 agent 拆分与额度） |
| `/prompt` | 实际生效的 system 指令 |
| `/agents` | 运行中的子 agent；`cancel <id>`、`show <id>` |
| `/tasks` | 后台任务；`cancel <id>`、`retry <id>` |
| `/help` | 指令列表 |
| `/reminders` | 查看/取消定时任务 |
| `/facts` | 查看长期记忆（标注家庭 / 个人） |
| `/curate` | 整理长期记忆：合并重复、把适合共享的放进家庭记忆 |
| `/forget <id>` | 删除一条记忆 |
| `/approve <id>` | 无按钮通道时确认审批 |
| `/deny <id>` | 无按钮通道时拒绝审批 |

### 2.6 部署为 systemd 服务

```bash
cargo build --release
sudo ./deploy/install.sh --no-enable     # 装二进制/目录/单元，不启动
# 放密钥（root 只读）+ 改 /etc/chuan/chuan.toml
sudo systemctl enable --now chuan
sudo systemctl enable --now chuan-backup.timer
```

单元要点：`Restart=always`、`StartLimitBurst=5`、`ProtectSystem=strict`、`ProtectHome=read-only`、`ReadWritePaths=/var/lib/chuan`、`MemoryMax=1G`、`LoadCredential` 注入密钥（不进 environ）。

---

## 2.7 技能（Skill）

一个技能就是一个目录：

```
skills/<name>/
├── skill.json     # 机器清单（注入上下文）
├── run.py         # 入口脚本
└── SKILL.md       # 给人看的说明（不进上下文）
```

`skill.json`：

```json
{
  "name": "echo",
  "description": "把输入文本原样回显",
  "params": {"type":"object","properties":{"text":{"type":"string"}},"required":["text"]},
  "entry": "run.py",
  "interpreter": "python3",
  "timeout_ms": 10000,
  "network": false,
  "examples": [
    { "args": { "text": "hi" }, "expect_contains": "hi" }
  ]
}
```

`examples` 是验收样例：`publish_skill` 会逐条在沙盒里跑，全部通过才允许安装。

模型通过 `run_skill(name, args)` 调用；脚本从 **stdin 读 JSON**、往 **stdout 写结果**、退出码 0 表示成功。
技能在沙盒里执行，只能访问 `/ws`（工作区）与只读的 `/skills`；`network: true` 才允许出网（当前实现默认断网）。

新增/修改技能后**无需重启**：目录 mtime 变化会自动重新扫描。

### 沉淀闭环

一次改动过文件的 run 结束后，终稿会带一个「🧪 沉淀为 Skill」按钮：

```
点击 → 一次普通 run（按可编辑 SOP 执行）
     → 泛化脚本，写 /ws/publish/<name>/{skill.json,入口脚本,SKILL.md}
     → publish_skill(name)
          ├─ 校验 name / interpreter / entry
          ├─ 用 skill.json 的 examples 在沙盒里 dry-run
          │    失败 → 草稿留档 .drafts/<name>/REJECTED.md，不污染可用技能
          └─ 通过 → 备份旧版到 .backup/ → 原子替换 → 热加载
```

- 没有 `examples` 的技能**一律拒绝安装**——不可验证的东西不进系统。
- `rollback_skill(name)` 退到上一版；回滚前的版本也会留档，所以回滚可逆。
- 流程本身是文本：改 `~/.config/chuan/prompts/distill.md`（或 `[skills] distill_prompt_file`）即可调整提炼步骤、验收要求，**不用改代码**。


### 导入外部技能

不用指令，直接把内容发进来：

```
把这个技能整理进来：<粘贴说明或脚本>
用 inbox 里那个目录复刻一个技能
```

模型会先 `playbook("import-skill")` 取规范，再按「读意图 → 判断能否做成 CLI 技能（纯提示词型会被劝退）→
盘点依赖 → 重写并补 examples → `publish_skill`」走，安装时会弹一次确认。

SOP 是普通文本，放 `~/.config/chuan/playbooks/import-skill.md`（`distill.md` 同理对应沉淀流程）；
改流程只改文件，不用重编译。

### 让 agent 自己接服务（service）

主人只做一件事：**把 key 放进 `~/.config/chuan/secrets/`**。剩下的由 agent 完成：

```
你：滴答的 key 放好了，帮我接上
agent：service(action="add", name="dida", kind="mcp",
                base="https://mcp.dida365.com",
                token_file="~/.config/chuan/secrets/dida_token")
     → 当场握手；失败就按错误改参数再试
     → 成功后写 services.d/dida.toml，本次立即生效、下次启动也加载
```

- 连不上就不写配置（不把坏配置留盘）；
- 工具太多可以带 `tools` / `catalog` 控制注入量；
- `service(action="remove", name=…)` 删配置并卸载；
- 属于 `self_modify` 域：**创建时会要确认**（因为它会建立对外连接并改自身配置）；
- **凭据路径必须是宿主机绝对路径**（或 `~/`），且**只能放在 `<config>/secrets/` 下**——防止把
  `~/.ssh/id_rsa` 之类随便什么文件当 token 发到远端；相对路径、`..`、目录外文件一律拒绝；
- 永远不会读 token 内容进上下文。

### MCP over HTTP（mcp）

支持 Streamable HTTP 形态的 MCP 服务（不做 stdio），和 `http` 共用 `[services]` 表，多一个 `kind`：

```toml
[services.dida]
kind = "mcp"
base = "https://mcp.dida365.com"
token_file = "~/.config/chuan/secrets/dida_token"
```

启动时做 `initialize → tools/list`，把远端工具**动态注入 system prompt**（和技能目录同一套做法）：

```
MCP 服务 `dida`（用 mcp(server="dida", tool=…, args=…) 调用）：
- list_tasks（参数：status, limit）：列出任务
- create_task（参数：title, due, projectId）：创建任务
```

- 模型只给 `server/tool/args`；**token 由宿主注入**，不进上下文、不进日志；
- **目录形态可配**（`catalog`）：
  - `names`（默认）：只列工具名，57 个工具约 800 字，够模型选；
  - `full`：名字 + 60 字描述，适合工具少的服务；
  - `summary`：只报数量，一个工具名都不列（最省，代价是先查一次）；
- 参数细节按需查：`mcp(server="dida", tool="__list__")`，支持 `query` 过滤
  （如 `query="task"` 只列任务相关）；
- 工具太多可以用 `tools = ["create_task", …]` 只暴露一部分；
- 不跟随重定向；响应按 `text/event-stream` 或 JSON 两种解析；
- 服务连不上只告警，不阻塞启动（其它工具照常可用）。

### OAuth 授权（第三方 MCP / API）

需要走 OAuth 的服务（例如 Cloudflare 的 `mcp.cloudflare.com`）用本地 helper 拿 token，
**凭据不进上下文**。服务定义放 `services.d`，provider manifest 放配置目录，
**都不改 `chuan.toml`**：

```bash
# 服务定义：文件名即服务名（chuan 启动时加载）
sudo tee /etc/chuan/services.d/oauth.toml >/dev/null <<'EOF'
kind = "mcp"
base = "http://127.0.0.1:8790/mcp"
token_file = "/var/lib/chuan/oauth/mcp-token"
tools = ["auth_begin", "auth_status", "auth_refresh"]
EOF

# provider manifest：配置放 /etc/chuan，状态放 /var/lib/chuan
sudo mkdir -p /etc/chuan/oauth/providers.d
sudo cp <provider>.toml /etc/chuan/oauth/providers.d/
```

1. helper 是 `chuan oauth-mcp serve`，单独跑一个常驻服务（`--with-opentunnel` 会一起装，
   并生成上面的 `oauth` 服务定义）；token 由它持有，**每 60 秒检查、剩余不足 10 分钟自动刷新**；
2. agent 起草 provider 清单并用 `oauth_manifest(action="install")` 装进
   `/etc/chuan/oauth/providers.d/`（走 self_modify 审批；helper 每次调用都重读，**不用重启**）；
3. agent 调 `auth_begin` 拿一条公开授权链接，经当前通道发给你；你点完同意就结束
   （OpenTunnel 可选组件负责公网回调；没有它就走手动粘贴）；
4. agent 再用 `service(action="add", kind="mcp", …)` 把服务接进核心——**先授权、后注册**，
   成功后立即生效并写入 `services.d/`，同样不用重启。

完整步骤、排查表与手工兜底：`adapters/oauth-mcp/README.md`；agent 侧的流程规范：
`playbook(topic="oauth-provider")`。

### 大响应的处理

`http` / `web_fetch` 用同一套策略，**按内容类型决定给什么**：

| 类型 | 进上下文 | 落盘 |
|---|---|---|
| JSON ≤12KB | 全文 | — |
| JSON >12KB | 结构（键/数组长度/首项键）+ 1.2k 预览 | `.json` |
| HTML | 去 `<script>/<style>/<标签>` 的正文，≤8k 字 + 标题 | `.html` |
| text/markdown | ≤8k 字 | `.txt` |
| CSV | 表头 + 前 20 行 | `.csv` |
| 图片 | **不进**：尺寸（PNG/JPEG/GIF 可读）+ 大小 + 路径 | `.png/.jpg/.gif` |
| 音视频 / 二进制 | **不进**：大小 + 路径 | `.mp4/.bin` |

落盘在 `/ws/.tool-results/<call_id>.<ext>`，模型能用 `exec` 直接处理（python/grep），图片可用 `send_file` 转给你看。
清理跟 workspace 一起走（默认 7 天）。

### 代理（proxy）

目标板上的代理写在配置里（或沿用标准环境变量）：

```toml
[proxy]
url = "http://127.0.0.1:7890"   # 留空则用 https_proxy / http_proxy
sandbox   = "auto"   # auto = 只在 lan_exec(proxy=true) 时注入；always / never
web_fetch = "auto"   # auto = 直连失败再试代理；always / never
services  = "never"  # http/mcp 默认直连；国内服务绕代理更慢
```

- 注入的是 `http_proxy` / `https_proxy` / `all_proxy` / `no_proxy`（`no_proxy` 覆盖 localhost 与私网）；
- **只有联网 lane 能用代理**：`lan_exec` 保留网卡，里面的 `127.0.0.1` 就是宿主，能直连本地代理；
- **离线 `exec` 没有网络**（自己的 netns，只有 `lo`），因此它**没有 `proxy` 参数**——注入了也连不上；
- 模型侧的选择权：`lan_exec(proxy=true)`、`web_fetch(proxy=true|false)`，不传则按上面的默认策略；
- 代理地址会注入 system prompt（固定内容），所以脚本里不用猜，也不该把地址写死进技能或记忆。

### 第三方 HTTP 服务（http）

带鉴权的 API 用命名服务调用，**token 由宿主注入，模型看不到也写不进 URL**：

```toml
[services.dida]
base = "https://api.dida365.com"
token_file = "~/.config/chuan/secrets/dida_token"
# header = "Authorization: Bearer {token}"   # 默认即此

[services.weread]
base = "https://i.weread.qq.com"
token_file = "~/.config/chuan/secrets/weread_token"
```

模型只给路径：

```
http(service="dida", method="POST", path="/open/v1/task", body={...})
```

运行期也可以让 agent 自己接：`service(action="add", …)` 会当场生效并写入
`<config>/services.d/<name>.toml`，**重启后仍加载**。该目录由安装脚本建成
`0770 root:chuan`；写不进去时工具会明确提示"重启会丢失"，不会静默。

- 只能访问该服务配置的 host（path 里出现协议/域名直接拒绝），不跟重定向；
- 审计日志记服务名、方法、路径、状态、耗时，**不记 header、不记 body**；日志与错误里的凭据值会打码；
- 服务本身的 API 说明放 `playbook`（例如 `playbook("dida-api")`），不进内核。

#### 带签名的 webhook（钉钉 / 飞书）

签名在**宿主**算，凭据文件两行（第 1 行 token，第 2 行 secret）：

```toml
[services.dingtalk]
base = "https://oapi.dingtalk.com"          # 只到域名：入口路径由 path 给
token_file = "/etc/chuan/secrets/dingtalk"
header = ""                                   # 凭据不放 header
query = { access_token = "{token}", timestamp = "{ts_ms}", sign = "{sign}" }
sign  = { canonical = "{ts_ms}\n{secret}" }    # 钉钉：毫秒 + 换行 + secret

[services.feishu]
base = "https://open.feishu.cn"
token_file = "/etc/chuan/secrets/feishu"      # 第 1 行 hook id
header = ""
body = { timestamp = "{ts_s}", sign = "{sign}" }   # 飞书：秒，放在 body 里
sign  = { canonical = "{ts_s}\n{secret}" }
```

调用侧：

```
http(service="dingtalk", method="POST", path="/robot/send", body={msgtype="text",...})
http(service="feishu", method="POST", path="/open-apis/bot/v2/hook/{token}", body={...})
```

可用的模板变量：`{token}` `{secret}` `{sign}` `{ts_s}` `{ts_ms}` `{path}`。
`{token}` 也可以出现在 **path** 里（飞书的 hook id 就在路径上，此时审计日志会打码）。

**脚本生成内容、宿主负责发**：请求体可以来自 `/ws` 下的文件（限 1MB，仅 JSON）：

```
http(service="dingtalk", method="POST", path="/robot/send", body_file="report.json")
```

这样复杂的取数/排版留在脚本里，凭据始终不落到沙盒。

> 配置群机器人（钉钉/飞书）的完整步骤见 `playbook("webhook")`——包含「主人做哪几步、
> 你怎么注册、怎么验证」；成功后让它记一条记忆，下次直接调。
>
> 设计取舍见 `docs/DECISIONS.md` D18：**不做通用出口代理**，也不支持 OAuth2 令牌交换
> （需要缓存与过期刷新）——出现真实需求再单独设计。

### 文件库（keep / files）

`/ws` 是草稿区（7 天清理），**要留下的东西用 `keep` 存进文件库**：

```
keep(path="/ws/out/采购清单.xlsx", tags=["家庭","采购"])
files(action="list", query="采购")
files(action="export", id="file-xxxx")   → 取回 /ws，再 send_file 发给你
files(action="del", id="file-xxxx")
```

- 落盘 `~/.local/share/chuan/files/<摘要>/<名字>`，**按内容去重**，永久保存；
- 索引是 doc（`kind=file`），带名字/标签/大小/时间，可检索；
- 三个数据平面里的"资料（KB）"从此有了最小实现：`/ws` 草稿 → `skills` 能力 → `files` 资料。

### 把文件发给用户（send_file）

模型用 `send_file(path, caption)` 把 `/ws` 里的文件发到当前会话：图片走 `sendPhoto`，其余走 `sendDocument`。
只允许发工作区内的文件，单文件 50MB；没有文件能力的通道会降级成一句“文件在 X”。

典型用法就是**打印前的预览**：生成 PDF → `send_file` 给你看 → 你确认后再打。

### 沙盒的额外挂载（把宿主服务给技能用）

默认沙盒里只有 `/ws` `/inbox` `/skills` `/media` `/py` `/node`。要让技能调用宿主服务（打印、D-Bus…），
由**主人**在配置里显式授权：

```toml
[sandbox]
mounts = [
  { src = "/run/cups", dst = "/run/cups", ro = true },   # 打印/查打印机状态
]
```

- `ro = true` 只读；`/ws` `/etc` `/proc` 等保留挂载点不能被覆盖（启动时校验并跳过非法项）；
- 这是**能力授权**：挂 `/run/cups` = 沙盒里任何代码都能提交/取消打印任务；挂 `docker.sock` 等于容器逃逸。
  所以只能人来写，模型只能建议；
- 设计取向：**内核不提供领域工具**（不做 `print`），只提供这种通用口子；打印、发现、查墨量由技能实现，
  换到没有 CUPS 的环境时改技能即可。

### 图片与文件（media）

聊天里发来的图片/文档，通道**只负责下载落盘**，不解析内容：

```
~/.local/share/chuan/media/<digest>.<ext>    ← 宿主（按内容去重，30 天清理）
        ↓ 只读挂载
/media/<digest>.<ext>                        ← 沙盒
```

用户的每条消息后面会附一段：

```
附件（沙盒内只读，路径可直接给 exec 用）：
- /media/abc123.pdf（application/pdf，1200 KB，原名 通知.pdf）
```

**视觉（`[vision] enabled`）**：开启后图片会**同时**作为多模态内容发给模型（最多 4 张、单张 ≤4MB），
所以它能直接看图；历史里只保留路径，旧图不重复上传。默认关闭，因为**开了就等于把照片发给模型厂商**。

**要不要识别、怎么识别，由模型自己决定**：PDF 让它 `exec` 里用 `pdftotext`/pypdf，图片目前只能当文件处理
（还没有视觉能力，模型会直说“看不到图片内容”）。这样通道不绑定任何解析逻辑，以后接 webui / 飞书只是换个下载实现。

### 微信通道（ClawBot / iLink）

微信是**第二条通道**，和 Telegram 并列，同一个人的两个入口各算各的会话。

**它是什么**：微信客户端内置的「ClawBot」插件，底层是腾讯官方的 iLink 协议——
扫码登录、长轮询收消息，**不需要公网入口、不需要域名备案、不需要公众号**。
协议事实见 `docs/WEIXIN.md`，定位见 `docs/DECISIONS.md` D25。

**它不是什么**：**不是推送通道**。出站额度是「**每条入站消息给 10 条**」，而且**不随时间恢复**：

| 用法 | 上限 | 会枯竭吗 |
|---|---|---|
| 对话（你说 → 它答） | 每条消息重置为 10 | ❌ 不会，只要一轮回复不超过 10 条 |
| 推送（你不说 → 它主动发） | 只剩最后一次入站之后的余量 | ✅ 会，最多 10 条，然后必须等你开口 |

所以：**定时提醒默认留在 Telegram**；微信这边只做"你问它答"。

**怎么开**：

```bash
# 0) 先指定凭据路径（绝对路径，别用 ~：服务账号的 HOME 不是你的）
#    [weixin]
#    credential_file = "/var/lib/chuan/weixin.json"

# 1) 扫码（终端会画出二维码，8 分钟有效）
sudo chuan --config /etc/chuan/chuan.toml weixin-login

# 2) 按它打印的两行改配置（主人 id 会打印出来）
#    [channels] enabled = ["telegram", "weixin"]
#    [[identity.user]] channels = [..., "weixin:o9cq...@im.wechat"]

# 3) 重启
sudo systemctl restart chuan
```

> 凭据文件的**归属跟随所在目录**（`/var/lib/chuan` 属于 `chuan`），权限 0640。
> 所以用 `sudo` 跑登录即可，**不需要事后 chown/chmod**；重新登录只会覆盖同一个文件。

**当前能力边界**（文本优先，其余逐步补）：

- ✅ 收文本、发文本（超长按 4000 字分片）
- ⚠️ **语音**：微信自带转写（`voice_item.text`）时直接当文本处理，加「（语音）」前缀；
  没有转写就回一句"听不清"，不猜内容
- ✅ **图片 / PDF 入站**：下载 + AES-128-ECB 解密 + 落盘到 `/media`；
  图片按文件头认 mime（视觉直接看），PDF 交给模型 `exec` 解析或 `lp` 打印
- ✅ **只发附件会先问**：微信图片没有 caption，所以"只发图"不会触发模型——
  它会回一句「收到 N 个附件，要我做什么」，你说完再处理（10 分钟内有效）
- ✅ **出站文件**（`send_file`）：图片走 `image_item`、其余走 `file_item`；
  CDN 上传 + AES-128-ECB 加密；说明文字单独一条（**两条消息 = 2 条额度**）
- ❌ 视频：回一句提示，不下载
- ❌ 编辑已发消息：协议没有这个接口，所以**一轮只发一条终稿**，没有流式过程
- ✅ "正在输入"：`getconfig` 取 `typing_ticket` → `sendtyping`，收尾时显式关闭
- ✅ 审批：卡片写「做什么 / 影响面 / 命令」，**回复 `1` 允许、`2` 拒绝**（不用打 id）
- ❌ 状态反应（表情回执）：协议没有 reaction 接口
- ✅ **加人**：ClawBot 是"每人一个"——一个 bot 只服务扫码的那个微信号，没有分享入口。
  所以加人不是"往一个 bot 里加"，而是**让他自己扫一次码**：

  ```bash
  # 家人用他自己的手机扫（你跑命令，他扫码）
  sudo chuan --config /etc/chuan/chuan.toml weixin-login
  # 成功后账号簿里多一条，并打印他的 user_id
  # 把它写进 [[identity.user]].channels = [..., "weixin:o9cq...@im.wechat"]
  sudo systemctl restart chuan
  ```

  一个凭据文件、`accounts` 数组，**每人一个 bot、一个 token**；每条独立长轮询、独立游标。
  加新人时**不用停服务**（服务还不认识这个新 token）；**重扫已有的人要先停**（旧 token 可能作废）

### 身份与通道（identity）

用户（User）与通道（Channel）是分开的：**一个人可以绑多个地址，也可以有多个人**。

```toml
[[identity.user]]
id = "owner"
name = "主人"
channels = [
  "telegram:123456789",
  "telegram:987654321",            # 同一个人的第二个 TG 号
  "weixin:o9cq...@im.wechat",      # 同一个人的微信入口
]

[[identity.user]]
id = "kid"
name = "小孩"
channels = ["telegram:555555555"]
```

规则（`docs/DECISIONS.md` D26）：

- **`[identity]` 是白名单的唯一来源**。通道配置里不再有 `allowed_users`，也没有 `default_user` 兜底。
- **未绑定的地址**会收到一句「⛔ 未授权」，**不会跑模型**；同一地址每小时最多提示一次。
- **隔离是会话级的**：`{通道}:{地址}` 就是一个会话，各自的 `/new`、`/cancel`、`/status` 互不影响。
  同一个人的 Telegram 与微信是**两个独立会话**，不共享上下文。
- **记忆按人归属，不按通道**：`family`（全家共享）或 `user:<user id>`。
  同一个人换通道、换账号，看到的个人记忆是同一份。
  写哪一类**由模型自己判断**——"全家都适用的写 family，只跟某一个人有关的写 user"。
- **提醒（remind）默认投当前通道**：你能建提醒，说明你刚在这个通道说过话，所以它就是"最近活跃"的那个。
  要投别处就显式给 `channel`（如 `channel="weixin"`），没绑过的通道会报错并列出可用绑定。

**账号从哪来**：现在是**配置即授权**——改文件、重启，就加/删了人。
运行期自助接入（审批卡、邀请码、`/revoke`）见 `docs/DECISIONS.md` D16，目前**未实现**。

**暂不做隔离**：`/ws`、技能目录仍是全局共享；真要多用户隔离，动三处（`/ws` 按 user 分目录、
审批卡固定发 owner、facts 去掉 family 共享），结构上都留了口子。

### 出网取数与审计（web_fetch / net_log）

沙盒没有网络，外部资料一律走 `web_fetch`（宿主代取）：

- 只允许 `http/https`；**拒绝回环与内网地址**（内网调试走 `lan_exec`，不在这里开口子）；
- 单次 2MB 上限、20s 超时、最多 5 跳重定向（每跳都重新查地址）；
- **每次访问（含被拒绝的）都写一条 JSONL**：时间、URL、域名、query 长度、状态码、字节、耗时、原因；
- `net_log(days, limit)` 按域名聚合并给最近明细，模型据此做审计。

`[policy] outbound = "allow"`（默认）表示不逐次确认，靠事后审计兜底。可以直接问：

```
告诉我本周访问过的域名，按次数排序，看看有没有带 token 的 query
```

### 定时任务（remind）

```
每天早上 9 点，把 Hacker News 热榜前 10 条整理给我
每周一、四 18:30 提醒我倒垃圾
```

模型会把这句话安排成一条提醒：`schedule` 支持 `daily` / `weekdays` / `weekly`（选周几）/ `once`（指定日期时间）。
到点后**不是发一条静态文本，而是重新触发一次普通 run** —— 所以"取热榜 + 摘要"仍然走工具和模型。

- 三种形态（优先级 `message` > `skill` > 纯 prompt）：
  - **静态提醒** `message`：到点只发这句话，**不跑模型**（如“明天记得穿红色校服”）；
  - **pinned** `skill`：到点跑已安装技能，stdout 原样发回（格式固定、时延稳定）；
- **pinned + polish** `skill` + `polish`：脚本只拉数据，stdout 交给模型按指令加工（翻译/分类/排版）——"数据靠脚本、表达靠模型"；
  - **prompt**：到点把 text 当用户消息重新跑一次（适合需要临场判断的开放任务，时延 30–60s 起）。
- 审批卡上会先写**解析后的触发时间**（`静态提醒 · 2026-10-29 19:30（周四）`），参数放在后面供核对；
- 模型收到的每条消息都带一行 `（现在：2026-10-26 周一 17:40（UTC+08:00））`，所以它能自己把“本周五”算成具体时间；
- 只支持**固定时区偏移**（`[app] utc_offset`，默认 `+08:00`），不做夏令时；
- 关机错过的任务：2 小时内补跑一次，超过就跳过，只排下一次；
- **投到哪**：默认就是你说话的这个通道（等于"最近活跃"）；要多通道时显式 `remind(channel="weixin")`，
  没绑过的通道会报错并列出可用绑定。`/reminders` 会显示「投到：weixin · …」（D27）。
- 创建要确认（`self_modify = "ask"`）；查看/取消：`/reminders`、`/reminders del <id>`。
- 模型侧现在也能自己管：`reminders`（list/get，只读不审批）看得到**技能与参数**，`remind(action="update")` 只改给定字段（改技能参数别删了重建——重建会因 id 哈希变了变成两条任务）。

### 装依赖（install_deps）

`pip` / `npm` 装进运行时目录，装完在**离线**沙盒里可用：

```
/var/lib/chuan/rt/
├── py/      venv  → 沙盒里挂 /py（技能用 /py/bin/python3）
└── node/    node_modules → 沙盒里挂 /node
```

模型调 `install_deps(ecosystem, packages)`，跑在「有网 + 只写 /rt」的 lane 里，逐条确认。
**装之前会先探测**：能 `import` 到（apt 装的或已在 `/py` 里）就直接返回，不联网、不重复装。
venv 建的时候带 `--system-site-packages`：**apt 装在系统里的 Python 包也能直接用**。
所以在 riscv64 上优先用 `apt install python3-xxx` 装大件（numpy、Pillow 这类通常有预编译），
`install_deps(pip)` 只用来补 apt 里没有或需要新版本的包——`/py` 里的会优先于系统包命中。
`[runtime] pip_index` 可以换成国内源。

### 内网调试（lan_exec）

需要访问打印机、网关管理页、Home Assistant 这类设备时，模型会用 `lan_exec`：保留网卡，只挂 `/ws`，
看不到 /home 与凭据，命令**逐条确认**（`[policy] lan = "ask"`）。

⚠️ 技术上做不到"只通内网不通公网"：有网卡就两者都可达，所以这条 lane 靠审批兜底，不是靠网络边界。
网上导入的技能跑在离线的 `exec` 里，**调不到 `lan_exec`**——这两条路是隔开的。

**mDNS（`.local`）**：这条 lane 会把宿主的 `/run/avahi-daemon`（如果有）只读挂进去，所以
`getent hosts printer.local`、`avahi-resolve -n xxx.local` 都能用。家里打印机（CUPS 里的
`dnssd://…`）、Home Assistant、智能插座基本都是这么发布的。离线 lane 不挂——那里没网络，
解析了也连不上。

代理与 mDNS 无关：`.local` 是局域网多播，永远不该走代理。

### 远端运维（ssh）

通过 `ssh` 工具管理局域网内其它 SBC 或远端 VPS。主机配置放在 `services.d/<name>.toml`
（`kind = "ssh"`），私钥用 `chuan secrets set <name> --kind ssh` 加密录入，必须固定
`host_key` 指纹。属于高危域 `Domain::Remote`：**只有主人能用，默认每次都要确认**。

```toml
kind = "ssh"
host = "192.0.2.10"
port = 22
user = "ops"
key_file = "/etc/chuan/secrets/ssh/node-a"
host_key = "SHA256:..."
timeout_s = 30
# allow_commands = ["uptime", "systemctl status"]   # 只约束 exec；put/get 仍需逐次审批
# auto_approve = ["uptime"]                         # 可选：仅精确只读命令免审批
```

支持四个 action：

| action | 作用 | 必填参数 |
|---|---|---|
| `exec` | 在远端执行一条命令 | `host`、`command` |
| `list` | 列出已配置主机与约束 | — |
| `put` | 把 `/ws` 里的文件上传到远端 | `host`、`local`、`remote`、`sha256` |
| `get` | 把远端文件下载到 `/ws` | `host`、`remote`、`local`（`sha256` 可选） |

`put` / `get` 的规则（传输由框架完成，不经过模型上下文）：

- **`local` 是相对当前工作区 `/ws` 的路径**（例如 `scripts/deploy.sh`、`inbox/app.log`），
  **不能写绝对路径 `/ws/...`，也不能含 `..`**；`put` 的源文件必须在 `/ws` 内且为普通文件，
  `get` 的目标也会限制在 `/ws` 内（拒绝软链逃逸）。
- **`remote` 是远端绝对路径**（例如 `/tmp/deploy.sh`），不能是目录，不能含 `..` 或控制字符。
- **`put` 的 `sha256` 必填**（64 位十六进制，可用 `sha256sum` 算）：框架先在宿主核对本地
  文件，与提交值不一致直接拒绝；上传到远端同目录临时文件后，再用远端 `sha256sum` 校验，
  匹配才原子替换目标路径。审批期间本地文件若被改动也会被检测并中止。
- **`get` 的 `sha256` 可选**：提供时先核对远端文件哈希，再在下载后与本地内容比对；不提供
  也会比对远端与本地哈希，并在结果里返回实际 `sha256` 和字节数。校验不通过或中途失败会
  删除临时文件，不污染目标文件。
- 一次 `put` / `get` 只弹**一张**审批卡，卡片只列主机、路径、大小/校验码和说明，不含文件内容，
  所以不会把复杂任务拆成很多次 ssh 审批，也不会撞 Telegram 消息长度上限。传输大小上限
  512MB；`timeout_s` 是整次传输的总时限（默认主机 `timeout_s`，最大 300s）。
- 远端需要有 `sh`、`cat`、`mv`、`sha256sum`（常见 Linux / BusyBox 系统一般都有）。每次传输
  无论成功失败都会写 `<state>/ssh-access.jsonl`（动作、路径、字节数、期望/实际 sha256、
  校验结果与错误）。

```json
{"action":"put","host":"node-a","local":"scripts/deploy.sh","remote":"/tmp/deploy.sh","sha256":"<64位hex>","_approval":{"why":"上传部署脚本","impact":"写远端 /tmp"}}
{"action":"get","host":"node-a","remote":"/var/log/app.log","local":"inbox/app.log","sha256":"<可选>"}
```

> `exec` 仍走原有的命令白名单 `allow_commands` / `auto_approve`；`put`/`get` 不受命令白名单
> 约束，但始终保持逐次审批，不会自动放行。

### workspace 清理

`/ws` 是**草稿区**，不是档案库（真正的结论在账本与技能目录里）。所以会定期清理：

- 启动时清一次，之后每 6 小时一次；
- 超过 `[actor] workspace_keep_days`（默认 7 天）的文件删掉；
- 总量超过 `[actor] workspace_max_mb`（默认 256MB）时，从最旧的删到限额内；
- 只动 workspace 内部，不跟随符号链接，删完顺手清空目录，根目录保留。

两个值都可以设 `0` 表示该维度不设限。要长期保留的东西别放 `/ws`——放进 `skills/` 或写进记忆。

---

### 调教（追加 prompt，不用重新编译）

内置的行为规则（准确性、先用手上信息、`/ws` 与 `/tmp` 的区别等）是编译进去的。要加自己的规矩，
写一个追加文件，不要覆盖：

```toml
[engine]
system_prompt_extra_file = "/etc/chuan/prompts/extra.md"
```

```bash
sudo install -d -m 0750 -o root -g chuan /etc/chuan/prompts   # 安装脚本已建好
sudo tee /etc/chuan/prompts/extra.md >/dev/null <<'EOF'
- 查设备状态时先看已有输出里是否已经有地址，不要扫网段。
- 家里打印机队列名：B7520DW（默认）、T435W。
EOF
sudo systemctl restart chuan
```

- **追加**语义：内置规则保留，你的内容接在后面；改完重启即生效；
- 配了但文件不存在会**明确报错**，不会静默忽略（否则你以为改生效了）；
- 设备/服务这类**事实**更适合 `remember`，这里放的是“怎么干活”的规矩。

## 3. 配置参考

| 段 | 关键项 |
|---|---|
| `[app]` | `name`、`timezone`（展示用）、`utc_offset`（定时任务，`+08:00`） |
| **`[channels]`** | `enabled`（如 `["telegram","weixin"]`，可同时开；第一个是默认通道） |
| `[telegram]` | `token_file`、`stale_after_s`（白名单已移到 `[identity]`） |
| **`[weixin]`** | `credential_file`（`chuan weixin-login` 写入）、`stale_after_s` |
| `[engine]` | `provider`、`model`、`base_url`、`api_key_file`、`proxy`（模型专用，默认直连）、`system_prompt_file`（整体替换）、`system_prompt_extra_file`（追加，调教用）、`max_retries`、`retry_backoff_ms` |
| `[actor]` | `max_turns`、`wall_clock_ms`（0=不限）、`workspace`、`workspace_keep_days`、`workspace_max_mb`、`inbox`、`context_budget_tokens` |
| **`[proxy]`** | `url`（留空沿用 `https_proxy`）、`sandbox`、`web_fetch`、`services` |
| **`[vision]`** | `enabled`（图片走多模态，会上传 provider） |
| `[policy]` | `sandbox`/`self_modify`/`outbound`/`lan`/`install`/`host_exec`（`allow`/`ask`/`deny`）、`require_approval`（额外加严） |
| **`[sandbox]`** | `mounts`（把宿主服务只读挂进沙盒，如 `/run/cups`） |
| **`[services.<name>]`** | `kind`（`http`/`mcp`/`ssh`）、`base`、`token_file`、`token_key`、`header`、`query`、`body`、`sign`、`tools`、`catalog`；`ssh` 还见「远端运维（ssh）」 |
| `[runtime]` | `dir`、`pip_index`、`npm_registry` |
| `[skills]` | `dir`、`playbooks_dir`、`distill_prompt_file` |
| **`[media]`** | `dir`、`keep_days` |
| **`[library]`** | `dir`（文件库，永久） |
| **`[net]`** | `log`（出网审计 JSONL） |
| **`[identity]`** | `[[identity.user]]`：`id`、`name`、`channels`（一人多账号 / 多人）；**白名单唯一来源** |
| `[storage]` | `db`、`lock` |
| `[backup]` | `dir`、`keep_days`、`keep_min`、`max_total_mb` |

预设 provider：

| provider | base_url | 默认模型 |
|---|---|---|
| `echo` | —（离线回显，用于验证链路） | — |
| `zai` | `https://open.bigmodel.cn/api/coding/paas/v4` | `glm-5.3-flash` |
| `opencode-go` | `https://opencode.ai/zen/go/v1` | `deepseek-v4.1-flash` |

> 模型调用默认**直连**（不继承 `https_proxy`）；Telegram 仍需代理时用 `CHUAN_PROXY` / unit 里的 `Environment=https_proxy=...`。

---

## 4. 日常运维

```bash
# 备份（守护进程运行中也可执行）
chuan backup            # 目录与保留策略来自 [backup]

# 看日志
journalctl -u chuan -f

# 重载配置
systemctl restart chuan
```

数据库迁移前会自动备份为 `<db>.pre-migrate-v<旧版本>.db`。

---

## 5. 凭据管理（部署）

> 这一节是**部署约定**，与实现无关。以后接打印机、日历、MCP server 等新依赖时，同一套规则继续用。

### 5.1 五条原则

1. **一个依赖一份凭据**，独立命名（`telegram_token`、`llm_zai`、`printer_api`…），便于单独轮换与吊销。
2. 凭据只允许存在两处：**加密凭据文件**（静态）+ **服务进程内存**（运行时）。
   不得出现在：TOML、命令行参数、聊天记录、git、workspace、备份、日志。
3. 注入只走 **systemd 凭据**；不要用 `Environment=` / `EnvironmentFile=`（内容会进 `/proc/<pid>/environ` 并被子进程继承）。
4. **最小可达**：哪个工具需要哪份凭据，就只给它那一份。宿主/提权执行一律 `env -i`，不挂载凭据目录。
5. **可轮换**：替换密文 → `systemctl restart`；泄露时先在源头吊销（BotFather `/revoke`、控制台删 key）再替换。

### 5.2 目录与权限

```
/etc/chuan/secrets/
├── telegram_token.cred   # root:root 0600
├── llm_zai.cred
└── printer_api.cred
```

明文文件只用于一次性加密，加密后删除。目录是 `0750 root:chuan`（服务用户能进入、
读不到 0400 的凭据）；**这是"存储加密"的可选加固**，出厂 unit 用的是明文 `LoadCredential=`
（`0400 root:root`），要启用加密需把 unit 里的 `LoadCredential=` 换成 `LoadCredentialEncrypted=`。

### 5.3 加密与注入

```bash
# 一次性：加密（绑定本机；有 TPM 时自动使用）
systemd-creds encrypt --name=telegram_token /tmp/tg.plain /etc/chuan/secrets/telegram_token.cred
systemd-creds encrypt --name=llm_zai        /tmp/zai.plain /etc/chuan/secrets/llm_zai.cred
shred -u /tmp/tg.plain /tmp/zai.plain
```

```ini
[Service]
LoadCredentialEncrypted=telegram_token:/etc/chuan/secrets/telegram_token.cred
LoadCredentialEncrypted=llm_zai:/etc/chuan/secrets/llm_zai.cred

# %d = 本服务的凭据目录（仅本服务可读，停止即销毁）
Environment=CHUAN_TELEGRAM_TOKEN_FILE=%d/telegram_token
Environment=CHUAN_KEY_FILE=%d/llm_zai
```

没有 TPM 的机器用 `LoadCredential=`（明文放 `/etc/chuan/secrets`，`0400 root`），安全性次之但仍然隐藏于服务用户。

### 5.4 未来工具凭据

| 依赖 | 凭据名 | 注入方式 |
|---|---|---|
| 打印机（带鉴权的网络打印机） | `printer_api` | 由**打印技能**使用；需要鉴权时经 `[sandbox] mounts` 或后续的 `http` 服务注入，不进沙盒环境 |
| MCP server | `mcp_<name>` | 宿主侧读取，调用时由内核注入 header；token 永不进上下文 |
| 日历 / 邮箱 / 智能家居 | `cal_*`、`mail_*` | 同上，一个依赖一份 |
| 技能（Skill） | **不发放** | 技能是纯函数，只能碰 workspace；需要外部能力时由宿主代劳 |

### 5.5 审计与排障

```bash
# 权限自检：只允许 0400 root:root（LoadCredential）与 0440 root:chuan（服务 token）
sudo ls -l /etc/chuan/secrets
# 组可读的文件只该是服务 token；出现 other 可读就要修
sudo find /etc/chuan/secrets -perm /007 -ls

# 确认明文已清除
grep -rIl 'sk-' /etc/chuan /var/lib/chuan 2>/dev/null

# 备份必须排除 secrets：备份只含 DB，不含凭据
```

### 5.6 与 agent 权限的关系

`Host` / `HostElevated`（见 `docs/DECISIONS.md` D15）**不能**读取凭据目录：子进程用 `env -i` 启动、不挂载凭据、不继承 `*_FILE` 环境变量。某个工具确实需要凭据时，由内核以 fd 传入、用完即关。**能给 agent 执行命令的权限，绝不能顺带给出读密钥的权限。**

## 6. 排障

| 现象 | 原因 / 处理 |
|---|---|
| `409 Conflict: can't use getUpdates while webhook is active` | 该 bot 还挂着 webhook：`curl -X POST https://api.telegram.org/bot<token>/deleteWebhook` |
| `400 MissingSessionID` | `opencode-go` 缺 `x-opencode-session`（程序已自动加；自定义 provider 需注意） |
| 首字很慢（5–10s） | 模型侧排队；zai 比 opencode-go 慢且波动大 |
| 工具不执行、只说步骤 | 检查 system prompt 与模型是否支持 tool calling |
| `another instance is running` | 已有进程持锁；`pkill -x chuan` 或检查 systemd |

---

## 7. 开发

```bash
cargo test --workspace          # 51 个测试
python3 scripts/check-layering.py   # 依赖守卫：kernel 不得依赖 IO 实现
```

分层与契约见 `docs/DESIGN.md`、`docs/INTERFACES.md`；改契约必须同步文档（`AGENTS.md §6`）。
