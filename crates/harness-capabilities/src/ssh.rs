//! 远端运维（SSH 客户端，Phase 2：`russh` + `SecretStore` + `Domain::Remote`）。
//!
//! 硬规则（见 `docs/SECURITY.md §4.3` 与 D51）：
//! 1. 私钥加密存在 `<secrets>/ssh/<name>`（`CHUAN_SEC_V1`，AAD=`ssh:<name>`），只在宿主内存解密并即用即零；
//! 2. 强制固定服务器公钥指纹 `host_key`（`"SHA256:..."`），`check_server_key` 严格常量时间校验，防 MITM；
//! 3. 属于高危域 `Domain::Remote`（默认 `Ask`、`tier = 1`），仅 `auto_approve` 内无 shell 元字符的精确只读命令可免审（仅对 Owner）；
//! 4. 所有执行均限流/限时/限输出，写入 `<state>/ssh-access.jsonl` 审计日志，stdout/stderr 过 `leak::redact`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use harness_kernel::{
    Block, Domain, EffectClass, ErrorCode, Tool, ToolCtx, ToolError, ToolOutput, ToolSpec,
};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, decode_secret_key};
use russh::{ChannelMsg, Disconnect, client};
use sha2::{Digest, Sha256};

use crate::secrets::{SecretStore, hex_encode};

pub const DEFAULT_SSH_PORT: u16 = 22;
pub const DEFAULT_TIMEOUT_S: u64 = 30;
pub const MAX_TIMEOUT_S: u64 = 300;
const CONNECT_TIMEOUT_S: u64 = 15;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_COMMAND_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug)]
pub struct SshHost {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub key_file: PathBuf,
    pub host_key: String,
    pub timeout_s: u64,
    pub allow_commands: Vec<String>,
    pub auto_approve: Vec<String>,
    pub secrets: SecretStore,
}

impl SshHost {
    pub fn default_timeout_s(&self) -> u64 {
        let t = if self.timeout_s == 0 {
            DEFAULT_TIMEOUT_S
        } else {
            self.timeout_s
        };
        t.clamp(1, MAX_TIMEOUT_S)
    }

    /// 按需从加密信封解密私钥到内存，解析后立即抹零原始 PEM 缓冲。
    pub fn load_private_key(&self) -> Result<russh::keys::PrivateKey, String> {
        let fname = self
            .key_file
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("SSH 私钥路径不合法：{}", self.key_file.display()))?;
        let aad = SecretStore::aad_ssh(fname);
        let mut raw = self.secrets.read_bytes(&self.key_file, &aad)?;
        let res = match std::str::from_utf8(&raw) {
            Ok(pem) => decode_secret_key(pem, None)
                .map_err(|e| format!("解析 SSH 私钥 {} 失败：{e}", self.key_file.display())),
            Err(e) => Err(format!(
                "SSH 私钥 {} 不是有效 UTF-8：{e}",
                self.key_file.display()
            )),
        };
        zero_bytes(&mut raw);
        res
    }

    pub fn verify_key(&self) -> Result<(), String> {
        self.load_private_key().map(|_| ())
    }
}

fn zero_bytes(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    buf.clear();
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        PathBuf::from(format!(
            "{}/{rest}",
            std::env::var("HOME").unwrap_or_default()
        ))
    } else {
        PathBuf::from(raw)
    }
}

pub fn validate_host_key(fp: &str) -> Result<(), String> {
    let fp = fp.trim();
    let Some(rest) = fp.strip_prefix("SHA256:") else {
        return Err("host_key 必须以 \"SHA256:\" 开头（可用 ssh-keygen -lf 或 ssh-keyscan 获取）".into());
    };
    if rest.len() < 43
        || !rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-'))
    {
        return Err(format!("host_key 指纹格式不合法：{fp}"));
    }
    Ok(())
}

