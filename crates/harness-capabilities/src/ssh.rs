//! 远端运维（SSH 客户端，Phase 2：`russh` + `SecretStore` + `Domain::Remote`）。
//!
//! 硬规则（见 `docs/SECURITY.md §4.3` 与 D51）：
//! 1. 私钥加密存在 `<secrets>/ssh/<name>`（`CHUAN_SEC_V1`，AAD=`ssh:<name>`），只在宿主内存解密并即用即零；
//! 2. 强制固定服务器公钥指纹 `host_key`（`"SHA256:..."`），`check_server_key` 严格常量时间校验，防 MITM；
//! 3. 属于高危域 `Domain::Remote`（默认 `Ask`、`tier = 1`），仅 `auto_approve` 内无 shell 元字符的精确只读命令可免审（仅对 Owner）；
//! 4. 所有执行均限流/限时/限输出，写入 `<state>/ssh-access.jsonl` 审计日志，stdout/stderr 过 `leak::redact`。
//! 5. `put`/`get` 的传输由框架流式完成（走 exec 通道的 `cat`/`sha256sum`/`mv`），
//!    agent 只提交路径与校验码；本地路径相对 `/ws`，先校验后原子落盘，失败删除临时文件。

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use harness_kernel::{
    Block, Domain, EffectClass, ErrorCode, Tool, ToolCtx, ToolError, ToolOutput, ToolSpec,
};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, decode_secret_key};
use russh::{ChannelMsg, Disconnect, client};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::secrets::{SecretStore, hex_encode};

pub const DEFAULT_SSH_PORT: u16 = 22;
pub const DEFAULT_TIMEOUT_S: u64 = 30;
pub const MAX_TIMEOUT_S: u64 = 300;
const CONNECT_TIMEOUT_S: u64 = 15;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_COMMAND_BYTES: usize = 8 * 1024;
const MAX_TRANSFER_BYTES: u64 = 512 * 1024 * 1024;
const MAX_REMOTE_PATH_BYTES: usize = 2048;
const TRANSFER_CHUNK_BYTES: usize = 32 * 1024;
const REMOTE_STEP_TIMEOUT_S: u64 = 10;

static TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_transfer_seq() -> u64 {
    TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn parse_sha256_arg(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s)
    } else {
        Err(format!(
            "sha256 必须是 64 位十六进制字符串（收到 {} 字符）",
            raw.trim().len()
        ))
    }
}

fn validate_remote_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("remote 不能为空".into());
    }
    if raw.len() > MAX_REMOTE_PATH_BYTES {
        return Err(format!(
            "remote 路径过长（{} 字节，上限 {MAX_REMOTE_PATH_BYTES}）",
            raw.len()
        ));
    }
    if !raw.starts_with('/') {
        return Err(format!("remote 必须是远端绝对路径（以 / 开头）：{raw}"));
    }
    if raw == "/" || raw.ends_with('/') {
        return Err(format!("remote 必须是文件路径，不能是目录：{raw}"));
    }
    if raw
        .chars()
        .any(|c| c == '\0' || c == '\r' || c == '\n' || c.is_control())
    {
        return Err("remote 路径不能包含控制字符或换行".into());
    }
    if raw.split('/').any(|part| part == ".." || part == ".") {
        return Err("remote 路径不能包含 . 或 .. 组件".into());
    }
    Ok(raw.to_owned())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn remote_temp_path(remote: &str) -> String {
    let (dir, _) = remote.rsplit_once('/').unwrap_or(("", remote));
    let dir = if dir.is_empty() { "/" } else { dir };
    let name = format!(
        ".chuan-tmp-{}-{}-{}",
        std::process::id(),
        now_nanos(),
        next_transfer_seq()
    );
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn workspace_temp_path(final_path: &Path) -> PathBuf {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(
        ".chuan-tmp-{}-{}-{}",
        std::process::id(),
        now_nanos(),
        next_transfer_seq()
    ))
}

fn validate_local_rel(rel: &str, what: &str) -> Result<(), String> {
    if rel.trim().is_empty() {
        return Err(format!("{what} 不能为空"));
    }
    if rel.contains('\0') {
        return Err(format!("{what} 不能包含 NUL 字节"));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!(
            "{what} 必须是相对 /ws 的路径（不能以 / 开头）：{rel}"
        ));
    }
    if p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!("{what} 不能包含 .. 或根路径：{rel}"));
    }
    Ok(())
}

/// 解析 `put` 的本地源路径：必须在当前工作区 `/ws` 内，且是普通文件。
fn resolve_workspace_source(root: &str, rel: &str) -> Result<PathBuf, String> {
    validate_local_rel(rel, "local")?;
    let rootp = Path::new(root)
        .canonicalize()
        .map_err(|e| format!("workspace 不可用：{e}"))?;
    let full = rootp.join(rel);
    let canon = full
        .canonicalize()
        .map_err(|e| format!("读不到本地文件 /ws/{rel}：{e}"))?;
    if !canon.starts_with(&rootp) {
        return Err(format!("local 越出 /ws：{rel}"));
    }
    let meta = std::fs::metadata(&canon).map_err(|e| format!("读不到本地文件 /ws/{rel}：{e}"))?;
    if !meta.is_file() {
        return Err(format!("local 不是普通文件：{rel}"));
    }
    Ok(canon)
}

