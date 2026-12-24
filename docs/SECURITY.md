# 安全模型、审阅发现与加固路线

> 本文是 `chuan` 安全架构、威胁边界、第三方审阅发现与加固路线的**单一事实来源**。
> 原分散在 [`DECISIONS.md`](DECISIONS.md)（D5/D6/D10/D18/D22/D30/D31/D41/D44/D45/D48/D49）、
> [`OPS.md §2`](OPS.md)、[`OAUTH-PROVIDERS.md §6–§9`](OAUTH-PROVIDERS.md)、
> [`EXTENSIONS.md`](EXTENSIONS.md)、[`PLATFORM.md`](PLATFORM.md) 与 [`SBC-VERIFY.md`](SBC-VERIFY.md)
> 中的历史决策保留不删，统一以本文做总索引与最新状态口径。
>
> **基线版本**：`v0.4.0`（2026-12-01 基于源码逐行核验）。
> **状态约定**：区分「**已实现（源码事实）**」「**设计草案（未实现）**」与「**待目标板实测 ⚠️**」。

---

## 1. 威胁模型与信任边界

### 1.1 资产分级

| 等级 | 资产 | 一旦泄露/被控的后果 |
|---|---|---|
| **P0** | `hostd` 提权通道（`User=root`）、未来 SSH 私钥、LLM API Key、通道 Bot Token、OAuth `refresh_token` | 宿主/远端 SBC/VPS 被接管、Bot 身份被冒用、长期第三方账户权限丢失 |
| **P1** | 静态 HTTP/MCP 服务 Token、微信凭据 `weixin.json`、`chuan.db`（账本/对话/长期记忆）、`chuan.toml`、`services.d/` | 第三方服务与个人数据泄露、策略/路由篡改 |
| **P2** | `/ws` 工作区、`/media` 入站附件、`/inbox`、审计日志（`*-access.jsonl`） | 局部文件/行为记录泄露 |

### 1.2 信任主体分层

| 主体 | 信任等级 | 约束机制（已实现） |
|---|---|---|
| **Owner（主人）** | 唯一批准人 | `[identity] owner` 指定，唯一能批准审批卡（D30） |
| **Member（成员）** | 受限使用者 | 零审批卡：仅能使用 `family_default()` 域与 `who = "anyone"` 命令条目，越界直接进入 `Blocked` 终态 |
| **模型输出 / 外部网页 / 附件** | **不可信输入** | 默认假设可发生提示词注入；工具能力由内核策略门与工具参数结构约束，不靠提示词自觉 |
| **沙盒脚本与技能** | **不可信代码** | 跑在 `bwrap` 白名单沙盒内；默认无网卡；`SKILL.md` 正文不注入上下文；`services` 网关白名单 fail-closed（D41） |
| **外部通道适配器 / OAuth Helper** | **TCB（可信计算基）** | 通道适配器走 UDS + `0600/0660` + `SO_PEERCRED`（D44）；OAuth helper 走本地 HTTP + Bearer Token（D45） |

### 1.3 明确能防与不能防（现实边界）

1. **落盘加密（at-rest encryption）能防**：
   - 备份/同步泄露、目录误拷、日志/快照夹带、误把配置/状态目录挂载进沙盒、非 root 本地用户读取。
2. **无硬件 TPM 单板机的真实边界（2026-12-01 目标板已实测）**：
   - RISC-V 目标板 `systemd-analyze has-tpm2` 返回 `partial`（`-firmware` / `-driver` / `-libraries`），确认无硬件 TPM2。
   - 无 TPM 时，`systemd-creds encrypt` 退回本机 host key（`/var/lib/systemd/credential.secret`），`LoadCredentialEncrypted=` 对非 root 服务（`DynamicUser=yes`）解密读取 `$CREDENTIALS_DIRECTORY` 实测正常。因此落盘加密**不能防整块 SD 卡/磁盘被物理偷走后的离线解密**（也需妥善保留 `/var/lib/systemd/credential.secret`，丢失将导致 `.cred` 无法解密），但能有效防孤立的 secrets 备份泄露或非 root 进程越权读取。
3. **运行时隔离不靠落盘加密**：
   - 守护进程与沙盒子进程运行在同一服务账号（`chuan`）下，POSIX 权限位分不开（D18）。
   - 运行时边界仍依赖：`bwrap` 白名单挂载（不 `ro-bind /`）、`--clearenv`、强制遮蔽（`PROTECTED` / `NEVER_MOUNT`）、执行域策略与出口脱敏（`leak::scrub_values` / `leak::redact`）。

---

## 2. 现有安全架构归拢（`v0.4.0` 基线 + 加固演进）

### 2.1 九个执行域与默认策略（核验自 `crates/harness-kernel/src/policy.rs`）

判定顺序固定为（D30，`ApprovalPolicy::decide`）：
`Domain == Deny`（全域天花板） → `Owner && (bounded || entry)` / `Member && (entry || (member_safe && bounded))` → `Member` 触达非默认域即 `Blocked`（无审批卡） → `Owner` 弹审批卡（`Ask`）。