pub fn validate_key_path(raw: &str, secrets_root: &Path) -> Result<PathBuf, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err("key_file 不能为空或包含 NUL".into());
    }
    if raw.contains("..") {
        return Err("key_file 不允许包含 ..".into());
    }
    let expanded = expand_tilde(raw.trim());
    if !expanded.is_absolute() {
        return Err(format!("key_file 必须是宿主机绝对路径或 ~/ 开头：{raw}"));
    }
    crate::grants::ensure_no_symlink_components(&expanded)?;
    let canon = expanded
        .canonicalize()
        .map_err(|e| format!("读取 SSH 私钥 {raw} 失败：{e}"))?;
    if !canon.is_file() {
        return Err(format!("key_file 不是普通文件：{raw}"));
    }
    let ssh_dir = secrets_root.join("ssh");
    let ssh_canon = ssh_dir
        .canonicalize()
        .map_err(|e| format!("SSH 凭据目录 {} 不可用：{e}", ssh_dir.display()))?;
    if !canon.starts_with(&ssh_canon) {
        return Err(format!(
            "SSH 私钥必须放在 {} 下（先用 `chuan secrets set <name> --kind ssh` 录入）",
            ssh_dir.display()
        ));
    }
    let fname = canon
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname.ends_with(".bak")
        || fname.ends_with(".cred")
        || fname.contains(".bak.")
        || fname.contains(".tmp-")
    {
        return Err(format!("不能使用备份或临时文件作为 key_file：{raw}"));
    }
    Ok(canon)
}

pub fn validate_command(cmd: &str) -> Result<String, String> {
    if cmd.contains('\0') {
        return Err("command 不能包含 NUL 字节".into());
    }
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err("command 不能为空".into());
    }
    if trimmed.len() > MAX_COMMAND_BYTES {
        return Err(format!(
            "command 过长（{} 字节，上限 {MAX_COMMAND_BYTES}）",
            trimmed.len()
        ));
    }
    Ok(trimmed.to_owned())
}

fn has_shell_meta(cmd: &str) -> bool {
    cmd.chars()
        .any(|c| matches!(c, ';' | '&' | '|' | '`' | '$' | '>' | '<' | '\n' | '\r' | '\0'))
}

pub fn command_allowed(cmd: &str, allow_commands: &[String]) -> bool {
    if allow_commands.is_empty() {
        return true;
    }
    if has_shell_meta(cmd) {
        return false;
    }
    allow_commands.iter().any(|entry| {
        let e = entry.trim();
        if e.is_empty() {
            return false;
        }
        if cmd == e {
            return true;
        }
        cmd.strip_prefix(e)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    })
}

pub fn is_auto_approved(cmd: &str, auto_approve: &[String]) -> bool {
    if has_shell_meta(cmd) {
        return false;
    }
    auto_approve.iter().any(|entry| {
        let e = entry.trim();
        !e.is_empty() && e == cmd
    })
}

fn fp_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct PinnedKeyHandler {
    expected_fp: String,
    observed_fp: Arc<Mutex<Option<String>>>,
}

impl client::Handler for PinnedKeyHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let actual = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        let matched = fp_eq(self.expected_fp.trim(), &actual);
        *self.observed_fp.lock().unwrap() = Some(actual);
        Ok(matched)
    }
}

#[derive(Debug)]
struct ExecResult {
    exit_code: Option<u32>,
    stdout: String,
    stderr: String,
    truncated: bool,
}

pub struct SshTool {
    hosts: RwLock<BTreeMap<String, SshHost>>,
    secrets: RwLock<SecretStore>,
    log: PathBuf,
}

impl SshTool {
    pub fn new(hosts: Vec<SshHost>, log: impl Into<PathBuf>) -> Arc<Self> {
        let map = hosts.into_iter().map(|h| (h.name.clone(), h)).collect();
        Arc::new(Self {
            hosts: RwLock::new(map),
            secrets: RwLock::new(SecretStore::plaintext_only()),
            log: log.into(),
        })
    }

    pub fn set_secrets(&self, secrets: SecretStore) {
        *self.secrets.write().unwrap() = secrets.clone();
        for h in self.hosts.write().unwrap().values_mut() {
            h.secrets = secrets.clone();
        }
    }

    pub fn upsert(&self, mut host: SshHost) {
        if !host.secrets.has_key() {
            host.secrets = self.secrets.read().unwrap().clone();
        }
        self.hosts.write().unwrap().insert(host.name.clone(), host);
    }

    pub fn remove(&self, name: &str) -> bool {
        self.hosts.write().unwrap().remove(name).is_some()
    }

