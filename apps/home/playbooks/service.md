接入外部服务与远端 SSH 主机（`service`：`http` / `mcp` / `ssh`）

适用：接一个 HTTP API、MCP 服务，或远端 SSH 主机（SBC/VPS）。

- 如需把有鉴权的 HTTP 服务**暴露给技能脚本**：继续改读 `playbook("service-gateway")`；
- 如需走 **OAuth 2.0 / PKCE 授权流**：改读 `playbook("oauth-provider")`；
- 普通静态凭据的 `http` / `mcp` 与远端 `ssh` 主机，全部按本文走。

---

## 0. 分工与安全边界（三类共用）

- **主人只负责凭据**：用 `sudo chuan secrets set` 把令牌或私钥加密写进 `/etc/chuan/secrets/`（会自动由主密钥 `CHUAN_SEC_V1` 加密并设好权限）；**不要**把密码、token、私钥发到聊天或写入 `/ws`；
- **agent 负责写服务定义与试调**：调用 `service(action="add", ...)` 弹出审批卡，主人批准后立刻热生效并写入 `/etc/chuan/services.d/<name>.toml`（**不改 `chuan.toml`，也不用重启 `chuan`**）；
- 凭据在宿主侧读取与注入，永不进上下文、不进日志、不进沙盒。

---

## 1. 静态凭据 HTTP 服务（`kind = "http"`）

先向主人确认三项：`base`（`https://api.example.com`）、鉴权位置（`header` / `query` / `body` 模板）、以及常用接口路径；**不要猜路径**。

1. 让主人在宿主录入加密凭据（无回显）：
   ```bash
   sudo chuan secrets set <name> --config /etc/chuan/chuan.toml
   ```
   （需 Basic Auth 时先将 `base64("user:password")` 经标准输入传入；文件落到 `/etc/chuan/secrets/<name>`，权限 `0440 root:chuan`。）
2. 你调用注册（会弹审批卡）：
   ```
   service(action="add", kind="http", name="<name>",
           base="https://api.example.com",
           token_file="/etc/chuan/secrets/<name>",
           header="Authorization: Bearer {token}",
           _approval={why="接入 <name> HTTP 服务", impact="改自身配置"})
   ```
3. 试调一条只读接口验证连通性：`http(service="<name>", method="GET", path="/...")`。

---

## 2. 静态凭据 MCP 服务（`kind = "mcp"`）

1. 无鉴权的公开/本地端点可省略 `token_file`；需要 Bearer Token 时先让主人执行：
   ```bash
   sudo chuan secrets set <name> --config /etc/chuan/chuan.toml
   ```
2. 注册并当场握手（若握手失败会返回具体原因，配置不会写入，按原因改参数再试即可）：
   ```
   service(action="add", kind="mcp", name="<name>",
           base="https://mcp.example.com/mcp",
           token_file="/etc/chuan/secrets/<name>",
           _approval={why="接入 <name> MCP 服务", impact="改自身配置"})
   ```
   （OAuth 类 MCP 服务必须先授权再注册，改走 `playbook("oauth-provider")`。）

---

## 3. 远端 SSH 主机（`kind = "ssh"`）

核心约束：**禁止跳过主机公钥校验**（必须固定远端 `SHA256:...` 指纹），私钥必须加密存放在 `/etc/chuan/secrets/ssh/<name>`；`ssh` 属于 `remote` 域，成员账号不可用，主人默认每条命令逐条审批。

### 第一步：主人准备专用密钥并固定指纹（宿主完成；你只给步骤）

建议为每台受管主机生成单独的无口令 Ed25519 密钥，方便随时从远端 `authorized_keys` 撤销：

```bash
umask 077
ssh-keygen -t ed25519 -N "" -C "chuan-ops" -f /tmp/<name>_ed25519
ssh-copy-id -i /tmp/<name>_ed25519.pub ops@192.0.2.10

# 加密录入 /etc/chuan/secrets/ssh/<name>（目录 0750 / 文件 0440 root:chuan）并销毁临时明文
sudo chuan secrets set <name> --kind ssh --config /etc/chuan/chuan.toml < /tmp/<name>_ed25519
shred -u /tmp/<name>_ed25519
rm -f /tmp/<name>_ed25519.pub

# 获取远端主机指纹（建议与控制台核对）
ssh-keyscan -t ed25519 192.0.2.10 2>/dev/null | ssh-keygen -lf -
```

### 第二步：agent 注册并首连验证（会弹审批卡）

向主人拿齐 `host`、`port`（默认 22）、`user`、`host_key`（`SHA256:...`），再调用：

```
service(action="add", kind="ssh", name="<name>",
        host="192.0.2.10", port=22, user="ops",
        key_file="/etc/chuan/secrets/ssh/<name>",
        host_key="SHA256:...",
        allow_commands=["uptime", "systemctl status"],
        _approval={why="接入远端 SSH 主机 <name>", impact="改自身配置"})
```

- **权限收敛建议**：初期先填 `allow_commands` 限制命令前缀；`auto_approve` **保持默认空列表**，只有主人明确指定高频只读巡检命令时才可加入精确匹配（禁止 shell 拼接符 `;` `|` `&` `$` `>` `<`）。
- 批准后会立即解密校验私钥并热生效；随后发只读探活测试：
  `ssh(host="<name>", command="uptime", _approval={why="验证 <name> SSH 连通性", impact="只读"})`。

---

## 4. 查看、回滚与常见排错

- 列出已登记服务与 SSH 主机：`service(action="list")`（`ssh(action="list")` 只列 SSH）；
- 删除或回滚上次配置：`service(action="remove" | "rollback", name="<name>", _approval={...})`；

| 现象 | 原因与处理 |
|---|---|
| `Permission denied` / `读不到凭据` | 目录应 `0750 root:chuan`，凭据文件应 `0440 root:chuan`；推荐重跑 `chuan secrets set` 或 `install.sh` 校正 |
| `不能使用该密钥路径`（SSH） | `key_file` 必须位于 `<secrets>/ssh/` 内，且不能指向 `.bak` 或软链逃逸 |
| `主机指纹不匹配`（SSH） | 目标主机密钥已变化或疑似中间人，先核对真实指纹再确认是否更新 `host_key` |
| `该主机需要先录入加密私钥并启用主密钥` | 检查是否执行过 `chuan secrets set <name> --kind ssh` 以及单元是否挂载 `LoadCredentialEncrypted=chuan_master:...` |
| 需要改 `chuan.toml` / 重启服务吗 | **不需要**：通过 `service(action="add")` 写入 `services.d/<name>.toml` 即时热生效 |