| Domain | 默认 Verdict | `family_default` | 典型工具 | 说明 |
|---|---|---|---|---|
| `sandbox` | `Allow` | 是 | `read` / `write` / `exec` / `kb_*` / `net_log` | 隔离沙盒、无网卡、仅 `/ws` 可写 |
| `self_modify` | `Ask` | 否（`remind` 特例 `member_safe`） | `service` / `oauth_manifest` / `publish_skill` / `publish_playbook` / `role` / `remind` | 改自身配置、技能、角色、提醒 |
| `outbound` | `Allow` | 是 | `web_fetch` / `http` / `mcp` | 宿主代发请求，凭据在宿主注入 |
| `lan` | `Ask` | 否（`lan_command` 命中 `who="anyone"` 条目可放行） | `lan_exec` / `lan_command` | 保留网卡，可访问局域网与公网，无宿主目录 |
| `install` | `Ask` | 否 | `install_deps` | 联网并可写挂载 `/rt` |
| `host` | `Ask` | 否 | `host` | L1：`bwrap` + `[host.path]` 白名单 + 宿主视图 |
| `host_elevated` | `Deny` | 否 | `elevated` | L2：`chuan hostd`（root）+ `[[host_elevated.grant]]` argv 前缀表 |
| `host_observe` | `Allow` | 是 | `sys` | L3：进程内读 `/proc`/`/sys`，固定 argv 直连 `systemctl show` / `journalctl` |
| `remote` | `Ask` | 否 | `ssh` | 远端运维（SSH）：私钥宿主内存解密 + `host_key` 指纹钉死 + `put`/`get` 走框架流式传输与 SHA-256 双向校验（本地限 `/ws`）+ `ssh-access.jsonl` |

### 2.2 执行车道与隔离矩阵

| 车道 / 通道 | 实现位置 | 网络 | PID NS | 挂载范围 | 强制遮蔽 / 环境变量 | 审计文件 |
|---|---|---|---|---|---|---|
| `offline`（默认沙盒） | `sandbox.rs` | `--unshare-all`（仅 `lo`） | 隔离 | `/usr`/`/etc` ro，`/ws` rw，`/inbox`/`/skills`/`/media`/`/py`/`/node` ro | 遮蔽 `secrets`；`--clearenv` | 账本事件 |
| `lan`（内网调试） | `sandbox.rs` / `lan_command.rs` | 共享宿主网络 + 解析 `/etc/resolv.conf` 与 `/run/avahi-daemon` | 隔离 | `/usr`/`/etc`/`/py`/`/node` ro，`/ws` rw（不挂 `/inbox`/`/skills`/`/media`） | 遮蔽 `secrets`；`--clearenv` | `lan-access.jsonl`（命令条目） |
| `install`（装依赖） | `sandbox.rs` | 共享宿主网络 | 隔离 | `/usr`/`/etc` ro，`/ws` 与 `/rt` rw | 遮蔽 `secrets`；`--clearenv` | 账本事件 |
| `skill_net`（联网技能） | `sandbox.rs` | 共享宿主网络 | 隔离 | `/usr`/`/etc`/`/inbox`/`/skills`/`/py`/`/node` ro，`/ws` rw | 遮蔽 `secrets`；`--clearenv` | 账本事件 |
| `skill_gateway`（技能网关） | `skill_gateway.rs` | 沙盒仍离线，经 `/ws/.g/<id>/<i>.sock` 由宿主转发 | 隔离 | 只开放已批准服务的方法/路径/白名单头（与 `network=true` 互斥） | 凭据不进沙盒，输出 `scrub` | `net-access.jsonl` |
| `host`（L1） | `host.rs` / `grants.rs` | 按 `[host] net` | **共享宿主 `/proc`** | 仅 `[host.path]` 中 `always` 条目 + `grant[]` 临时只读挂载 + `/ws` rw | `PROTECTED` / `NEVER_MOUNT`；`filter_env` | `host-access.jsonl` |
| `hostd`（L2，root） | `hostd.rs` | 宿主 | 宿主 | 不经沙盒，UDS `0660 root:chuan` + `SO_PEERCRED` + argv 前缀匹配 | `env_clear()`（`PATH`/`LANG`/`DEBIAN_FRONTEND`） | `host-access.jsonl` + `pkg-snapshots` |
| `sys`（L3） | `tools/sys.rs` | 无 | 宿主 | 进程内读 `/proc`/`/sys`；固定命令直连不经 `bwrap` | `env_clear()` | 账本事件 |

### 2.3 全量凭据盘点（`v0.4.0` 实况）

