//! 统一凭据信封加密（Phase 1：`CHUAN_SEC_V1`）。
//!
//! 两层密钥架构（见 `docs/SECURITY.md §4.2`）：
//! 1. 引导根密钥 `chuan_master`（32 字节，生产由 systemd `LoadCredentialEncrypted=` 注入，
//!    开发机可走 `CHUAN_MASTER_KEY_FILE`）；
//! 2. 业务凭据统一信封 `CHUAN_SEC_V1 || nonce(12) || AES-256-GCM(plaintext, AAD)`，
//!    按 `kind:logical_name` 绑定 AAD，防跨用途改名替换。

use std::fmt;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};

pub const ENVELOPE_MAGIC: &[u8; 12] = b"CHUAN_SEC_V1";
pub const MASTER_KEY_LEN: usize = 32;
pub const CREDENTIAL_NAME: &str = "chuan_master";
pub const MASTER_KEY_ENV: &str = "CHUAN_MASTER_KEY_FILE";

const MAX_KEY_FILE_BYTES: u64 = 4096;
const TAG_LEN: usize = 16;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct MasterKey {
    bytes: [u8; MASTER_KEY_LEN],
    fingerprint: String,
    source: String,
    source_path: Option<PathBuf>,
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        // 退场前逐字节抹零，避免编译器死代码消除。
        for b in &mut self.bytes {
            unsafe {
                std::ptr::write_volatile(b, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// 统一凭据读取与信封加解密句柄。
///
/// 未配置主密钥时处于兼容模式：明文照常可读，`CHUAN_SEC_V1` 密文明确报错提示注入密钥。
#[derive(Clone, Default)]
pub struct SecretStore {
    key: Option<Arc<MasterKey>>,
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStore")
            .field("has_key", &self.has_key())
            .field("fingerprint", &self.fingerprint())
            .field("source", &self.source())
            .finish()
    }
}

impl SecretStore {
    pub fn plaintext_only() -> Self {
        Self { key: None }
    }

    pub fn from_key_bytes(bytes: [u8; MASTER_KEY_LEN], source: impl Into<String>) -> Self {
        Self::from_key_bytes_with_path(bytes, source, None)
    }

    /// 从原始字节（32B 二进制或 64 位十六进制文本）解析主密钥，不落地写临时文件。
    pub fn from_raw_key_data(raw: &[u8], source: impl Into<String>) -> Result<Self, String> {
        let key = parse_master_key(raw)?;
        Ok(Self::from_key_bytes(key, source))
    }

    fn from_key_bytes_with_path(
        bytes: [u8; MASTER_KEY_LEN],
        source: impl Into<String>,
        source_path: Option<PathBuf>,
    ) -> Self {
        let sum = digest(&SHA256, &bytes);
        let fp = hex_encode(&sum.as_ref()[..8]);
        Self {
            key: Some(Arc::new(MasterKey {
                bytes,
                fingerprint: fp,
                source: source.into(),
                source_path,
            })),
        }
    }

    /// 从文件加载 32 字节主密钥（支持 32B 原生二进制或 64 位十六进制文本）。
    pub fn from_key_file(path: &Path, check_mode: bool) -> Result<Self, String> {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("读取主密钥 {} 失败：{e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("主密钥不是普通文件：{}", path.display()));
        }
        if meta.len() > MAX_KEY_FILE_BYTES {
            return Err(format!(
                "主密钥文件 {} 超过 {MAX_KEY_FILE_BYTES} 字节上限",
                path.display()
            ));
        }
        #[cfg(unix)]
        if check_mode {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o007 != 0 || mode & 0o020 != 0 {
                return Err(format!(
                    "主密钥文件 {} 权限过宽（当前 {:04o}，要求属主只读如 0400/0600 或至多组只读 0440）",
                    path.display(),
                    mode
                ));
            }
        }
        let raw = std::fs::read(path)
            .map_err(|e| format!("读取主密钥 {} 失败：{e}", path.display()))?;
        let key = parse_master_key(&raw)
            .map_err(|e| format!("解析主密钥 {} 失败：{e}", path.display()))?;
        let canon = path.canonicalize().ok().or_else(|| Some(path.to_path_buf()));
        Ok(Self::from_key_bytes_with_path(
            key,
            path.display().to_string(),
            canon,
        ))
    }

    /// 按运行环境加载主密钥：
    /// 1. 显式 `CHUAN_MASTER_KEY_FILE`（fail-closed）；
    /// 2. systemd `$CREDENTIALS_DIRECTORY/chuan_master`（存在即必须合法，不存在回退明文兼容）；
    /// 3. 均未配置时返回明文兼容模式。
    pub fn from_env() -> Result<Self, String> {
        if let Ok(p) = std::env::var(MASTER_KEY_ENV) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                return Self::from_key_file(Path::new(trimmed), true);
            }
        }
        if let Ok(dir) = std::env::var("CREDENTIALS_DIRECTORY") {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                let p = Path::new(trimmed).join(CREDENTIAL_NAME);
                if p.exists() {
                    return Self::from_key_file(&p, false);
                }
            }
        }
        Ok(Self::plaintext_only())
    }

    pub fn generate_key() -> Result<[u8; MASTER_KEY_LEN], String> {
        let mut out = [0u8; MASTER_KEY_LEN];
        SystemRandom::new()
            .fill(&mut out)
            .map_err(|_| "生成随机主密钥失败".to_owned())?;
        Ok(out)
    }

    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }

    pub fn fingerprint(&self) -> Option<&str> {
        self.key.as_ref().map(|k| k.fingerprint.as_str())
    }

    pub fn source(&self) -> Option<&str> {
        self.key.as_ref().map(|k| k.source.as_str())
    }

    pub fn key_path(&self) -> Option<&Path> {
        self.key.as_ref().and_then(|k| k.source_path.as_deref())
    }

    pub fn is_encrypted(bytes: &[u8]) -> bool {
        bytes.starts_with(ENVELOPE_MAGIC)
    }

    pub fn seal(&self, aad: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mk = self
            .key
            .as_ref()
            .ok_or_else(|| "未加载主密钥，无法加密凭据".to_owned())?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce_bytes)
            .map_err(|_| "生成随机 Nonce 失败".to_owned())?;
        let unbound = UnboundKey::new(&AES_256_GCM, &mk.bytes)
            .map_err(|_| "初始化 AES-256-GCM 密钥失败".to_owned())?;
        let key = LessSafeKey::new(unbound);
        let mut buf = plaintext.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .map_err(|_| "AES-256-GCM 加密失败".to_owned())?;

        let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + NONCE_LEN + buf.len());
        out.extend_from_slice(ENVELOPE_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&buf);
        Ok(out)
    }

    pub fn open(&self, aad: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        if !Self::is_encrypted(data) {
            return Ok(data.to_vec());
        }
        self.open_strict(aad, data)
    }

    pub fn open_strict(&self, aad: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        if !Self::is_encrypted(data) {
            return Err("文件不是有效的 CHUAN_SEC_V1 加密信封".to_owned());
        }
        let mk = self.key.as_ref().ok_or_else(|| {
            "凭据已加密（CHUAN_SEC_V1），但当前未加载主密钥（请配置 LoadCredentialEncrypted=chuan_master 或 CHUAN_MASTER_KEY_FILE）".to_owned()
        })?;
        let min_len = ENVELOPE_MAGIC.len() + NONCE_LEN + TAG_LEN;
        if data.len() < min_len {
            return Err("加密信封长度不完整".to_owned());
        }
        let nonce_start = ENVELOPE_MAGIC.len();
        let ct_start = nonce_start + NONCE_LEN;
        let nonce_arr: [u8; NONCE_LEN] = data[nonce_start..ct_start]
            .try_into()
            .map_err(|_| "加密信封 Nonce 长度错误".to_owned())?;
        let unbound = UnboundKey::new(&AES_256_GCM, &mk.bytes)
            .map_err(|_| "初始化 AES-256-GCM 密钥失败".to_owned())?;
        let key = LessSafeKey::new(unbound);
        let mut buf = data[ct_start..].to_vec();
        let plain = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_arr),
                Aad::from(aad.as_bytes()),
                &mut buf,
            )
            .map_err(|_| format!("凭据解密或认证失败（可能主密钥不匹配、密文损坏或 AAD 不一致：{aad}）"))?;
        Ok(plain.to_vec())
    }

    pub fn read_bytes(&self, path: &Path, aad: &str) -> Result<Vec<u8>, String> {
        let raw = std::fs::read(path)
            .map_err(|e| format!("读取凭据 {} 失败：{e}", path.display()))?;
        self.open(aad, &raw)
            .map_err(|e| format!("读取凭据 {} 失败：{e}", path.display()))
    }

    pub fn read_string(&self, path: &Path, aad: &str) -> Result<String, String> {
        let bytes = self.read_bytes(path, aad)?;
        String::from_utf8(bytes)
            .map_err(|e| format!("凭据 {} 不是有效 UTF-8：{e}", path.display()))
    }

    pub fn read_token_file(&self, path: &Path) -> Result<String, String> {
        let aad = Self::aad_for_token_file(path);
        self.read_string(path, &aad)
    }

    pub fn write_atomic(
        &self,
        path: &Path,
        aad: &str,
        plaintext: &[u8],
        mode: u32,
        encrypt_if_key: bool,
    ) -> Result<(), String> {
        let payload = if encrypt_if_key && self.has_key() {
            self.seal(aad, plaintext)?
        } else {
            plaintext.to_vec()
        };
        write_bytes_atomic(path, &payload, mode)
    }

    pub fn write_encrypted_atomic(
        &self,
        path: &Path,
        aad: &str,
        plaintext: &[u8],
        mode: u32,
    ) -> Result<(), String> {
        let payload = self.seal(aad, plaintext)?;
        write_bytes_atomic(path, &payload, mode)
    }

    pub fn aad_secret(name: &str) -> String {
        format!("secret:{name}")
    }

    pub fn aad_ssh(name: &str) -> String {
        format!("ssh:{name}")
    }

    pub fn aad_weixin() -> &'static str {
        "weixin:accounts"
    }

    pub fn aad_oauth_tokens(provider: &str) -> String {
        format!("oauth_tokens:{provider}")
    }

    pub fn aad_oauth_pending(provider: &str) -> String {
        format!("oauth_pending:{provider}")
    }

    pub fn aad_oauth_access(provider: &str) -> String {
        format!("oauth_access:{provider}")
    }

    pub fn aad_oauth_mcp() -> &'static str {
        "oauth_mcp:mcp-token"
    }

    pub fn aad_for_token_file(path: &Path) -> String {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if fname == "access_token" {
            if let Some(provider) = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
            {
                if !provider.is_empty() {
                    return Self::aad_oauth_access(provider);
                }
            }
        }
        if fname == "mcp-token" {
            return Self::aad_oauth_mcp().to_owned();
        }
        Self::aad_secret(fname)
    }
}