/// 解析 `get` 的本地目标路径：必须在当前工作区 `/ws` 内；拒绝已有的软链组件。
fn resolve_workspace_dest(root: &str, rel: &str) -> Result<PathBuf, String> {
    validate_local_rel(rel, "local")?;
    let rel_path = Path::new(rel);
    if rel_path.file_name().is_none() {
        return Err(format!("local 必须是文件路径：{rel}"));
    }
    let rootp = Path::new(root)
        .canonicalize()
        .map_err(|e| format!("workspace 不可用：{e}"))?;
    // 先逐段确认现有路径里没有软链，避免 create_dir_all 跟着软链建到 /ws 外。
    let mut cur = rootp.clone();
    for comp in rel_path.components() {
        let Component::Normal(name) = comp else {
            return Err(format!("local 路径不合法：{rel}"));
        };
        cur.push(name);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!("local 路径不允许经过符号链接：{rel}"));
            }
        }
    }
    let full = rootp.join(rel_path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
        let canon_parent = parent
            .canonicalize()
            .map_err(|e| format!("workspace 目录不可用：{e}"))?;
        if !canon_parent.starts_with(&rootp) {
            return Err(format!("local 越出 /ws：{rel}"));
        }
    }
    if full.exists() && !full.is_file() {
        return Err(format!("local 已存在且不是普通文件：{rel}"));
    }
    Ok(full)
}

async fn hash_file_sha256(path: &Path) -> Result<(u64, String), String> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("读不到本地文件 {}：{e}", path.display()))?;
    if meta.len() > MAX_TRANSFER_BYTES {
        return Err(format!(
            "本地文件过大（{} 字节，上限 {} MB）",
            meta.len(),
            MAX_TRANSFER_BYTES / 1024 / 1024
        ));
    }
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("打开本地文件 {} 失败：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取本地文件 {} 失败：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_TRANSFER_BYTES {
            return Err(format!(
                "本地文件过大（超过 {} MB 上限）",
                MAX_TRANSFER_BYTES / 1024 / 1024
            ));
        }
        hasher.update(&buf[..n]);
    }
    Ok((total, hex_encode(hasher.finalize().as_slice())))
}