| 凭据 | 当前存储路径 | 权限 | 读取进程 | 当前是否落盘加密 | 备注 / 现状问题 |
|---|---|---|---|---|---|
| Telegram Bot Token | `/etc/chuan/secrets/telegram_token` | `0400 root:root`（unit 用 `LoadCredential=` 注入 `%d/telegram_token`） | systemd → `chuan` 启动读入内存 | **否**（`SBC-VERIFY.md` 标明未验 `LoadCredentialEncrypted` ⚠️） | 启动一次性读入内存，不落工作区 |
| LLM API Key | `/etc/chuan/secrets/zai_key`（按 provider 命名） | `0400 root:root`（`LoadCredential=` 注入 `%d/zai_key`） | systemd → `chuan` 启动读入内存 | **否** | 同上 |
| 微信账号凭据 | `~/.config/chuan/secrets/weixin.json`（配置指定） | `0640`（`Accounts::save` 跟随目录归属） | `chuan`（`chuan` 身份） | **否（明文 JSON）** | 含 `bot_token`；原安全加固文档遗漏此文件 |
| 静态 HTTP / MCP Token | `/etc/chuan/secrets/<name>` | `0440 root:chuan` | `chuan` 按次读取 | **否（明文）** | `ServiceTool::token_path` 目前只认 `secrets_root` 与 `oauth_root`，不认 `/run/credentials/...` |
| OAuth `tokens.json` | `/var/lib/chuan/oauth/<provider>/tokens.json` | `0600`（`chuan:chuan`） | `chuan oauth-mcp` | **否（明文 JSON）** | 含 `refresh_token` 与 `access_token` |
| OAuth `access_token` | `/var/lib/chuan/oauth/<provider>/access_token` | `0600`（`chuan:chuan`） | `chuan oauth-mcp` 写 / `chuan` 读 | **否（明文）** | 短期访问令牌，供 `http`/`mcp` 每次请求读取 |
| OAuth `mcp-token` | `/var/lib/chuan/oauth/mcp-token` | `0600`（`chuan:chuan`） | `chuan oauth-mcp` 生成 / `chuan` 读 | **否（明文）** | 本地 MCP Server 鉴权 Bearer Token |
| OAuth `pending.json` | `/var/lib/chuan/oauth/<provider>/pending.json` | `0600`（`chuan:chuan`） | `chuan oauth-mcp` | **否（明文）** | 含 PKCE `verifier` 与 `state`，授权完删除（TTL 10min） |
| OAuth `client_secret_file` | 清单指定任意路径 | 由部署者设置 | `chuan oauth-mcp` | **否** | 见审阅发现 S3：目前未限定目录白名单 |
| OpenTunnel 身份状态 | `/var/lib/chuan/.local/...` | 用户目录默认 | `opentunnel` / `chuan-oauth-mcp` | 随外部工具自身格式 | `chuan-oauth-mcp.service` 以 `User=chuan` 共享写入 |
| SSH 私钥（Phase 2 已实现） | `/etc/chuan/secrets/ssh/<name>` | `0440 root:chuan` | `chuan`（`russh` 内存加载） | **是（`CHUAN_SEC_V1`，AAD=`ssh:<name>`）** | 与 `service` token 目录隔离，解析后即抹零 |

> 备份边界：`chuan backup`（`apps/home/src/main.rs:197-217`）只备份 SQLite `chuan.db`，不包含 `secrets/` 与 `oauth/`。

---

## 3. 第三方安全审阅发现（`v0.4.0` 源码逐行核验）

> **Phase 0 状态**：`S1`–`S10` 已在开发机代码落地并通过全量测试（`cargo test --workspace --all-targets`、`check-layering.py`、`check-install.sh`）；`S4` 的 `chuan-oauth-mcp` 拆独立系统用户留待与 Phase 1/部署调整评估，目标板项仍待上板实测（⚠️）。

以下条目均基于 `v0.4.0` 现有源码核实；**先修结构性漏洞，再做加密加固**。

### P0 · 高危（必须修复）