/// 保留路径守卫：主密钥、引导凭据、微信凭据、备份/临时文件、SSH 私钥
/// 一律不得被 `service add` 或 `oauth_manifest` 当成 `token_file` / `client_secret_file` 传出。
pub fn is_reserved_secret_path(path: &Path) -> bool {
    if path
        .components()
        .any(|c| matches!(c, Component::Normal(s) if s == "ssh"))
    {
        return true;
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower == "chuan_master"
        || lower.starts_with("chuan_master.")
        || lower == "telegram_token"
        || lower.starts_with("telegram_token.")
        || lower == "zai_key"
        || lower.starts_with("zai_key.")
        || lower == "llm_api_key"
        || lower.starts_with("llm_api_key.")
        || lower == "weixin.json"
        || lower.starts_with("weixin.json.")
    {
        return true;
    }
    lower.ends_with(".cred")
        || lower.ends_with(".bak")
        || lower.contains(".bak.")
        || lower.contains(".tmp-")
}

/// 按权限位与兄弟临时文件原子落盘。
pub fn write_bytes_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("secret");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!("{fname}.tmp-{}-{seq}", std::process::id(),));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    let res = (|| -> Result<(), String> {
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("创建临时文件 {} 失败：{e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(|e| format!("设置临时文件权限失败：{e}"))?;
        }
        f.write_all(bytes)
            .map_err(|e| format!("写入 {} 失败：{e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("落盘 {} 失败：{e}", tmp.display()))?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("替换 {} 失败：{e}", path.display())
    })?;
    Ok(())
}

fn parse_master_key(raw: &[u8]) -> Result<[u8; MASTER_KEY_LEN], String> {
    if raw.len() == MASTER_KEY_LEN {
        let mut out = [0u8; MASTER_KEY_LEN];
        out.copy_from_slice(raw);
        return Ok(out);
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        let trimmed = text.trim();
        if trimmed.len() == MASTER_KEY_LEN * 2 {
            let mut out = [0u8; MASTER_KEY_LEN];
            for (i, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                let s = std::str::from_utf8(chunk)
                    .map_err(|_| "主密钥十六进制字符不合法".to_owned())?;
                out[i] = u8::from_str_radix(s, 16)
                    .map_err(|_| "主密钥十六进制字符不合法".to_owned())?;
            }
            return Ok(out);
        }
    }
    Err(format!(
        "需要 {MASTER_KEY_LEN} 字节原始密钥或 64 位十六进制文本（收到 {} 字节）",
        raw.len()
    ))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store(byte: u8) -> SecretStore {
        SecretStore::from_key_bytes([byte; MASTER_KEY_LEN], "test")
    }

    #[test]
    fn roundtrip_empty_utf8_and_binary() {
        let s = test_store(0x11);
        for case in [&b""[..], "中文秘钥 token-123".as_bytes(), &[0, 1, 255, 42, 0]] {
            let sealed = s.seal("secret:demo", case).unwrap();
            assert!(SecretStore::is_encrypted(&sealed));
            let opened = s.open("secret:demo", &sealed).unwrap();
            assert_eq!(opened, case);
            let strict = s.open_strict("secret:demo", &sealed).unwrap();
            assert_eq!(strict, case);
        }
    }

    #[test]
    fn tampered_envelope_and_cross_aad_fail() {
        let s = test_store(0x22);
        let sealed = s.seal("secret:a", b"top-secret-token").unwrap();

        // 跨服务 / 跨用途 AAD 必失败
        assert!(s.open("secret:b", &sealed).is_err());
        assert!(s.open("ssh:a", &sealed).is_err());

        // 篡改 magic / nonce / ciphertext / tag
        for idx in [0, 12, sealed.len() - 1, sealed.len() - 20] {
            let mut bad = sealed.clone();
            bad[idx] ^= 0xff;
            assert!(s.open_strict("secret:a", &bad).is_err(), "idx={idx}");
        }

        // 错误密钥必失败
        let other = test_store(0x33);
        assert!(other.open("secret:a", &sealed).is_err());
    }

    #[test]
    fn plaintext_compatibility_and_missing_key_error() {
        let plain_store = SecretStore::plaintext_only();
        assert_eq!(
            plain_store.open("secret:a", b"plain-token").unwrap(),
            b"plain-token"
        );
        assert!(plain_store.open_strict("secret:a", b"plain-token").is_err());

        let enc_store = test_store(0x44);
        let sealed = enc_store.seal("secret:a", b"secret-val").unwrap();
        let err = plain_store.open("secret:a", &sealed).unwrap_err();
        assert!(err.contains("CHUAN_SEC_V1"), "{err}");
    }

    #[test]
    fn from_key_file_supports_raw_and_hex_and_checks_mode() {
        let dir = tempfile::tempdir().unwrap();
        let raw_path = dir.path().join("raw.key");
        let raw_bytes = [0xab; MASTER_KEY_LEN];
        write_bytes_atomic(&raw_path, &raw_bytes, 0o400).unwrap();
        let s1 = SecretStore::from_key_file(&raw_path, true).unwrap();

        let hex_path = dir.path().join("hex.key");
        let hex = format!("{}\n", hex_encode(&raw_bytes));
        write_bytes_atomic(&hex_path, hex.as_bytes(), 0o600).unwrap();
        let s2 = SecretStore::from_key_file(&hex_path, true).unwrap();
        assert_eq!(s1.fingerprint(), s2.fingerprint());

        // 调试输出不能泄露字节
        let dbg = format!("{s1:?}");
        assert!(!dbg.contains("abababab"));

        let bad_len = dir.path().join("short.key");
        write_bytes_atomic(&bad_len, b"too-short", 0o600).unwrap();
        assert!(SecretStore::from_key_file(&bad_len, true).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let wide = dir.path().join("wide.key");
            write_bytes_atomic(&wide, &raw_bytes, 0o644).unwrap();
            assert!(SecretStore::from_key_file(&wide, true).is_err());
            assert!(SecretStore::from_key_file(&wide, false).is_ok());
            std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o440)).unwrap();
            assert!(SecretStore::from_key_file(&wide, true).is_ok());
        }
    }

    #[test]
    fn aad_mapping_and_reserved_paths() {
        assert_eq!(
            SecretStore::aad_for_token_file(Path::new("/var/lib/chuan/oauth/demo/access_token")),
            "oauth_access:demo"
        );
        assert_eq!(
            SecretStore::aad_for_token_file(Path::new("/var/lib/chuan/oauth/mcp-token")),
            "oauth_mcp:mcp-token"
        );
        assert_eq!(
            SecretStore::aad_for_token_file(Path::new("/etc/chuan/secrets/api_token")),
            "secret:api_token"
        );

        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/chuan_master")));
        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/chuan_master.cred")));
        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/telegram_token")));
        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/weixin.json")));
        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/api.bak")));
        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/api.rekey.bak")));
        assert!(is_reserved_secret_path(Path::new("/etc/chuan/secrets/ssh/vps")));
        assert!(!is_reserved_secret_path(Path::new("/etc/chuan/secrets/api_token")));
    }
}