    pub fn names(&self) -> Vec<String> {
        self.hosts.read().unwrap().keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<SshHost> {
        self.hosts.read().unwrap().get(name).cloned()
    }

    fn list_text(&self) -> String {
        let hosts = self.hosts.read().unwrap();
        if hosts.is_empty() {
            return "尚未配置 SSH 主机（通过 `service(action=\"add\", kind=\"ssh\", ...)` 添加）".into();
        }
        let mut out = String::new();
        for (name, h) in hosts.iter() {
            out.push_str(&format!(
                "- {name}: {}@{}:{} | host_key={} | timeout={}s",
                h.user,
                h.host,
                h.port,
                h.host_key,
                h.default_timeout_s()
            ));
            if !h.allow_commands.is_empty() {
                out.push_str(&format!(" | allow_commands={}条", h.allow_commands.len()));
            }
            if !h.auto_approve.is_empty() {
                out.push_str(&format!(" | auto_approve={}条", h.auto_approve.len()));
            }
            out.push('\n');
        }
        out
    }

    fn append_audit(
        &self,
        host: &SshHost,
        cmd: &str,
        status: &str,
        exit_code: Option<u32>,
        stdout_bytes: usize,
        stderr_bytes: usize,
        ms: i64,
        error: Option<&str>,
    ) {
        let cmd_sha256 = hex_encode(&Sha256::digest(cmd.as_bytes()));
        let preview = harness_kernel::leak::redact(&cmd.chars().take(160).collect::<String>()).0;
        let rec = serde_json::json!({
            "at": now_ms(),
            "host_name": host.name,
            "target": format!("{}@{}:{}", host.user, host.host, host.port),
            "cmd_preview": preview,
            "cmd_sha256": cmd_sha256,
            "exit_code": exit_code,
            "stdout_bytes": stdout_bytes,
            "stderr_bytes": stderr_bytes,
            "ms": ms,
            "status": status,
            "error": error.map(|e| harness_kernel::leak::redact(e).0),
        });
        crate::net::append_log(&self.log, &rec.to_string());
    }

    async fn exec_remote(
        &self,
        host: &SshHost,
        cmd: &str,
        timeout_s: u64,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ExecResult, ToolError> {
        let started = Instant::now();
        let key = match host.load_private_key() {
            Ok(k) => k,
            Err(e) => {
                self.append_audit(
                    host,
                    cmd,
                    "key_error",
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&e),
                );
                return Err(ToolError::new(ErrorCode::Unavailable, e, false));
            }
        };

        let mut cfg = client::Config::default();
        cfg.inactivity_timeout = Some(Duration::from_secs(timeout_s.saturating_add(15)));
        let cfg = Arc::new(cfg);

        let observed_fp = Arc::new(Mutex::new(None));
        let handler = PinnedKeyHandler {
            expected_fp: host.host_key.clone(),
            observed_fp: Arc::clone(&observed_fp),
        };
        let addr = (host.host.as_str(), host.port);
        let connect_fut = client::connect(cfg, addr, handler);
        let mut session = match tokio::time::timeout(Duration::from_secs(CONNECT_TIMEOUT_S), connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let observed = observed_fp.lock().unwrap().clone();
                let msg = match observed {
                    Some(fp) if !fp_eq(host.host_key.trim(), &fp) => format!(
                        "SSH 主机公钥指纹不匹配（期望 {}，实际 {}），已拒绝连接（防 MITM）",
                        host.host_key, fp
                    ),
                    _ => format!("SSH 连接 {}@{}:{} 失败：{e}", host.user, host.host, host.port),
                };
                self.append_audit(
                    host,
                    cmd,
                    "connect_error",
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&msg),
                );
                return Err(ToolError::new(ErrorCode::Unavailable, msg, true));
            }
            Err(_) => {
                let msg = format!(
                    "SSH 连接 {}@{}:{} 超时（>{CONNECT_TIMEOUT_S}s）",
                    host.user, host.host, host.port
                );
                self.append_audit(
                    host,
                    cmd,
                    "connect_timeout",
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&msg),
                );
                return Err(ToolError::new(ErrorCode::Unavailable, msg, true));
            }
        };

        let rsa_hash = if matches!(key.algorithm(), russh::keys::Algorithm::Rsa { .. }) {
            session
                .best_supported_rsa_hash()
                .await
                .ok()
                .flatten()
                .flatten()
        } else {
            None
        };
        let auth_res = session
            .authenticate_publickey(&host.user, PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash))
            .await;
        match auth_res {
            Ok(res) if res.success() => {}
            Ok(_) => {
                let msg = format!("SSH 公钥认证被拒绝（{}@{}）", host.user, host.host);
                let _ = session
                    .disconnect(Disconnect::ByApplication, "auth failed", "en")
                    .await;
                self.append_audit(
                    host,
                    cmd,
                    "auth_failed",
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&msg),
                );
                return Err(ToolError::new(ErrorCode::Unavailable, msg, false));
            }
            Err(e) => {
                let msg = format!("SSH 认证通信失败：{e}");
                self.append_audit(
                    host,
                    cmd,
                    "auth_error",
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&msg),
                );
                return Err(ToolError::new(ErrorCode::Unavailable, msg, true));
            }
        }

        let mut channel = match session.channel_open_session().await {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("SSH 打开会话通道失败：{e}");
                let _ = session
                    .disconnect(Disconnect::ByApplication, "open failed", "en")
                    .await;
                self.append_audit(
                    host,
                    cmd,
                    "channel_error",
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&msg),
                );
                return Err(ToolError::new(ErrorCode::Unavailable, msg, true));
            }
        };
        if let Err(e) = channel.exec(true, cmd.as_bytes()).await {
            let msg = format!("SSH 执行请求失败：{e}");
            let _ = channel.close().await;
            let _ = session
                .disconnect(Disconnect::ByApplication, "exec failed", "en")
                .await;
            self.append_audit(
                host,
                cmd,
                "exec_error",
                None,
                0,
                0,
                started.elapsed().as_millis() as i64,
                Some(&msg),
            );
            return Err(ToolError::new(ErrorCode::Unavailable, msg, true));
        }

        let mut stdout_buf: Vec<u8> = Vec::new();
        let mut stderr_buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut exit_code: Option<u32> = None;

        let deadline = tokio::time::sleep(Duration::from_secs(timeout_s));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => {
                    let msg = format!("SSH 命令执行超时（>{timeout_s}s）");
                    let _ = channel.close().await;
                    let _ = session
                        .disconnect(Disconnect::ByApplication, "timeout", "en")
                        .await;
                    self.append_audit(
                        host,
                        cmd,
                        "timeout",
                        exit_code,
                        stdout_buf.len(),
                        stderr_buf.len(),
                        started.elapsed().as_millis() as i64,
                        Some(&msg),
                    );
                    return Err(ToolError::new(ErrorCode::Unavailable, msg, true));
                }
                _ = cancel.cancelled() => {
                    let msg = "SSH 命令已取消";
                    let _ = channel.close().await;
                    let _ = session
                        .disconnect(Disconnect::ByApplication, "cancelled", "en")
                        .await;
                    self.append_audit(
                        host,
                        cmd,
                        "cancelled",
                        exit_code,
                        stdout_buf.len(),
                        stderr_buf.len(),
                        started.elapsed().as_millis() as i64,
                        Some(msg),
                    );
                    return Err(ToolError::new(ErrorCode::Unavailable, msg, false));
                }
                msg = channel.wait() => {
                    match msg {
                        Some(ChannelMsg::Data { data }) => {
                            append_capped(&mut stdout_buf, &data, MAX_OUTPUT_BYTES, &mut truncated);
                        }
                        Some(ChannelMsg::ExtendedData { ext, data }) if ext == 1 => {
                            append_capped(&mut stderr_buf, &data, MAX_OUTPUT_BYTES, &mut truncated);
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            exit_code = Some(exit_status);
                        }
                        Some(ChannelMsg::Eof | ChannelMsg::Close) | None => break,
                        _ => {}
                    }
                }
            }
        }

        let _ = channel.close().await;
        let _ = session
            .disconnect(Disconnect::ByApplication, "done", "en")
            .await;

        let stdout = harness_kernel::leak::redact(&String::from_utf8_lossy(&stdout_buf)).0;
        let stderr = harness_kernel::leak::redact(&String::from_utf8_lossy(&stderr_buf)).0;
        self.append_audit(
            host,
            cmd,
            "ok",
            exit_code,
            stdout_buf.len(),
            stderr_buf.len(),
            started.elapsed().as_millis() as i64,
            None,
        );

        Ok(ExecResult {
            exit_code,
            stdout,
            stderr,
            truncated,
        })
    }
}