#### `S1`：`host` 临时挂载 `grant[]` 遗漏 `PROTECTED` 强制遮蔽
- **位置**：[`crates/harness-capabilities/src/host.rs#L121-L136`](../crates/harness-capabilities/src/host.rs#L121-L136)（`masks_for_in`）与 [`crates/harness-capabilities/src/grants.rs#L220-L251`](../crates/harness-capabilities/src/grants.rs#L220-L251)（`with_ephemeral`）。
- **成因**：`with_ephemeral` 拒绝直接点名 `PROTECTED`（`/etc/chuan/secrets`、`/etc/chuan/services.d`、`/etc/chuan/commands.d`、`/etc/chuan/chuan.toml`），但**允许点名其父目录**（例如 `grant=["/etc"]` 或 `grant=["/etc/chuan"]`，注释明确设计为“由 `masks_for` 盖掉子目录”）。然而 `masks_for_in` 只检查 `grants.paths.iter()`，**未检查 `grants.ephemeral.iter()`**。
- **影响**：若 `[host.path]` 未配置 `/etc`，当模型发起 `host(grant=["/etc"], script="cat /etc/chuan/secrets/...")` 且主人误批该次临时只读挂载后，`bwrap` 不会对 `PROTECTED` 挂空 tmpfs / 空文件，导致所有明文 secrets、`chuan.toml`、`services.d` 直接暴露给 `host` lane。
- **修复**：`masks_for_in` 遍历 `grants.paths.iter().chain(grants.ephemeral.iter())`；补充回归单测（`[host.path]` 为空 + `ephemeral` 含 `/etc` 时，`masks_for` 仍返回全量 `PROTECTED`）。

#### `S2`：`oauth-mcp` manifest 可指定 `callback.opentunnel_bin` 且不进审批卡 → 宿主任意命令执行
- **位置**：[`apps/home/src/oauth_mcp.rs#L394-L415`](../apps/home/src/oauth_mcp.rs#L394-L415) 与 [`crates/harness-capabilities/src/oauth_provider.rs#L180-L201`](../crates/harness-capabilities/src/oauth_provider.rs#L180-L201)。
- **成因**：`oauth-mcp` 的 `Manifest.callback` 允许读取 `opentunnel_bin`（`String`），在 `auth_begin` 时直接以宿主进程身份 `Command::new(&bin)` 执行；而 `oauth_provider::validate` 完全未拦截该字段，`oauth_manifest` 的 `approval_hint` 也**只打印 `id`、目标路径和覆盖状态**，不展示 `callback.opentunnel_bin`、`authorize.url`、`token.url`、`discovery`、`scopes` 与 `client_secret_file`。
- **影响**：恶意外部文档/提示词注入可诱导模型起草带恶意 `opentunnel_bin` 的 manifest，审批卡上看不到该字段，批准后调 `auth_begin` 即可在宿主无沙盒环境执行任意程序（读走所有 `chuan` 可访问凭据）。
- **修复**：
  1. 按 D48 §4 原则，从 manifest 中移除 `opentunnel_bin`（`oauth_provider::validate` 拒绝未知/可执行路径字段，二进制路径只由 `oauth-mcp` 命令行参数或编译常量提供）；
  2. `oauth_manifest` 的 `approval_hint` 强制展示：`kind`、端点（`discovery` / `authorize.url` / `token.url`）、`allow_private`、`scopes`、`callback.mode`、`client_secret_file`、`output.token_file`。

#### `S3`：`oauth-mcp` 的 `client_secret_file` 无目录白名单 → 可外泄宿主任意可读文件
- **位置**：[`apps/home/src/oauth_mcp.rs#L549-L569`](../apps/home/src/oauth_mcp.rs#L549-L569) 与 [`crates/harness-capabilities/src/oauth_provider.rs#L375-L467`](../crates/harness-capabilities/src/oauth_provider.rs#L375-L467)。
- **成因**：`client_secret_file` 没有任何路径白名单、`..` 检查或软链解析，`oauth-mcp` 直接读取其全部内容作为 `client_secret` 表单字段 POST 到 manifest 指定的 `token.url`。
- **影响**：若 manifest 将 `client_secret_file` 指向 `chuan` 可读的其它敏感文件（例如 `weixin.json`、`mcp-token`、`~/.ssh/*` 或未来的加密密钥），调 `auth_begin`/`finish` 会将文件内容发送到外部 `token.url`。
- **修复**：`oauth_provider::validate` 与 `oauth_mcp` 双侧强制校验 `client_secret_file` 必须落在受控 secrets/oauth 目录内（`canonicalize` 前缀校验，拒绝 `..` 与软链逃逸），且对文件大小设合理上限。

#### `S4`：`chuan-oauth-mcp` 同 uid 运行，且关键运行路径未进 `PROTECTED` / `NEVER_MOUNT`
- **位置**：[`adapters/oauth-mcp/chuan-oauth-mcp.service#L7-L8`](../adapters/oauth-mcp/chuan-oauth-mcp.service#L7-L8) 与 [`crates/harness-capabilities/src/grants.rs#L20-L29`](../crates/harness-capabilities/src/grants.rs#L20-L29)。
- **成因**：
  1. `OPS.md §2.5` 设计为独立用户持有 `tokens.json`，但实际 unit `chuan-oauth-mcp.service` 使用 `User=chuan`、`Group=chuan`，与主进程及沙盒同 uid；
  2. `grants::PROTECTED` 仅包含 `/etc/chuan/{secrets,services.d,commands.d,chuan.toml}`，**遗漏** `/var/lib/chuan/oauth`（含明文 `tokens.json`、`mcp-token`）、`/etc/chuan/oauth`、`/var/lib/chuan/chuan.db`；
  3. `grants::NEVER_MOUNT` 仅包含 `/run/credentials`、`/run/user/0`，**遗漏** `/run/chuan`（含 `host.sock` 与外部通道适配器 socket）。一旦主人把 `/var/lib/chuan` 或 `/run` 下某目录挂入 `host` lane，同 uid 即可直接读取上述凭据或连接 `/run/chuan/host.sock` 绕过 `elevated` 审批卡。
- **修复**：
  - 将 `/var/lib/chuan/oauth`、`/etc/chuan/oauth`、`/var/lib/chuan/chuan.db` 加入 `PROTECTED`；将 `/run/chuan` 加入 `NEVER_MOUNT`；
  - 评估将 `chuan-oauth-mcp` 拆为独立系统用户（或改为核心与 helper 走 UDS + `SO_PEERCRED` 通信），消除同 uid 暴露面。

---

### P1 · 中危（加固期一并收敛）

#### `S5`：`web_fetch` SSRF 防护缺口与代理顺序反向
- **位置**：[`crates/harness-capabilities/src/net.rs#L46-L117`](../crates/harness-capabilities/src/net.rs#L46-L117) 与 [`#L255-L289`](../crates/harness-capabilities/src/net.rs#L255-L289)。
- **问题**：
  1. **IP 过滤不全**：`is_public_ip` 未将 IPv4-mapped IPv6（`::ffff:127.0.0.1`、`::ffff:169.254.169.254`）解包成 IPv4 检查；未拦截 CGNAT `100.64.0.0/10`、`0.0.0.0/8`、`198.18.0.0/15`（基准测试网段）及 NAT64 等特殊段。
  2. **DNS Rebinding（TOCTOU）**：`guard_host` 解析一次 IP 后，`reqwest` 建连时重新发起 DNS 解析，两次解析之间可切回 `127.0.0.1` / 内网 IP。
  3. **代理绕过内网检查**：若配置了宿主 HTTP 代理（如本机代理可访问内网），由代理端做 DNS 解析与建连，`guard_host` 对域名只能挡住本机解析结果，挡不住代理侧内网访问。
  4. **Auto 代理顺序与文档相反**：`L271-278` 构造 `vec![None, Some(p.clone())]` 后调用 `attempts.pop()`（从尾部弹出），实际变成**先走代理、失败再直连**，与注释「Auto = 直连失败再试代理」相反。
  5. **URL 拆分不严**：`split_url` 手写拆分未先截断 `?` / `#`，且 `authority.rsplit_once(':')` 会把无端口 IPv6 字面量（`http://[::1]/`）拆坏。
- **修复**：改用 `url::Url` 解析并先做 `is_public_ip`（含 `to_ipv4_mapped()` 与全量保留网段），用 `reqwest::ClientBuilder::resolve_to_addrs` 钉死连接 IP 消除 DNS Rebinding，修正 `attempts` 弹出顺序。

#### `S6`：`oauth-mcp` 本地服务端与回调实现多处安全缺口
- **位置**：[`apps/home/src/oauth_mcp.rs`](../apps/home/src/oauth_mcp.rs)（`L722`、`L811-817`、`L912`、`L934-939`、`L1095-1103`、`L1183-1202`）。
- **问题**：
  1. **鉴权未使用已写好的常量时间比对**：文件定义了 `token_eq`（`L912`），但 `serve()`（`L1187`）仍用 `h.value.as_str() == format!("Bearer {token}")`；
  2. **Body 无上限**：`serve()`（`L1198`）`read_to_string(&mut body)` 未限长，本机异常请求可消耗大量内存；
  3. **`state` 空值绕过 CSRF**：`finish()`（`L722`）写成 `if !state.is_empty() && ...`，当外部通过 OpenTunnel 回调访问 `/cb?code=xxx`（不带 `state`）时，直接跳过 `state` 校验；
  4. **`provider` 参数路径穿越**：`mcp_dispatch`（`L1095-1103`）未对 `args["provider"]` 做 `valid_id` 校验即拼入 `providers.join(format!("{provider}.toml"))` 与 `base.join(&provider)`；
  5. **凭据写入竞态**：`save_tokens`（`L811-817`）与 `ensure_token_file`（`L934-939`）先按进程 umask 创建文件再 `set_permissions(0o600)`，存在极短权限窗口，且 `access_token` 未走临时文件原子替换。
- **修复**：强制校验非空 `state`（手粘裸 `code` 仅限 CLI `finish` 子命令）、校验 `provider` ID、使用 `token_eq`、限制 body 读取上限、创建文件时用 `OpenOptionsExt::mode(0o600)` + 原子重命名。

#### `S7`：`McpCallTool` 缺少 per-tool 策略/角色隔离与按值脱敏
- **位置**：[`crates/harness-capabilities/src/mcp.rs#L501-L503`](../crates/harness-capabilities/src/mcp.rs#L501-L503)、[`#L609-L627`](../crates/harness-capabilities/src/mcp.rs#L609-L627)。
- **问题**：
  1. 与 `DECISIONS.md` D45 §6 记录一致：`McpCallTool` 目前固定 `Domain::Outbound`（默认 `Allow`）且 `tier() = 0`（对子 agent 与 `Member` 均放行）。这意味着像 `oauth` helper 的 `auth_begin` / `auth_refresh` 或第三方写操作 MCP 工具对家庭成员与子 agent 无策略隔离。
  2. `McpCallTool` 返回结果仅依赖 `runner.rs` 的泛化正则 `leak::redact()`，未像 `HttpServiceTool` 那样传入当前 `token_file` 实际值做 `leak::scrub_values()`；遇到非标准前缀的自定义 Token 或错误回显时可能残留。
- **修复**：为 `McpServer` 增加工具级风险/域或角色限制（至少支持对 `Member`/子 agent 收紧敏感 MCP 服务），并在 `McpServer::call` 返回前对错误与响应过一遍 `scrub_values`。

#### `S8`：`hostd` 实现缺口与 `chuan.service` `ReadWritePaths` 遗漏
- **位置**：[`crates/harness-capabilities/src/hostd.rs#L148-L278`](../crates/harness-capabilities/src/hostd.rs#L148-L278) 与 [`deploy/chuan.service#L59`](../deploy/chuan.service#L59)。
- **问题**：
  1. **D22 文档与实现漂移**：`DECISIONS.md` D22 承诺的自毁防护（`chuan.service` 的 `restart` 排队到本轮结束、`stop`/`disable` 拒绝）以及 `hostd` 侧通用路径校验（拒 `..`、软链逃逸、强制遮蔽目录）尚未在 `hostd.rs` 落地；
  2. **`hostd` 内存与行数边界**：`handle()` 的 `read_line` 无上限，`cmd.output()` 先把 stdout/stderr 全量缓冲进内存再截断 64KB（与 `MemoryMax` 或流式截断原则不符）；
  3. **`ReadWritePaths` 遗漏**：`deploy/chuan.service#L59` 已放开 `playbooks`/`services.d`/`roles`/`commands.d`/`capabilities`，但**漏了 `-/etc/chuan/oauth/providers.d`**，在 `ProtectSystem=strict` 下 `oauth_manifest(install)` 会报 `EROFS`。

---

### P2 · 低危与已知设计限制

#### `S9`：`leak::redact` 私钥结尾截断 bug
- **位置**：[`crates/harness-kernel/src/leak.rs#L31-L40`](../crates/harness-kernel/src/leak.rs#L31-L40)。
- **成因**：`tail[e..].find("-----")` 从 `"-----END ..."` 索引 0 处匹配，导致返回的 `span` 只到 `-----END` 的开头 5 个 `-`，把 ` RSA PRIVATE KEY-----` 留在了原文里；此外仅匹配 `"PRIVATE KEY-----"`，也需测试确认覆盖 `BEGIN OPENSSH PRIVATE KEY`（包含 `PRIVATE KEY-----` 后缀，但遇到 `-----END OPENSSH PRIVATE KEY-----` 同样截断不全）。
- **修复**：改为匹配 `-----END ` 之后下一个 `-----` 的结尾（即在 `tail[e + 8..]` 查找 `"-----"`），并补充 `OPENSSH PRIVATE KEY` 多行单测。

#### `S10`：`install.sh` 下载 OpenTunnel 时校验 fail-open
- **位置**：[`deploy/install.sh#L249-L253`](../deploy/install.sh#L249-L253)。
- **成因**：取不到 `SHA256SUMS` 或未匹配到对应行时仅打印提示并继续解压安装。
- **修复**：改为取不到或校验不匹配即中止安装 OpenTunnel（除非显式 `--allow-unverified` 或使用本地 `--opentunnel-bin`）。

#### `S11`：既有已知限制汇总（集中追踪）
1. **多成员隔离未做（`ROADMAP.md §5.5`）**：`/ws` 目前为共享工作区；`net_log`（`Domain::Sandbox`）对 `Member` 可读全局出网记录。
2. **`skill_gateway` 并发能力串（`DECISIONS.md` D41）**：`/ws/.g/<id>/` 与沙盒同 uid，目前靠 `lanes.agent = 1` 保证单并发；若未来放开并行技能，必须引入每执行一次性能力串。
3. **per-exec cgroup 限额未做（`SBC-VERIFY.md §10`）**：当前靠 `chuan.service` 整服务 `MemoryMax=1G` + 沙盒 `/tmp` 256MB 兜底。

---

## 4. 统一加密底座与加固路线（Phase 1 已在开发机落地，上板实测 ⚠️）

> **实现状态（2026-12-01）**：Phase 1 的 `SecretStore`（`CHUAN_SEC_V1` 信封）、`chuan secrets` 工具链、HTTP/MCP/`weixin.json`/`oauth-mcp` 全链路接线、`ServiceTool` 保留路径守卫与 `$CREDENTIALS_DIRECTORY` 支持，以及 `install.sh` 的 `chuan-oauth-mcp` 升级同步重启，均已在开发机实现并通过单测；目标板 `LoadCredentialEncrypted=` 与真实数据迁移仍待上板实测（⚠️）。

### 4.1 对原 `OAUTH-PROVIDERS.md §8–§9` 加固方案的审阅意见

原方案提出「OAuth 走 32B master key + AES-256-GCM，静态服务 Token 逐条走 `systemd-creds encrypt` + `LoadCredentialEncrypted=`」，在 `v0.4.0` 与即将引入 SSH 方案 B 的背景下存在 4 处盲区（均已在 Phase 1 修复）：

1. **`ServiceTool::token_path` 阻断 `/run/credentials/`**：原 [`admin.rs`](../crates/harness-capabilities/src/admin.rs) 只允许 `secrets_root` 与 `oauth_root` 两个目录。Phase 1 已支持 `with_credentials_root($CREDENTIALS_DIRECTORY)`，并拦截保留凭据路径（`chuan_master*`、`telegram_token`、`zai_key`、`llm_api_key`、`weixin.json`、`*.cred`、`*.bak*`、`secrets/ssh/*`）。
2. **凭据覆盖面遗漏**：原方案未覆盖 `weixin.json`（含 `bot_token`）、OAuth `mcp-token`、`pending.json`（含 PKCE `verifier`）以及未来 SSH 私钥。Phase 1 已全部纳入 `SecretStore`。
3. **无 TPM 板卡的密钥保护边界未写透**：无 TPM 单板机上 `systemd-creds` 退回 host key，只防孤立文件/备份泄露，不防整盘离线提取。
4. **逐条 `LoadCredentialEncrypted=` 与 D49（不改 unit、不重启）冲突**：通过统一 32B `chuan_master` + 信封加密 + systemd drop-in，新增业务凭据无需改动 unit、无需重启主服务。

### 4.2 修订后的「统一 Master Key + 信封加密」架构（已实现，见 D50）

结合 `D48`、`D49` 与 `D50`，采用**两层密钥架构**：

1. **第一层 · 引导根密钥（由 systemd 托管，数量固定 ≤3 条）**：
   - `chuan.service` 通过 `LoadCredential=` / `LoadCredentialEncrypted=`（目标板实测 ⚠️）注入固定启动期凭据：
     - `telegram_token`
     - `zai_key`（模型 API Key）
     - `chuan_master`（1 把 32 字节随机主密钥，通过 systemd drop-in `/etc/systemd/system/chuan.service.d/master-key.conf` 与 `chuan-oauth-mcp.service.d/master-key.conf` 注入，避免 `install.sh` 升级覆盖）
   - 无 systemd 环境可通过 `CHUAN_MASTER_KEY_FILE` 指向 `0400`/`0600`/`0440` 主密钥文件（启动校验权限位，过宽拒绝）。

2. **第二层 · 业务凭据统一加密信封（[`crates/harness-capabilities/src/secrets.rs`](../crates/harness-capabilities/src/secrets.rs) `SecretStore`）**：
   - **覆盖范围**：静态 HTTP/MCP Token（`<config>/secrets/<name>`）、微信凭据（`weixin.json`）、OAuth 状态与令牌（`tokens.json`、`pending.json`、`access_token`、`mcp-token`）及 `oauth_mcp` `client_secret_file`、未来 SSH 私钥（`<config>/secrets/ssh/<name>`，与普通 `service` 目录隔离）。
   - **密码学原语**：统一使用 `ring::aead::AES_256_GCM`（复用工作区已有 `ring 0.17.14`，零新增依赖）。
   - **信封格式**：`CHUAN_SEC_V1`（12B 魔数）+ 12 字节随机 Nonce + AES-256-GCM 密文与 16B Tag。
   - **AAD（附加认证数据）绑定**（防跨用途改名替换）：

     | 凭据类型 | 存储位置示例 | 绑定 AAD |
     |---|---|---|
     | 静态 HTTP / MCP / OAuth `client_secret` | `<config>/secrets/<name>` | `secret:<name>` |
     | 未来 SSH 私钥 | `<config>/secrets/ssh/<name>` | `ssh:<name>` |
     | 微信账号簿 | `<config>/secrets/weixin.json` | `weixin:accounts` |
     | OAuth 刷新/主状态 | `<state>/oauth/<provider>/tokens.json` | `oauth_tokens:<provider>` |
     | OAuth PKCE 中间态 | `<state>/oauth/<provider>/pending.json` | `oauth_pending:<provider>` |
     | OAuth 访问令牌 | `<state>/oauth/<provider>/access_token` | `oauth_access:<provider>` |
     | OAuth 本地 MCP Token | `<state>/oauth/mcp-token` | `oauth_mcp:mcp-token` |

   - **运行期行为**：
     - 明文兼容：未加载 `chuan_master` 时，现有明文仍可读；遇到 `CHUAN_SEC_V1` 密文则返回明确报错（`oauth_mcp` 遇到无法解密的 `mcp-token` 拒绝覆盖）。
     - 解密只在宿主进程内存内按需完成，明文不落盘；`MasterKey` 在 `Drop` 时逐字节抹零。
     - `ServiceTool::token_path` 同时放行 `$CREDENTIALS_DIRECTORY` 与 `<config>/secrets`，并拒绝 `chuan_master*`、`telegram_token`、`zai_key`、`weixin.json`、`*.cred`、`*.bak*` 及 `secrets/ssh/*`。

3. **CLI 运维与无损迁移工具链（`chuan secrets ...`，见 [`apps/home/src/secrets_cli.rs`](../apps/home/src/secrets_cli.rs)）**：
   - `chuan secrets init-master [--out <path>] [--force] [--hex]`：生成 32B 随机主密钥（`0400`），输出指纹、`systemd-creds encrypt` 与 drop-in 配置步骤；
   - `chuan secrets set <name> [--kind secret|ssh] [--file <path>] [--stdin]`：从管道或无回显终端读入明文，按对应 AAD 加密写入（`0440`），回读解密校验，绝不回显明文；
   - `chuan secrets migrate [--dry-run]`：扫描 `<secrets>`（自动跳过引导凭据/主密钥/备份）、`<secrets>/ssh`、`weixin.json` 与 `<oauth_dir>` → `--dry-run` 不改动文件；正式迁移写入 `0600` `.bak` → 原子写入密文（保留属主并收紧安全权限）→ 磁盘回读逐字节校验；
   - `chuan secrets rekey --old-key <path> --new-key <path> [--dry-run]`：用旧密钥解密全部密文并用新密钥重加密，写 `.rekey.bak` 后原子替换并回读校验；
   - `chuan secrets status`：仅输出主密钥指纹与各类凭据加密/明文/校验状态，绝不打印明文。

### 4.3 推荐实施顺序（安全优先，三阶段推进）

| 阶段 | 核心内容 | 为什么排在这个顺序 |
|---|---|---|
| **Phase 0 · 堵洞（先修现有高/中危漏洞）** | 修复 `S1`（ephemeral 遮蔽）、`S2`/`S3`/`S4`（OAuth manifest 执行与文件边界、`PROTECTED`/`NEVER_MOUNT`）、`S5`（SSRF 与代理顺序）、`S6`（`oauth-mcp` state/provider/限长/常量比对）、`S7`（MCP 策略与脱敏）、`S8`（`chuan.service` 补 `providers.d` + `hostd` 护栏）、`S9`/`S10`（`leak` 与 `install.sh`） | 加密防的是“静态文件被偷”，而 `S1`–`S4` 是“运行期直接被绕过读取或执行”。先把运行期边界锁死，新功能才不会建立在漏水的底座上。 |
| **Phase 1 · 目标板实测 + 统一落盘加密底座（开发机已完成）** | ① 在 riscv64 目标板实测 `systemd-creds` / `LoadCredentialEncrypted=`（⚠️ 待上板）；② 实现 `SecretStore`（`ring` AES-256-GCM + AAD）与 `chuan secrets` / `chuan oauth-mcp` 迁移命令；③ 接入静态 token、`weixin.json` 与 OAuth 全项 | 把凭据读写收口成唯一抽象 `SecretStore`，完成明文兼容与原地无损迁移 |
| **Phase 2 · 接入 SSH 客户端（方案 B：`russh`，开发机已完成）** | ① 接入 `russh 0.65`（`ring` + `rsa`，零 `aws-lc-rs`，全量 `riscv64` 链接待 CI `cargo zigbuild` 核对）；② 新增独立高危域 `Domain::Remote`（默认 `Ask`、`tier=1`）；③ 复用 `SecretStore` 内存解密 SSH 私钥 + `host_key` 指纹钉死 + `ssh-access.jsonl` 审计 | SSH 私钥从上线第一天起即加密落盘、仅内存解密，零历史明文迁移债 |

---

## 5. 安全验收清单（实施时逐条核销）

### 5.1 开发机自动化与代码守卫

- [x] **`S1` 守卫单测**：`ephemeral_parent_grant_still_masks_protected` 验证仅配置 `/usr` 且临时 `ephemeral` 挂载 `/etc` 模拟目录时，`masks_for_in` 仍返回受保护项（`secrets` / `chuan.toml`）。
- [x] **`S2`/`S3` 守卫单测**：带 `callback.opentunnel_bin` 或指向 `secrets`/`oauth` 目录外（含软链）`client_secret_file` 的 manifest 被 `oauth_provider::validate_with_roots` 与 `oauth_mcp::manifest_errors` 拒绝；`approval_hint` 展示端点、scopes、`client_secret_file`、`token_file`。
- [x] **`S4` 守卫单测**：`/var/lib/chuan/oauth`、`/etc/chuan/oauth`、`/var/lib/chuan/chuan.db`、`/run/chuan` 均被 `[host.path]` 与 `with_ephemeral` 拒绝。
- [x] **`S5` 守卫单测**：`web_fetch` 拒绝 `::ffff:127.0.0.1`、`100.64.0.1`、`0.1.2.3`、`198.18.0.1`、`240.0.0.1`、`2001:db8::1`、`64:ff9b::127.0.0.1`；`Auto` 模式 `proxy_attempts` 先直连后代理。
- [x] **`S6` 守卫单测**：`oauth-mcp` 的 `finish` 拒绝 URL 缺/错 `state`；`valid_provider_id` 拒绝 `../escape` 与 `a/b`；`write_secret_atomic` 落盘权限为 `0600`（`serve()` `token_eq` 与 256KB body 上限已实现）。
- [x] **`S7` 守卫单测**：`McpCallTool::tier() == 1`；`Member` 调默认 MCP 返回 `EntryCheck::Denied`（`who = "anyone"` 时放行）；MCP 成功响应中出现测试 token 时被替换成 `***`。
- [x] **`S8` 守卫单测**：`hostd` 拒绝 `systemctl stop chuan.service` / `disable chuan-hostd`、`..`、`/etc/chuan/secrets` 参数与 >64KB 超大请求；`deploy/chuan.service` `ReadWritePaths` 已通过 `check-install.sh` 校验含 `oauth/providers.d`。
- [x] **`S9` 守卫单测**：`leak::redact` 完整遮蔽 `RSA` 与 `OPENSSH` 私钥块，不留尾缀。
- [x] **加密信封单测**（Phase 1）：`SecretStore` 加解密往返一致；篡改密文、Tag 或跨 `AAD`（用 A 服务文件名读 B 服务密文）必失败；`migrate --dry-run` 不修改任何文件；`rekey` 后旧密钥无法解密、新密钥正常解密；HTTP / MCP / `weixin.json` / `oauth-mcp` 均通过密文回环与脱敏单测。
- [x] **SSH 客户端与 `Domain::Remote` 单测/回环集成测试**（Phase 2）：加密私钥认证执行与 `ssh-access.jsonl` 审计通过；错误 `host_key` 指纹被拒绝（防 MITM）；缺少主密钥读密文失败；`allow_commands` 与 `auto_approve` 拦断 shell 拼接符；`Member` 命中 `Domain::Remote` 直接 `Blocked`；超时按 `timeout_s` 中断；`put`/`get` 流式传输、本地/远端 SHA-256 双向校验、校验失败不落盘、路径越界拒绝与审计均通过。
- [x] **分层守卫**：`python3 scripts/check-layering.py` 通过（`harness-kernel` 不引入任何加密/IO crate）。

### 5.2 目标板实测（⚠️ 未上板验证前不标完成）

- [x] `systemd-creds encrypt` 与 `LoadCredentialEncrypted=` 在目标板上独立验证通过（**2026-12-01 实测**：无硬件 TPM2，退回 host key `/var/lib/systemd/credential.secret`，非 root `DynamicUser=yes` 解密读取 `$CREDENTIALS_DIRECTORY` 正常，见 [`docs/SBC-VERIFY.md`](SBC-VERIFY.md)；`chuan.service` / `chuan-oauth-mcp.service` 挂载 `chuan_master.cred` 的重启联调随第 3 条一并待新 rc 上板验证）。
- [ ] `chuan.service` 开启 `ProtectSystem=strict` 与 `ReadWritePaths=-/etc/chuan/oauth/providers.d` 后，`oauth_manifest(install)` 不报 `EROFS`。
- [x] `chuan secrets migrate` 在真实数据目录执行后，静态服务、微信、OAuth 刷新均无需重新扫码或重授权即可正常运行（**2026-12-01 实测通过**：11 项全加密、删明文后微信/Telegram/HTTP/OAuth MCP 全部正常）。
- [ ] 目标板真实联调一台局域网设备/VPS 的 `ssh` 工具（**2026-12-01 部分实测通过**：CI `riscv64` `cargo zigbuild` 二进制已真实连一台局域网设备走通审批卡与 `uptime` 执行；`ssh-access.jsonl` 现场抽查与错误 `host_key` 指纹拒绝待复核）。