fn clip_for_card(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

enum WaitFail {
    Timeout,
    Cancelled,
}

async fn wait_guard<F: std::future::Future>(
    fut: F,
    deadline: tokio::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<F::Output, WaitFail> {
    tokio::select! {
        v = fut => Ok(v),
        _ = tokio::time::sleep_until(deadline) => Err(WaitFail::Timeout),
        _ = cancel.cancelled() => Err(WaitFail::Cancelled),
    }
}

struct OpFailure {
    status: &'static str,
    message: String,
    retryable: bool,
}

struct TransferOk {
    bytes: u64,
    expected: Option<String>,
    actual: String,
    message: String,
}

struct TransferFail {
    status: &'static str,
    code: ErrorCode,
    message: String,
    retryable: bool,
    bytes: u64,
    expected: Option<String>,
    actual: Option<String>,
}

impl TransferFail {
    fn new(status: &'static str, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retryable: false,
            bytes: 0,
            expected: None,
            actual: None,
        }
    }

    fn with_expected(mut self, expected: Option<String>) -> Self {
        self.expected = expected;
        self
    }

    fn with_actual(mut self, actual: Option<String>) -> Self {
        self.actual = actual;
        self
    }

    fn with_bytes(mut self, bytes: u64) -> Self {
        self.bytes = bytes;
        self
    }

    fn from_op(f: OpFailure, expected: Option<String>) -> Self {
        Self {
            status: f.status,
            code: ErrorCode::Unavailable,
            message: f.message,
            retryable: f.retryable,
            bytes: 0,
            expected,
            actual: None,
        }
    }
}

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
        return Err(
            "host_key 必须以 \"SHA256:\" 开头（可用 ssh-keygen -lf 或 ssh-keyscan 获取）".into(),
        );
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
    cmd.chars().any(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '`' | '$' | '>' | '<' | '\n' | '\r' | '\0'
        )
    })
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
            return "尚未配置 SSH 主机（通过 `service(action=\"add\", kind=\"ssh\", ...)` 添加）"
                .into();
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
        let mut session = match Self::connect_authenticated(host, timeout_s).await {
            Ok(s) => s,
            Err(f) => {
                self.append_audit(
                    host,
                    cmd,
                    f.status,
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&f.message),
                );
                return Err(ToolError::new(
                    ErrorCode::Unavailable,
                    f.message,
                    f.retryable,
                ));
            }
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_s);
        let res =
            Self::run_exec_step(&mut session, cmd, timeout_s, deadline, &cancel, "命令执行").await;
        match res {
            Ok(exec) => {
                let _ = session
                    .disconnect(Disconnect::ByApplication, "done", "en")
                    .await;
                self.append_audit(
                    host,
                    cmd,
                    "ok",
                    exec.exit_code,
                    exec.stdout.len(),
                    exec.stderr.len(),
                    started.elapsed().as_millis() as i64,
                    None,
                );
                Ok(exec)
            }
            Err(f) => {
                let _ = session
                    .disconnect(Disconnect::ByApplication, "error", "en")
                    .await;
                self.append_audit(
                    host,
                    cmd,
                    f.status,
                    None,
                    0,
                    0,
                    started.elapsed().as_millis() as i64,
                    Some(&f.message),
                );
                Err(ToolError::new(
                    ErrorCode::Unavailable,
                    f.message,
                    f.retryable,
                ))
            }
        }
    }

    async fn connect_authenticated(
        host: &SshHost,
        timeout_s: u64,
    ) -> Result<client::Handle<PinnedKeyHandler>, OpFailure> {
        let key = host.load_private_key().map_err(|e| OpFailure {
            status: "key_error",
            message: e,
            retryable: false,
        })?;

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
        let mut session =
            match tokio::time::timeout(Duration::from_secs(CONNECT_TIMEOUT_S), connect_fut).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let observed = observed_fp.lock().unwrap().clone();
                    let message = match observed {
                        Some(fp) if !fp_eq(host.host_key.trim(), &fp) => format!(
                            "SSH 主机公钥指纹不匹配（期望 {}，实际 {}），已拒绝连接（防 MITM）",
                            host.host_key, fp
                        ),
                        _ => format!(
                            "SSH 连接 {}@{}:{} 失败：{e}",
                            host.user, host.host, host.port
                        ),
                    };
                    return Err(OpFailure {
                        status: "connect_error",
                        message,
                        retryable: true,
                    });
                }
                Err(_) => {
                    return Err(OpFailure {
                        status: "connect_timeout",
                        message: format!(
                            "SSH 连接 {}@{}:{} 超时（>{CONNECT_TIMEOUT_S}s）",
                            host.user, host.host, host.port
                        ),
                        retryable: true,
                    });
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
            .authenticate_publickey(
                &host.user,
                PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash),
            )
            .await;
        match auth_res {
            Ok(res) if res.success() => {}
            Ok(_) => {
                let message = format!("SSH 公钥认证被拒绝（{}@{}）", host.user, host.host);
                let _ = session
                    .disconnect(Disconnect::ByApplication, "auth failed", "en")
                    .await;
                return Err(OpFailure {
                    status: "auth_failed",
                    message,
                    retryable: false,
                });
            }
            Err(e) => {
                let message = format!("SSH 认证通信失败：{e}");
                return Err(OpFailure {
                    status: "auth_error",
                    message,
                    retryable: true,
                });
            }
        }
        Ok(session)
    }

    async fn run_exec_step(
        session: &mut client::Handle<PinnedKeyHandler>,
        cmd: &str,
        timeout_s: u64,
        deadline: tokio::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
        doing: &str,
    ) -> Result<ExecResult, OpFailure> {
        let mut channel = match wait_guard(session.channel_open_session(), deadline, cancel).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                return Err(OpFailure {
                    status: "channel_error",
                    message: format!("SSH 打开会话通道失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => return Err(timeout_op(doing, timeout_s)),
            Err(WaitFail::Cancelled) => return Err(cancelled_op(doing)),
        };
        match wait_guard(channel.exec(true, cmd.as_bytes()), deadline, cancel).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = channel.close().await;
                return Err(OpFailure {
                    status: "exec_error",
                    message: format!("SSH 执行请求失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => {
                let _ = channel.close().await;
                return Err(timeout_op(doing, timeout_s));
            }
            Err(WaitFail::Cancelled) => {
                let _ = channel.close().await;
                return Err(cancelled_op(doing));
            }
        }

        let mut stdout_buf: Vec<u8> = Vec::new();
        let mut stderr_buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut exit_code: Option<u32> = None;
        loop {
            match wait_guard(channel.wait(), deadline, cancel).await {
                Ok(Some(ChannelMsg::Data { data })) => {
                    append_capped(&mut stdout_buf, &data, MAX_OUTPUT_BYTES, &mut truncated);
                }
                Ok(Some(ChannelMsg::ExtendedData { ext, data })) if ext == 1 => {
                    append_capped(&mut stderr_buf, &data, MAX_OUTPUT_BYTES, &mut truncated);
                }
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) => {
                    exit_code = Some(exit_status);
                }
                // 远端常见的顺序是 Eof → ExitStatus → Close：EOF 不代表结束。
                // 只有拿到 exit-status 后的 EOF，或真正的 Close，才结束循环。
                Ok(Some(ChannelMsg::Eof)) => {
                    if exit_code.is_some() {
                        break;
                    }
                }
                Ok(Some(ChannelMsg::Close)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(WaitFail::Timeout) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    return Err(timeout_op(doing, timeout_s));
                }
                Err(WaitFail::Cancelled) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    return Err(cancelled_op(doing));
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
        let stdout = harness_kernel::leak::redact(&String::from_utf8_lossy(&stdout_buf)).0;
        let stderr = harness_kernel::leak::redact(&String::from_utf8_lossy(&stderr_buf)).0;
        Ok(ExecResult {
            exit_code,
            stdout,
            stderr,
            truncated,
        })
    }

    async fn remote_sha256(
        session: &mut client::Handle<PinnedKeyHandler>,
        remote: &str,
        timeout_s: u64,
        deadline: tokio::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<String, OpFailure> {
        let cmd = format!("sh -c 'sha256sum \"$1\"' sh {}", shell_quote(remote));
        let res =
            Self::run_exec_step(session, &cmd, timeout_s, deadline, cancel, "命令执行").await?;
        if res.exit_code != Some(0) {
            return Err(OpFailure {
                status: "remote_hash_error",
                message: format!(
                    "远端 sha256sum 失败（exit={}）：{}",
                    exit_label(res.exit_code),
                    res.stderr.trim()
                ),
                retryable: false,
            });
        }
        let first = res.stdout.split_whitespace().next().unwrap_or("");
        parse_sha256_arg(first).map_err(|_| OpFailure {
            status: "remote_hash_error",
            message: format!(
                "远端 sha256sum 输出无法解析：{}",
                clip_for_card(res.stdout.trim(), 200)
            ),
            retryable: false,
        })
    }

    async fn cleanup_remote_temp(session: &mut client::Handle<PinnedKeyHandler>, tmp: &str) {
        let cmd = format!("sh -c 'rm -f \"$1\"' sh {}", shell_quote(tmp));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(REMOTE_STEP_TIMEOUT_S);
        let cancel = tokio_util::sync::CancellationToken::new();
        let _ = Self::run_exec_step(
            session,
            &cmd,
            REMOTE_STEP_TIMEOUT_S,
            deadline,
            &cancel,
            "清理",
        )
        .await;
    }

    async fn upload_stream(
        session: &mut client::Handle<PinnedKeyHandler>,
        local_path: &Path,
        remote_tmp: &str,
        timeout_s: u64,
        deadline: tokio::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(u64, String), OpFailure> {
        let mut file = tokio::fs::File::open(local_path)
            .await
            .map_err(|e| OpFailure {
                status: "local_error",
                message: format!("打开本地文件 {} 失败：{e}", local_path.display()),
                retryable: false,
            })?;
        let mut channel = match wait_guard(session.channel_open_session(), deadline, cancel).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                return Err(OpFailure {
                    status: "channel_error",
                    message: format!("SSH 打开会话通道失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => return Err(timeout_op("传输", timeout_s)),
            Err(WaitFail::Cancelled) => return Err(cancelled_op("传输")),
        };
        let cmd = format!(
            "sh -c 'umask 077; cat > \"$1\"' sh {}",
            shell_quote(remote_tmp)
        );
        match wait_guard(channel.exec(true, cmd.as_bytes()), deadline, cancel).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = channel.close().await;
                return Err(OpFailure {
                    status: "exec_error",
                    message: format!("SSH 执行请求失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => {
                let _ = channel.close().await;
                return Err(timeout_op("传输", timeout_s));
            }
            Err(WaitFail::Cancelled) => {
                let _ = channel.close().await;
                return Err(cancelled_op("传输"));
            }
        }

        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];
        loop {
            let n = match wait_guard(file.read(&mut buf), deadline, cancel).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    let _ = channel.close().await;
                    return Err(OpFailure {
                        status: "local_error",
                        message: format!("读取本地文件失败：{e}"),
                        retryable: false,
                    });
                }
                Err(WaitFail::Timeout) => {
                    let _ = channel.close().await;
                    return Err(timeout_op("传输", timeout_s));
                }
                Err(WaitFail::Cancelled) => {
                    let _ = channel.close().await;
                    return Err(cancelled_op("传输"));
                }
            };
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_TRANSFER_BYTES {
                let _ = channel.close().await;
                return Err(OpFailure {
                    status: "too_large",
                    message: format!("本地文件超过 {} MB 上限", MAX_TRANSFER_BYTES / 1024 / 1024),
                    retryable: false,
                });
            }
            hasher.update(&buf[..n]);
            match wait_guard(channel.data_bytes(buf[..n].to_vec()), deadline, cancel).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = channel.close().await;
                    return Err(OpFailure {
                        status: "upload_error",
                        message: format!("SSH 发送数据失败：{e}"),
                        retryable: true,
                    });
                }
                Err(WaitFail::Timeout) => {
                    let _ = channel.close().await;
                    return Err(timeout_op("传输", timeout_s));
                }
                Err(WaitFail::Cancelled) => {
                    let _ = channel.close().await;
                    return Err(cancelled_op("传输"));
                }
            }
        }
        match wait_guard(channel.eof(), deadline, cancel).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = channel.close().await;
                return Err(OpFailure {
                    status: "upload_error",
                    message: format!("SSH 结束发送失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => {
                let _ = channel.close().await;
                return Err(timeout_op("传输", timeout_s));
            }
            Err(WaitFail::Cancelled) => {
                let _ = channel.close().await;
                return Err(cancelled_op("传输"));
            }
        }

        let mut stderr_buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut exit_code: Option<u32> = None;
        loop {
            match wait_guard(channel.wait(), deadline, cancel).await {
                Ok(Some(ChannelMsg::ExtendedData { ext, data })) if ext == 1 => {
                    append_capped(&mut stderr_buf, &data, MAX_OUTPUT_BYTES, &mut truncated);
                }
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) => {
                    exit_code = Some(exit_status);
                }
                // 远端常见的顺序是 Eof → ExitStatus → Close：EOF 不代表结束。
                // 只有拿到 exit-status 后的 EOF，或真正的 Close，才结束循环。
                Ok(Some(ChannelMsg::Eof)) => {
                    if exit_code.is_some() {
                        break;
                    }
                }
                Ok(Some(ChannelMsg::Close)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(WaitFail::Timeout) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    return Err(timeout_op("传输", timeout_s));
                }
                Err(WaitFail::Cancelled) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    return Err(cancelled_op("传输"));
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
        if exit_code != Some(0) {
            let stderr = harness_kernel::leak::redact(&String::from_utf8_lossy(&stderr_buf)).0;
            return Err(OpFailure {
                status: "upload_error",
                message: format!(
                    "远端写入临时文件失败（exit={}）：{}",
                    exit_label(exit_code),
                    stderr.trim()
                ),
                retryable: false,
            });
        }
        Ok((total, hex_encode(hasher.finalize().as_slice())))
    }

    async fn download_stream(
        session: &mut client::Handle<PinnedKeyHandler>,
        remote: &str,
        tmp_path: &Path,
        timeout_s: u64,
        deadline: tokio::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(u64, String), OpFailure> {
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }
        let mut out = opts.open(tmp_path).await.map_err(|e| OpFailure {
            status: "local_error",
            message: format!("创建临时文件 {} 失败：{e}", tmp_path.display()),
            retryable: false,
        })?;
        let mut channel = match wait_guard(session.channel_open_session(), deadline, cancel).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                return Err(OpFailure {
                    status: "channel_error",
                    message: format!("SSH 打开会话通道失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => return Err(timeout_op("传输", timeout_s)),
            Err(WaitFail::Cancelled) => return Err(cancelled_op("传输")),
        };
        let cmd = format!("sh -c 'cat \"$1\"' sh {}", shell_quote(remote));
        match wait_guard(channel.exec(true, cmd.as_bytes()), deadline, cancel).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = channel.close().await;
                return Err(OpFailure {
                    status: "exec_error",
                    message: format!("SSH 执行请求失败：{e}"),
                    retryable: true,
                });
            }
            Err(WaitFail::Timeout) => {
                let _ = channel.close().await;
                return Err(timeout_op("传输", timeout_s));
            }
            Err(WaitFail::Cancelled) => {
                let _ = channel.close().await;
                return Err(cancelled_op("传输"));
            }
        }

        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut stderr_buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut exit_code: Option<u32> = None;
        loop {
            match wait_guard(channel.wait(), deadline, cancel).await {
                Ok(Some(ChannelMsg::Data { data })) => {
                    total += data.len() as u64;
                    if total > MAX_TRANSFER_BYTES {
                        let _ = channel.close().await;
                        return Err(OpFailure {
                            status: "too_large",
                            message: format!(
                                "远端文件超过 {} MB 上限",
                                MAX_TRANSFER_BYTES / 1024 / 1024
                            ),
                            retryable: false,
                        });
                    }
                    hasher.update(&data);
                    if let Err(e) = out.write_all(&data).await {
                        let _ = channel.close().await;
                        return Err(OpFailure {
                            status: "local_error",
                            message: format!("写入临时文件失败：{e}"),
                            retryable: false,
                        });
                    }
                }
                Ok(Some(ChannelMsg::ExtendedData { ext, data })) if ext == 1 => {
                    append_capped(&mut stderr_buf, &data, MAX_OUTPUT_BYTES, &mut truncated);
                }
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) => {
                    exit_code = Some(exit_status);
                }
                // 远端常见的顺序是 Eof → ExitStatus → Close：EOF 不代表结束。
                // 只有拿到 exit-status 后的 EOF，或真正的 Close，才结束循环。
                Ok(Some(ChannelMsg::Eof)) => {
                    if exit_code.is_some() {
                        break;
                    }
                }
                Ok(Some(ChannelMsg::Close)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(WaitFail::Timeout) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    return Err(timeout_op("传输", timeout_s));
                }
                Err(WaitFail::Cancelled) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    return Err(cancelled_op("传输"));
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
        if let Err(e) = out.flush().await {
            return Err(OpFailure {
                status: "local_error",
                message: format!("刷新临时文件失败：{e}"),
                retryable: false,
            });
        }
        drop(out);
        if exit_code != Some(0) {
            let stderr = harness_kernel::leak::redact(&String::from_utf8_lossy(&stderr_buf)).0;
            return Err(OpFailure {
                status: "download_error",
                message: format!(
                    "远端读取失败（exit={}）：{}",
                    exit_label(exit_code),
                    stderr.trim()
                ),
                retryable: false,
            });
        }
        Ok((total, hex_encode(hasher.finalize().as_slice())))
    }

    #[allow(clippy::too_many_arguments)]
    fn append_transfer_audit(
        &self,
        host: &SshHost,
        action: &str,
        local: &str,
        remote: &str,
        bytes: u64,
        expected_sha256: Option<&str>,
        actual_sha256: Option<&str>,
        status: &str,
        error: Option<&str>,
        ms: i64,
    ) {
        let rec = serde_json::json!({
            "at": now_ms(),
            "action": action,
            "host_name": host.name,
            "target": format!("{}@{}:{}", host.user, host.host, host.port),
            "local": local,
            "remote": remote,
            "bytes": bytes,
            "expected_sha256": expected_sha256,
            "actual_sha256": actual_sha256,
            "ms": ms,
            "status": status,
            "error": error.map(|e| harness_kernel::leak::redact(e).0),
        });
        crate::net::append_log(&self.log, &rec.to_string());
    }

    async fn handle_transfer(
        &self,
        action: &str,
        args: &serde_json::Value,
        ctx: &ToolCtx<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        let local = args.get("local").and_then(|v| v.as_str()).unwrap_or("");
        let remote = args.get("remote").and_then(|v| v.as_str()).unwrap_or("");
        let host_name = args
            .get("host")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ToolError::new(ErrorCode::InvalidArgs, "需要 host", false))?;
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
        let res = match action {
            "put" => self.put_inner(&host, args, ctx).await,
            "get" => self.get_inner(&host, args, ctx).await,
            _ => unreachable!("only put/get reach handle_transfer"),
        };
        match res {
            Ok(ok) => {
                self.append_transfer_audit(
                    &host,
                    action,
                    local,
                    remote,
                    ok.bytes,
                    ok.expected.as_deref(),
                    Some(&ok.actual),
                    "ok",
                    None,
                    started.elapsed().as_millis() as i64,
                );
                Ok(ToolOutput {
                    content: vec![Block::Paragraph(ok.message)],
                    doc_writes: Vec::new(),
                    artifacts: Vec::new(),
                })
            }
            Err(f) => {
                self.append_transfer_audit(
                    &host,
                    action,
                    local,
                    remote,
                    f.bytes,
                    f.expected.as_deref(),
                    f.actual.as_deref(),
                    f.status,
                    Some(&f.message),
                    started.elapsed().as_millis() as i64,
                );
                Err(ToolError::new(f.code, f.message, f.retryable))
            }
        }
    }

    async fn put_inner(
        &self,
        host: &SshHost,
        args: &serde_json::Value,
        ctx: &ToolCtx<'_>,
    ) -> Result<TransferOk, TransferFail> {
        let local = args.get("local").and_then(|v| v.as_str()).ok_or_else(|| {
            TransferFail::new(
                "invalid_args",
                ErrorCode::InvalidArgs,
                "put 需要 local（相对 /ws 的源文件路径）",
            )
        })?;
        let remote_raw = args.get("remote").and_then(|v| v.as_str()).ok_or_else(|| {
            TransferFail::new(
                "invalid_args",
                ErrorCode::InvalidArgs,
                "put 需要 remote（远端绝对路径）",
            )
        })?;
        let sha_raw = args
            .get("sha256")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                TransferFail::new(
                    "invalid_args",
                    ErrorCode::InvalidArgs,
                    "put 需要 sha256（本地文件的 SHA-256，64 位十六进制）",
                )
            })?;
        let expected = parse_sha256_arg(sha_raw)
            .map_err(|e| TransferFail::new("invalid_args", ErrorCode::InvalidArgs, e))?;
        let remote = validate_remote_path(remote_raw).map_err(|e| {
            TransferFail::new("invalid_args", ErrorCode::InvalidArgs, e)
                .with_expected(Some(expected.clone()))
        })?;
        let local_path = resolve_workspace_source(&ctx.workspace.root, local).map_err(|e| {
            TransferFail::new("invalid_args", ErrorCode::InvalidArgs, e)
                .with_expected(Some(expected.clone()))
        })?;
        let (bytes, digest) = hash_file_sha256(&local_path).await.map_err(|e| {
            TransferFail::new("local_error", ErrorCode::Unavailable, e)
                .with_expected(Some(expected.clone()))
        })?;
        if digest != expected {
            return Err(TransferFail::new(
                "hash_mismatch",
                ErrorCode::InvalidArgs,
                format!(
                    "本地文件 sha256 与提交值不一致（提交 {expected}，实际 {digest}），已拒绝上传"
                ),
            )
            .with_expected(Some(expected))
            .with_actual(Some(digest))
            .with_bytes(bytes));
        }

        let timeout_s = transfer_timeout(host, args);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_s);
        let mut session = Self::connect_authenticated(host, timeout_s)
            .await
            .map_err(|f| {
                TransferFail::from_op(f, Some(expected.clone()))
                    .with_bytes(bytes)
                    .with_actual(Some(digest.clone()))
            })?;
        let tmp = remote_temp_path(&remote);
        let outcome = async {
            let (sent, local_digest) = match Self::upload_stream(
                &mut session,
                &local_path,
                &tmp,
                timeout_s,
                deadline,
                &ctx.cancel,
            )
            .await
            {
                Ok(v) => v,
                Err(f) => {
                    Self::cleanup_remote_temp(&mut session, &tmp).await;
                    return Err(TransferFail::from_op(f, Some(expected.clone()))
                        .with_bytes(bytes)
                        .with_actual(Some(digest.clone())));
                }
            };
            if local_digest != expected {
                Self::cleanup_remote_temp(&mut session, &tmp).await;
                return Err(TransferFail::new(
                    "local_changed",
                    ErrorCode::Unavailable,
                    format!(
                        "本地文件在传输过程中发生变化（期望 {expected}，实际 {local_digest}），已中止并清理临时文件"
                    ),
                )
                .with_bytes(sent)
                .with_expected(Some(expected.clone()))
                .with_actual(Some(local_digest)));
            }
            let remote_digest = match Self::remote_sha256(
                &mut session,
                &tmp,
                timeout_s,
                deadline,
                &ctx.cancel,
            )
            .await
            {
                Ok(d) => d,
                Err(f) => {
                    Self::cleanup_remote_temp(&mut session, &tmp).await;
                    return Err(TransferFail::from_op(f, Some(expected.clone()))
                        .with_bytes(sent)
                        .with_actual(Some(local_digest.clone())));
                }
            };
            if remote_digest != expected {
                Self::cleanup_remote_temp(&mut session, &tmp).await;
                return Err(TransferFail::new(
                    "hash_mismatch",
                    ErrorCode::Unavailable,
                    format!(
                        "远端校验失败：期望 {expected}，实际 {remote_digest}（已删除临时文件，目标未改动）"
                    ),
                )
                .with_bytes(sent)
                .with_expected(Some(expected.clone()))
                .with_actual(Some(remote_digest)));
            }
            let mv_cmd = format!(
                "sh -c 'mv -f \"$1\" \"$2\"' sh {} {}",
                shell_quote(&tmp),
                shell_quote(&remote)
            );
            match Self::run_exec_step(
                &mut session,
                &mv_cmd,
                timeout_s,
                deadline,
                &ctx.cancel,
                "命令执行",
            )
            .await
            {
                Ok(r) if r.exit_code == Some(0) => {}
                Ok(r) => {
                    Self::cleanup_remote_temp(&mut session, &tmp).await;
                    return Err(TransferFail::new(
                        "mv_error",
                        ErrorCode::Unavailable,
                        format!(
                            "远端替换目标文件失败（exit={}）：{}",
                            exit_label(r.exit_code),
                            r.stderr.trim()
                        ),
                    )
                    .with_bytes(sent)
                    .with_expected(Some(expected.clone()))
                    .with_actual(Some(remote_digest)));
                }
                Err(f) => {
                    Self::cleanup_remote_temp(&mut session, &tmp).await;
                    return Err(TransferFail::from_op(f, Some(expected.clone()))
                        .with_bytes(sent)
                        .with_actual(Some(remote_digest)));
                }
            }
            Ok(TransferOk {
                bytes: sent,
                expected: Some(expected.clone()),
                actual: remote_digest.clone(),
                message: format!(
                    "已上传 /ws/{local} → {}:{remote}（{sent} 字节，sha256 {remote_digest}，校验通过）",
                    host.name
                ),
            })
        }
        .await;
        let _ = session
            .disconnect(Disconnect::ByApplication, "done", "en")
            .await;
        outcome
    }

    async fn get_inner(
        &self,
        host: &SshHost,
        args: &serde_json::Value,
        ctx: &ToolCtx<'_>,
    ) -> Result<TransferOk, TransferFail> {
        let local = args.get("local").and_then(|v| v.as_str()).ok_or_else(|| {
            TransferFail::new(
                "invalid_args",
                ErrorCode::InvalidArgs,
                "get 需要 local（相对 /ws 的目标路径）",
            )
        })?;
        let remote_raw = args.get("remote").and_then(|v| v.as_str()).ok_or_else(|| {
            TransferFail::new(
                "invalid_args",
                ErrorCode::InvalidArgs,
                "get 需要 remote（远端绝对路径）",
            )
        })?;
        let expected = match args
            .get("sha256")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => Some(
                parse_sha256_arg(s)
                    .map_err(|e| TransferFail::new("invalid_args", ErrorCode::InvalidArgs, e))?,
            ),
            None => None,
        };
        let remote = validate_remote_path(remote_raw).map_err(|e| {
            TransferFail::new("invalid_args", ErrorCode::InvalidArgs, e)
                .with_expected(expected.clone())
        })?;
        let final_path = resolve_workspace_dest(&ctx.workspace.root, local).map_err(|e| {
            TransferFail::new("invalid_args", ErrorCode::InvalidArgs, e)
                .with_expected(expected.clone())
        })?;
        let tmp = workspace_temp_path(&final_path);
        let timeout_s = transfer_timeout(host, args);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_s);
        let mut session = Self::connect_authenticated(host, timeout_s)
            .await
            .map_err(|f| TransferFail::from_op(f, expected.clone()))?;
        let outcome = async {
            let remote_digest =
                match Self::remote_sha256(&mut session, &remote, timeout_s, deadline, &ctx.cancel)
                    .await
                {
                    Ok(d) => d,
                    Err(f) => return Err(TransferFail::from_op(f, expected.clone())),
                };
            if let Some(exp) = &expected {
                if exp != &remote_digest {
                    return Err(TransferFail::new(
                        "hash_mismatch",
                        ErrorCode::Unavailable,
                        format!(
                            "远端文件 sha256 与提交值不一致（期望 {exp}，实际 {remote_digest}），已取消下载，未写本地文件"
                        ),
                    )
                    .with_expected(Some(exp.clone()))
                    .with_actual(Some(remote_digest)));
                }
            }
            let (bytes, local_digest) = match Self::download_stream(
                &mut session,
                &remote,
                &tmp,
                timeout_s,
                deadline,
                &ctx.cancel,
            )
            .await
            {
                Ok(v) => v,
                Err(f) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(TransferFail::from_op(f, expected.clone()));
                }
            };
            if local_digest != remote_digest {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(TransferFail::new(
                    "hash_mismatch",
                    ErrorCode::Unavailable,
                    format!(
                        "下载内容 sha256 与远端不一致（远端 {remote_digest}，本地 {local_digest}），已删除临时文件"
                    ),
                )
                .with_bytes(bytes)
                .with_expected(expected.clone())
                .with_actual(Some(local_digest)));
            }
            if let Some(exp) = &expected {
                if exp != &local_digest {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(TransferFail::new(
                        "hash_mismatch",
                        ErrorCode::Unavailable,
                        format!(
                            "下载内容 sha256 与提交值不一致（期望 {exp}，实际 {local_digest}），已删除临时文件"
                        ),
                    )
                    .with_bytes(bytes)
                    .with_expected(Some(exp.clone()))
                    .with_actual(Some(local_digest)));
                }
            }
            if let Err(e) = tokio::fs::rename(&tmp, &final_path).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(TransferFail::new(
                    "rename_error",
                    ErrorCode::Unavailable,
                    format!("本地落盘失败：{e}"),
                )
                .with_bytes(bytes)
                .with_expected(expected.clone())
                .with_actual(Some(local_digest)));
            }
            Ok(TransferOk {
                bytes,
                expected: expected.clone(),
                actual: local_digest.clone(),
                message: format!(
                    "已下载 {}:{remote} → /ws/{local}（{bytes} 字节，sha256 {local_digest}，校验通过）",
                    host.name
                ),
            })
        }
        .await;
        let _ = session
            .disconnect(Disconnect::ByApplication, "done", "en")
            .await;
        outcome
    }
}