fn append_capped(dst: &mut Vec<u8>, chunk: &[u8], cap: usize, truncated: &mut bool) {
    let remain = cap.saturating_sub(dst.len());
    if remain == 0 {
        if !chunk.is_empty() {
            *truncated = true;
        }
        return;
    }
    let take = remain.min(chunk.len());
    dst.extend_from_slice(&chunk[..take]);
    if take < chunk.len() {
        *truncated = true;
    }
}

#[async_trait]
impl Tool for SshTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ssh".into(),
            description: "在已授权的远端主机（SBC/VPS）上通过 SSH 执行运维命令（私钥由宿主加密保管，远端公钥指纹固定；成员账号不可用，默认每次需确认；接入新主机请先取 `playbook(\"service\")` 再调 `service(action=\"add\", kind=\"ssh\", ...)`）"
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["exec", "list"],
                        "description": "exec=执行命令（默认）；list=列出已配置的远端主机及约束"
                    },
                    "host": {
                        "type": "string",
                        "description": "已配置的 SSH 主机名（如 node-a）"
                    },
                    "command": {
                        "type": "string",
                        "description": "要在远端执行的命令"
                    },
                    "timeout_s": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 300,
                        "description": "本次命令超时秒数（可选，默认用主机配置 30s，最大 300s）"
                    },
                    "_approval": {
                        "type": "object",
                        "description": "审批卡上给非程序员看的解释字段（非独立工具）；触发审批时必填",
                        "properties": {
                            "why": { "type": "string", "description": "一句人话：要在远端执行什么、为什么需要" },
                            "impact": { "type": "string", "description": "影响面：只读 / 写文件 / 装软件 / 改配置" }
                        },
                        "required": ["why", "impact"]
                    }
                }
            }),
        }
    }

    fn effect(&self) -> EffectClass {
        EffectClass::External
    }

    fn domain(&self) -> Domain {
        Domain::Remote
    }

    fn tier(&self) -> u8 {
        1
    }

    fn skip_approval(&self, args: &serde_json::Value) -> bool {
        let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("exec");
        if action == "list" {
            return true;
        }
        if action != "exec" {
            return false;
        }
        let Some(host_name) = args.get("host").and_then(|v| v.as_str()) else {
            return false;
        };
        let Some(cmd_raw) = args.get("command").and_then(|v| v.as_str()) else {
            return false;
        };
        let Ok(cmd) = validate_command(cmd_raw) else {
            return false;
        };
        let Some(host) = self.get(host_name) else {
            return false;
        };
        command_allowed(&cmd, &host.allow_commands) && is_auto_approved(&cmd, &host.auto_approve)
    }

    fn approval_hint(&self, args: &serde_json::Value) -> Option<String> {
        let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("exec");
        if action == "list" {
            return None;
        }
        let host_name = args.get("host").and_then(|v| v.as_str()).unwrap_or("<未填>");
        let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("<未填>");
        let mut out = match self.get(host_name) {
            Some(h) => {
                let t = args
                    .get("timeout_s")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.clamp(1, MAX_TIMEOUT_S))
                    .unwrap_or_else(|| h.default_timeout_s());
                let mut s = format!(
                    "主机：{}（{}@{}:{}）\n主机指纹：{}\n命令：{}\n超时：{}s",
                    h.name,
                    h.user,
                    h.host,
                    h.port,
                    h.host_key,
                    cmd.trim(),
                    t
                );
                if let Ok(clean) = validate_command(cmd) {
                    if !command_allowed(&clean, &h.allow_commands) {
                        s.push_str("\n⚠️ 该命令不在主机的 allow_commands 白名单内，执行会被拒绝");
                    }
                }
                s
            }
            None => format!(
                "主机：{host_name}（未配置）\n命令：{}\n⚠️ 未找到该主机配置，执行会失败",
                cmd.trim()
            ),
        };
        if cmd.contains('\0') {
            out.push_str("\n⚠️ 命令包含非法字节");
        }
        Some(out)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("exec");
        match action {
            "list" => Ok(ToolOutput {
                content: vec![Block::Paragraph(self.list_text())],
                doc_writes: Vec::new(),
                artifacts: Vec::new(),
            }),
            "exec" => {
                let host_name = args
                    .get("host")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| ToolError::new(ErrorCode::InvalidArgs, "需要 host", false))?;
                let cmd_raw = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::new(ErrorCode::InvalidArgs, "需要 command", false))?;
                let cmd = validate_command(cmd_raw)
                    .map_err(|e| ToolError::new(ErrorCode::InvalidArgs, e, false))?;
                let host = self.get(host_name).ok_or_else(|| {
                    ToolError::new(
                        ErrorCode::NotFound,
                        format!(
                            "没有这个 SSH 主机：{host_name}（可用：{}）",
                            if self.names().is_empty() {
                                "无".to_owned()
                            } else {
                                self.names().join("、")
                            }
                        ),
                        false,
                    )
                })?;
                if !command_allowed(&cmd, &host.allow_commands) {
                    self.append_audit(
                        &host,
                        &cmd,
                        "command_denied",
                        None,
                        0,
                        0,
                        0,
                        Some("不在 allow_commands 白名单内或含 shell 控制符"),
                    );
                    return Err(ToolError::new(
                        ErrorCode::InvalidArgs,
                        format!(
                            "命令 `{cmd}` 被主机 `{}` 的 allow_commands 白名单拒绝（或包含 shell 拼接符）",
                            host.name
                        ),
                        false,
                    ));
                }
                let timeout_s = args
                    .get("timeout_s")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.clamp(1, MAX_TIMEOUT_S))
                    .unwrap_or_else(|| host.default_timeout_s());

                let res = self
                    .exec_remote(&host, &cmd, timeout_s, ctx.cancel.clone())
                    .await?;
                let mut text = format!(
                    "exit={}\n",
                    res.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".into())
                );
                if !res.stdout.is_empty() {
                    text.push_str("--- stdout ---\n");
                    text.push_str(&res.stdout);
                    if !res.stdout.ends_with('\n') {
                        text.push('\n');
                    }
                }
                if !res.stderr.is_empty() {
                    text.push_str("--- stderr ---\n");
                    text.push_str(&res.stderr);
                    if !res.stderr.ends_with('\n') {
                        text.push('\n');
                    }
                }
                if res.truncated {
                    text.push_str("[输出已截断]\n");
                }
                Ok(ToolOutput {
                    content: vec![Block::Code { lang: None, text }],
                    doc_writes: Vec::new(),
                    artifacts: Vec::new(),
                })
            }
            other => Err(ToolError::new(
                ErrorCode::InvalidArgs,
                format!("未知 action：{other}（支持 exec / list）"),
                false,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_and_key_path_validation() {
        assert!(validate_host_key("SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").is_ok());
        assert!(validate_host_key("SHA256:abc").is_err());
        assert!(validate_host_key("MD5:aa:bb").is_err());

        let dir = tempfile::tempdir().unwrap();
        let secrets = dir.path().join("secrets");
        let ssh_dir = secrets.join("ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let good = ssh_dir.join("node-a");
        std::fs::write(&good, "key").unwrap();
        assert!(validate_key_path(&good.to_string_lossy(), &secrets).is_ok());

        let top = secrets.join("api_token");
        std::fs::write(&top, "tok").unwrap();
        assert!(validate_key_path(&top.to_string_lossy(), &secrets).is_err());

        let bak = ssh_dir.join("node-a.bak");
        std::fs::write(&bak, "bak").unwrap();
        assert!(validate_key_path(&bak.to_string_lossy(), &secrets).is_err());

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside");
            std::fs::write(&outside, "k").unwrap();
            let link = ssh_dir.join("link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(validate_key_path(&link.to_string_lossy(), &secrets).is_err());
        }
    }

    #[test]
    fn allow_commands_and_auto_approve_block_shell_chaining() {
        let allow = vec!["uptime".to_owned(), "systemctl status".to_owned()];
        assert!(command_allowed("uptime", &allow));
        assert!(command_allowed("systemctl status nginx", &allow));
        assert!(!command_allowed("systemctl stop nginx", &allow));
        assert!(!command_allowed("uptime; id", &allow));
        assert!(!command_allowed("uptime && id", &allow));
        assert!(!command_allowed("uptime | cat", &allow));
        assert!(!command_allowed("uptime$(id)", &allow));
        assert!(!command_allowed("uptime_fake", &allow));

        let auto = vec!["uptime".to_owned(), "df -h".to_owned()];
        assert!(is_auto_approved("uptime", &auto));
        assert!(is_auto_approved("df -h", &auto));
        assert!(!is_auto_approved("df -h /var", &auto));
        assert!(!is_auto_approved("uptime && id", &auto));
    }
}