fn transfer_timeout(host: &SshHost, args: &serde_json::Value) -> u64 {
    args.get("timeout_s")
        .and_then(|v| v.as_u64())
        .map(|v| v.clamp(1, MAX_TIMEOUT_S))
        .unwrap_or_else(|| host.default_timeout_s())
}

fn timeout_op(doing: &str, timeout_s: u64) -> OpFailure {
    OpFailure {
        status: "timeout",
        message: format!("SSH {doing}超时（>{timeout_s}s）"),
        retryable: true,
    }
}

fn cancelled_op(doing: &str) -> OpFailure {
    let message = if doing == "命令执行" {
        "SSH 命令已取消".to_owned()
    } else {
        format!("SSH {doing}已取消")
    };
    OpFailure {
        status: "cancelled",
        message,
        retryable: false,
    }
}

fn exit_label(code: Option<u32>) -> String {
    code.map(|c| c.to_string())
        .unwrap_or_else(|| "unknown".into())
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
            description: "在已授权的远端主机（SBC/VPS）上通过 SSH 执行运维命令或传输文件（私钥由宿主加密保管，远端公钥指纹固定；成员账号不可用，默认每次需确认；接入新主机请先取 `playbook(\"service\")` 再调 `service(action=\"add\", kind=\"ssh\", ...)`）"
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["exec", "list", "put", "get"],
                        "description": "exec=执行命令（默认）；list=列出已配置的远端主机及约束；put=把 /ws 文件上传到远端；get=把远端文件下载到 /ws"
                    },
                    "host": {
                        "type": "string",
                        "description": "已配置的 SSH 主机名（如 node-a）"
                    },
                    "command": {
                        "type": "string",
                        "description": "exec 时要在远端执行的命令"
                    },
                    "local": {
                        "type": "string",
                        "description": "put 的本地源文件 / get 的本地目标路径，必须是相对当前工作区 /ws 的路径（不能以 / 开头或包含 ..）"
                    },
                    "remote": {
                        "type": "string",
                        "description": "put/get 的远端文件绝对路径（以 / 开头，不能含 .. 或控制字符）"
                    },
                    "sha256": {
                        "type": "string",
                        "description": "64 位十六进制 SHA-256。put 必填：框架先校验本地文件，再校验远端落盘内容；get 可选：提供时与远端及本地内容双重校验"
                    },
                    "timeout_s": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 300,
                        "description": "本次操作超时秒数（可选，默认用主机配置 30s，最大 300s）"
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
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("exec");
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
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("exec");
        if action == "list" {
            return None;
        }
        let host_name = args
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("<未填>");
        if action == "put" || action == "get" {
            let local = args
                .get("local")
                .and_then(|v| v.as_str())
                .unwrap_or("<未填>");
            let remote = args
                .get("remote")
                .and_then(|v| v.as_str())
                .unwrap_or("<未填>");
            let sha = args.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
            let direction = if action == "put" {
                "上传（本地 → 远端）"
            } else {
                "下载（远端 → 本地）"
            };
            let head = match self.get(host_name) {
                Some(h) => format!(
                    "主机：{}（{}@{}:{}）\n主机指纹：{}",
                    h.name, h.user, h.host, h.port, h.host_key
                ),
                None => format!("主机：{host_name}（未配置）"),
            };
            let sha_text = if sha.trim().is_empty() {
                "未提供（框架会在下载后计算并返回）".to_owned()
            } else {
                clip_for_card(sha.trim(), 80)
            };
            return Some(format!(
                "{head}\n操作：{direction}\n本地：/ws/{}\n远端：{}\nSHA-256：{sha_text}",
                clip_for_card(local, 300),
                clip_for_card(remote, 300)
            ));
        }
        let cmd = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("<未填>");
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
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("exec");
        match action {
            "list" => Ok(ToolOutput {
                content: vec![Block::Paragraph(self.list_text())],
                doc_writes: Vec::new(),
                artifacts: Vec::new(),
            }),
            "put" | "get" => self.handle_transfer(action, &args, ctx).await,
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
                format!("未知 action：{other}（支持 exec / list / put / get）"),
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
