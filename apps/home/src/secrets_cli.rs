//! `chuan secrets`：统一主密钥与凭据信封加密运维工具链（Phase 1）。
//!
//! 子命令：
//!   init-master [--out <path>] [--force] [--hex]
//!   set <name> [--kind secret|ssh] [--file <path>] [--stdin]
//!   status
//!   migrate [--dry-run]
//!   rekey --old-key <path> --new-key <path> [--dry-run]

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use harness_capabilities::secrets::{
    CREDENTIAL_NAME, SecretStore, hex_encode, is_reserved_secret_path, write_bytes_atomic,
};

use crate::config::{SecretsPathsConfig, secrets_paths_config};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemKind {
    Secret,
    Ssh,
    Weixin,
    OauthMcp,
    OauthAccess,
    OauthTokens,
    OauthPending,
}

impl ItemKind {
    fn label(self) -> &'static str {
        match self {
            ItemKind::Secret => "secret",
            ItemKind::Ssh => "ssh",
            ItemKind::Weixin => "weixin",
            ItemKind::OauthMcp => "oauth_mcp",
            ItemKind::OauthAccess => "oauth_access",
            ItemKind::OauthTokens => "oauth_tokens",
            ItemKind::OauthPending => "oauth_pending",
        }
    }

    fn default_mode(self) -> u32 {
        match self {
            ItemKind::Secret | ItemKind::Ssh => 0o440,
            ItemKind::Weixin => 0o640,
            ItemKind::OauthMcp
            | ItemKind::OauthAccess
            | ItemKind::OauthTokens
            | ItemKind::OauthPending => 0o600,
        }
    }
}

#[derive(Clone, Debug)]
struct Target {
    path: PathBuf,
    kind: ItemKind,
    aad: String,
    skip_migrate_reason: Option<&'static str>,
}

pub fn usage() -> String {
    "用法：chuan secrets <init-master|set|status|migrate|rekey> [选项]\n\
     \n\
     通用选项：\n\
     \x20 --config <toml>      指定配置文件（默认自动查找）\n\
     \x20 --master-key <file>  指定主密钥文件（默认读环境变量或 systemd 凭据目录）\n\
     \x20 --oauth-dir <dir>    覆盖 OAuth 状态目录\n\
     \n\
     子命令：\n\
     \x20 init-master [--out <path>] [--force] [--hex]\n\
     \x20 set <name> [--kind secret|ssh] [--file <path>] [--stdin]\n\
     \x20 status\n\
     \x20 migrate [--dry-run]\n\
     \x20 rekey --old-key <path> --new-key <path> [--dry-run]"
        .into()
}

pub fn run(args: &[String]) -> Result<(), String> {
    let out = run_with(args, None, None)?;
    if !out.is_empty() {
        print!("{out}");
    }
    Ok(())
}

fn valid_secret_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['.', '-', '_'])
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

fn run_with(
    args: &[String],
    paths_override: Option<SecretsPathsConfig>,
    input_override: Option<&[u8]>,
) -> Result<String, String> {
    if args.is_empty() {
        return Ok(format!("{}\n", usage()));
    }

    let mut cfg_path: Option<PathBuf> = None;
    let mut master_key_path: Option<PathBuf> = None;
    let mut oauth_dir_override: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut force = false;
    let mut hex_mode = false;
    let mut dry_run = false;
    let mut kind = "secret".to_owned();
    let mut explicit_file: Option<PathBuf> = None;
    let mut force_stdin = false;
    let mut old_key: Option<PathBuf> = None;
    let mut new_key: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                cfg_path = Some(PathBuf::from(args.get(i).ok_or("--config 需要参数")?));
            }
            "--master-key" => {
                i += 1;
                master_key_path = Some(PathBuf::from(args.get(i).ok_or("--master-key 需要参数")?));
            }
            "--oauth-dir" => {
                i += 1;
                oauth_dir_override = Some(PathBuf::from(args.get(i).ok_or("--oauth-dir 需要参数")?));
            }
            "--out" => {
                i += 1;
                out_path = Some(PathBuf::from(args.get(i).ok_or("--out 需要参数")?));
            }
            "--force" => force = true,
            "--hex" => hex_mode = true,
            "--dry-run" => dry_run = true,
            "--kind" => {
                i += 1;
                kind = args.get(i).cloned().ok_or("--kind 需要参数")?.to_ascii_lowercase();
            }
            "--file" => {
                i += 1;
                explicit_file = Some(PathBuf::from(args.get(i).ok_or("--file 需要参数")?));
            }
            "--stdin" => force_stdin = true,
            "--old-key" => {
                i += 1;
                old_key = Some(PathBuf::from(args.get(i).ok_or("--old-key 需要参数")?));
            }
            "--new-key" => {
                i += 1;
                new_key = Some(PathBuf::from(args.get(i).ok_or("--new-key 需要参数")?));
            }
            "-h" | "--help" => return Ok(format!("{}\n", usage())),
            a if a.starts_with("--config=") => {
                cfg_path = Some(PathBuf::from(&a["--config=".len()..]));
            }
            a if a.starts_with("--master-key=") => {
                master_key_path = Some(PathBuf::from(&a["--master-key=".len()..]));
            }
            a if a.starts_with("--oauth-dir=") => {
                oauth_dir_override = Some(PathBuf::from(&a["--oauth-dir=".len()..]));
            }
            a if a.starts_with('-') => return Err(format!("未知选项：{a}\n\n{}", usage())),
            a => positional.push(a.to_owned()),
        }
        i += 1;
    }

    if positional.is_empty() || positional[0] == "help" {
        return Ok(format!("{}\n", usage()));
    }
    let sub = positional[0].as_str();

    let mut paths = match paths_override {
        Some(p) => p,
        None => secrets_paths_config(cfg_path)?,
    };
    if let Some(d) = oauth_dir_override {
        paths.oauth_dir = d;
    }

    match sub {
        "init-master" => cmd_init_master(
            out_path.unwrap_or_else(|| paths.secrets_dir.join(CREDENTIAL_NAME)),
            force,
            hex_mode,
        ),
        "set" => {
            let name = positional
                .get(1)
                .ok_or_else(|| "set 需要凭据名：chuan secrets set <name>".to_owned())?;
            let (store, _) = load_store_for_cli(&paths, master_key_path.as_deref(), false)?;
            cmd_set(
                &paths,
                &store,
                name,
                &kind,
                explicit_file.as_deref(),
                force_stdin,
                input_override,
            )
        }
        "status" => cmd_status(&paths, master_key_path.as_deref()),
        "migrate" => {
            let (store, _) = load_store_for_cli(&paths, master_key_path.as_deref(), false)?;
            cmd_migrate(&paths, &store, dry_run)
        }
        "rekey" => {
            let old_p = old_key.ok_or("rekey 需要 --old-key <path>")?;
            let new_p = new_key.ok_or("rekey 需要 --new-key <path>")?;
            cmd_rekey(&paths, &old_p, &new_p, dry_run)
        }
        other => Err(format!("未知 secrets 子命令：{other}\n\n{}", usage())),
    }
}

fn decrypt_systemd_cred(path: &Path) -> Result<SecretStore, String> {
    let mut out = std::process::Command::new("systemd-creds")
        .args(["decrypt", &format!("--name={CREDENTIAL_NAME}")])
        .arg(path)
        .arg("-")
        .output()
        .map_err(|e| format!("调用 systemd-creds decrypt {} 失败：{e}", path.display()))?;
    if !out.status.success() {
        zero_vec(&mut out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!(
            "systemd-creds 解密 {} 失败（{}）：{}",
            path.display(),
            out.status,
            if stderr.is_empty() {
                "可能需要 root 权限".to_owned()
            } else {
                stderr
            }
        ));
    }
    let res = SecretStore::from_raw_key_data(
        &out.stdout,
        format!("systemd-creds:{}", path.display()),
    );
    zero_vec(&mut out.stdout);
    res
}

fn load_explicit_key(path: &Path) -> Result<SecretStore, String> {
    if path.extension().and_then(|s| s.to_str()) == Some("cred") {
        decrypt_systemd_cred(path)
    } else {
        SecretStore::from_key_file(path, true)
    }
}

fn load_store_for_cli(
    paths: &SecretsPathsConfig,
    explicit: Option<&Path>,
    allow_plain: bool,
) -> Result<(SecretStore, Option<String>), String> {
    if let Some(p) = explicit {
        return Ok((load_explicit_key(p)?, None));
    }
    let env_store = SecretStore::from_env().map_err(|e| format!("主密钥配置有误：{e}"))?;
    if env_store.has_key() {
        return Ok((env_store, None));
    }
    let cred_path = paths.secrets_dir.join(format!("{CREDENTIAL_NAME}.cred"));
    let auto_disabled = std::env::var_os("CHUAN_NO_SYSTEMD_CREDS_AUTO").is_some();
    if !auto_disabled && cred_path.is_file() {
        match decrypt_systemd_cred(&cred_path) {
            Ok(store) => return Ok((store, None)),
            Err(e) if allow_plain => {
                return Ok((
                    SecretStore::plaintext_only(),
                    Some(format!(
                        "检测到 {}，自动解密未成功（{e}）；可改用 sudo 执行或传 --master-key",
                        cred_path.display()
                    )),
                ));
            }
            Err(e) => {
                return Err(format!(
                    "检测到 {} 但自动解密失败：{e}（请用 sudo 执行，或通过 --master-key / CHUAN_MASTER_KEY_FILE 指定）",
                    cred_path.display()
                ));
            }
        }
    }
    if allow_plain {
        return Ok((SecretStore::plaintext_only(), None));
    }
    Err(
        "未加载主密钥 chuan_master：请先执行 `chuan secrets init-master`，\
         或通过 --master-key / CHUAN_MASTER_KEY_FILE / systemd LoadCredentialEncrypted= 提供"
            .into(),
    )
}

fn cmd_init_master(out: PathBuf, force: bool, hex_mode: bool) -> Result<String, String> {
    if out.exists() && !force {
        return Err(format!(
            "主密钥已存在：{}（如确认要覆盖请加 --force，切勿在未 rekey 前覆盖已有密文的主密钥）",
            out.display()
        ));
    }
    let mut key = SecretStore::generate_key()?;
    let mut payload = if hex_mode {
        format!("{}\n", hex_encode(&key)).into_bytes()
    } else {
        key.to_vec()
    };
    write_bytes_atomic(&out, &payload, 0o400)?;
    zero_vec(&mut payload);
    let store = SecretStore::from_key_bytes(key, out.display().to_string());
    zero_array(&mut key);
    let fp = store.fingerprint().unwrap_or("-");
    let cred_out = PathBuf::from(format!("{}.cred", out.display()));

    let mut msg = String::new();
    msg.push_str(&format!(
        "已生成主密钥（32B）：{}（指纹 {fp}，权限 0400）\n\n",
        out.display()
    ));
    msg.push_str("生产机（systemd）接入步骤：\n");
    msg.push_str(&format!(
        "  1) sudo systemd-creds encrypt --name={CREDENTIAL_NAME} {} {}\n",
        out.display(),
        cred_out.display()
    ));
    msg.push_str(&format!(
        "  2) sudo chmod 0400 {} && sudo chown root:root {}\n",
        cred_out.display(),
        cred_out.display()
    ));
    msg.push_str("  3) 用 drop-in 挂载到 chuan（及启用了的 chuan-oauth-mcp），升级不会被覆盖：\n");
    msg.push_str("     /etc/systemd/system/chuan.service.d/master-key.conf\n");
    msg.push_str("       [Service]\n");
    msg.push_str(&format!(
        "       LoadCredentialEncrypted={CREDENTIAL_NAME}:{}\n",
        cred_out.display()
    ));
    msg.push_str(&format!(
        "  4) 验证加载正常并迁移旧明文后，删除原始明文主密钥文件：{}\n",
        out.display()
    ));
    Ok(msg)
}

fn cmd_set(
    paths: &SecretsPathsConfig,
    store: &SecretStore,
    name: &str,
    kind: &str,
    explicit_file: Option<&Path>,
    force_stdin: bool,
    input_override: Option<&[u8]>,
) -> Result<String, String> {
    if !valid_secret_name(name) {
        return Err(format!("凭据名不合法：{name}（仅允许小写字母/数字/-/_/.，≤64，不能含 ..）"));
    }
    let (item_kind, default_path, aad) = match kind {
        "secret" => {
            let p = paths.secrets_dir.join(name);
            let aad = SecretStore::aad_for_token_file(&p);
            (ItemKind::Secret, p, aad)
        }
        "ssh" => {
            let p = paths.secrets_dir.join("ssh").join(name);
            let aad = SecretStore::aad_ssh(name);
            (ItemKind::Ssh, p, aad)
        }
        other => return Err(format!("--kind 只支持 secret 或 ssh（收到 {other}）")),
    };
    let target = explicit_file.map(Path::to_path_buf).unwrap_or(default_path);
    if kind == "secret" && is_reserved_secret_path(&target) {
        return Err(format!(
            "不能用 `set --kind secret` 覆盖保留凭据路径：{}",
            target.display()
        ));
    }

    let mut plain = read_secret_input(kind, name, force_stdin, input_override)?;
    if plain.iter().all(|b| b.is_ascii_whitespace()) {
        zero_vec(&mut plain);
        return Err("输入的凭据内容为空，已取消".into());
    }

    if kind == "ssh" && explicit_file.is_none() {
        ensure_ssh_dir(&paths.secrets_dir)?;
    }

    let mode = item_kind.default_mode();
    store.write_encrypted_atomic(&target, &aad, &plain, mode)?;
    inherit_parent_gid(&target);
    let read_back = store.read_bytes(&target, &aad)?;
    let ok = read_back == plain;
    zero_vec(&mut plain);
    if !ok {
        return Err(format!("写后回读校验失败：{}", target.display()));
    }

    Ok(format!(
        "已加密写入 {}（kind={}，aad={}，mode={:04o}，主密钥指纹={}，回读校验通过）\n",
        target.display(),
        item_kind.label(),
        aad,
        mode,
        store.fingerprint().unwrap_or("-")
    ))
}

fn ensure_ssh_dir(secrets_dir: &Path) -> Result<PathBuf, String> {
    let dir = secrets_dir.join("ssh");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建 SSH 凭据目录 {} 失败：{e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750))
            .map_err(|e| format!("设置 {} 权限失败：{e}", dir.display()))?;
    }
    inherit_parent_gid(&dir);
    Ok(dir)
}

fn cmd_status(paths: &SecretsPathsConfig, explicit_key: Option<&Path>) -> Result<String, String> {
    let (store, auto_hint) = load_store_for_cli(paths, explicit_key, true)?;
    let targets = collect_targets(paths);
    let mut out = String::new();
    match store.fingerprint() {
        Some(fp) => out.push_str(&format!(
            "主密钥：已加载（指纹={fp}，来源={}）\n",
            store.source().unwrap_or("-")
        )),
        None => {
            out.push_str("主密钥：未加载（明文兼容模式）\n");
            if let Some(hint) = auto_hint {
                out.push_str(&format!("提示：{hint}\n"));
            }
        }
    }

    if targets.is_empty() {
        out.push_str("已扫描目录内暂无凭据文件。\n");
        return Ok(out);
    }

    let mut enc_cnt = 0usize;
    let mut plain_cnt = 0usize;
    let mut err_cnt = 0usize;
    for t in &targets {
        let Ok(raw) = std::fs::read(&t.path) else {
            continue;
        };
        let state = if let Some(reason) = t.skip_migrate_reason {
            format!("特殊({reason})")
        } else if SecretStore::is_encrypted(&raw) {
            enc_cnt += 1;
            if store.has_key() {
                match store.open_strict(&t.aad, &raw) {
                    Ok(_) => "已加密(校验通过)".to_owned(),
                    Err(_) => {
                        err_cnt += 1;
                        "已加密(⚠️ 当前主密钥无法解密)".to_owned()
                    }
                }
            } else {
                "已加密(未加载主密钥，待运行环境解密)".to_owned()
            }
        } else {
            plain_cnt += 1;
            "明文".to_owned()
        };
        out.push_str(&format!(
            "  [{}] {} | {} | aad={}\n",
            t.kind.label(),
            t.path.display(),
            state,
            t.aad
        ));
    }
    out.push_str(&format!(
        "汇总：已加密 {enc_cnt}，明文 {plain_cnt}，解密失败 {err_cnt}\n"
    ));
    Ok(out)
}

fn cmd_migrate(
    paths: &SecretsPathsConfig,
    store: &SecretStore,
    dry_run: bool,
) -> Result<String, String> {
    let active_key_canon = store.key_path().and_then(|p| p.canonicalize().ok());
    let targets = collect_targets(paths);
    let mut out = String::new();
    let mut migrated = 0usize;
    let mut skipped_enc = 0usize;
    let mut skipped_special = 0usize;

    for t in &targets {
        if let Some(key_c) = &active_key_canon {
            if t.path.canonicalize().ok().as_ref() == Some(key_c) {
                skipped_special += 1;
                continue;
            }
        }
        if let Some(reason) = t.skip_migrate_reason {
            skipped_special += 1;
            out.push_str(&format!("  跳过 [{}]: {}（{reason}）\n", t.kind.label(), t.path.display()));
            continue;
        }
        let mut raw = std::fs::read(&t.path)
            .map_err(|e| format!("读取 {} 失败：{e}", t.path.display()))?;
        if SecretStore::is_encrypted(&raw) {
            skipped_enc += 1;
            continue;
        }

        let sealed = store.seal(&t.aad, &raw)?;
        let opened = store.open_strict(&t.aad, &sealed)?;
        if opened != raw {
            zero_vec(&mut raw);
            return Err(format!("内存加解密一致性校验失败：{}", t.path.display()));
        }

        if dry_run {
            migrated += 1;
            out.push_str(&format!(
                "  [dry-run] 将加密 [{}]: {} (aad={})\n",
                t.kind.label(),
                t.path.display(),
                t.aad
            ));
            zero_vec(&mut raw);
            continue;
        }

        let bak = backup_path_for(&t.path, ".bak");
        write_bytes_atomic(&bak, &raw, 0o600)?;
        let (mode, uid_gid) = preserved_mode_and_owner(&t.path, t.kind.default_mode());
        write_bytes_atomic(&t.path, &sealed, mode)?;
        apply_owner_or_parent_gid(&t.path, uid_gid);

        let disk_plain = store.open_strict(
            &t.aad,
            &std::fs::read(&t.path)
                .map_err(|e| format!("回读 {} 失败：{e}", t.path.display()))?,
        )?;
        if disk_plain != raw {
            zero_vec(&mut raw);
            return Err(format!(
                "磁盘回读校验失败（明文备份已保存在 {}）：{}",
                bak.display(),
                t.path.display()
            ));
        }
        zero_vec(&mut raw);
        migrated += 1;
        out.push_str(&format!(
            "  已加密 [{}]: {} → 备份 {}\n",
            t.kind.label(),
            t.path.display(),
            bak.display()
        ));
    }

    if dry_run {
        out.push_str(&format!(
            "dry-run 完成：计划加密 {migrated} 项（已加密跳过 {skipped_enc}，特殊文件跳过 {skipped_special}）；未改动任何文件\n"
        ));
    } else {
        out.push_str(&format!(
            "迁移完成：已加密 {migrated} 项（已加密跳过 {skipped_enc}，特殊文件跳过 {skipped_special}）\n\
             提示：确认服务与 OAuth 运行正常后，请及时删除生成的 *.bak 明文备份。\n"
        ));
    }
    Ok(out)
}

fn cmd_rekey(
    paths: &SecretsPathsConfig,
    old_key_path: &Path,
    new_key_path: &Path,
    dry_run: bool,
) -> Result<String, String> {
    let old_store = load_explicit_key(old_key_path)?;
    let new_store = load_explicit_key(new_key_path)?;
    if old_store.fingerprint() == new_store.fingerprint() {
        return Err("旧主密钥与新主密钥指纹相同，无需重加密".into());
    }
    let targets = collect_targets(paths);
    let mut out = String::new();
    let mut rekeyed = 0usize;

    for t in &targets {
        if t.skip_migrate_reason.is_some() {
            continue;
        }
        let raw = std::fs::read(&t.path)
            .map_err(|e| format!("读取 {} 失败：{e}", t.path.display()))?;
        if !SecretStore::is_encrypted(&raw) {
            continue;
        }
        let mut plain = old_store.open_strict(&t.aad, &raw)?;
        let resealed = new_store.seal(&t.aad, &plain)?;
        let verify_mem = new_store.open_strict(&t.aad, &resealed)?;
        if verify_mem != plain {
            zero_vec(&mut plain);
            return Err(format!("内存重加密校验失败：{}", t.path.display()));
        }

        if dry_run {
            rekeyed += 1;
            out.push_str(&format!(
                "  [dry-run] 将重加密 [{}]: {} (aad={})\n",
                t.kind.label(),
                t.path.display(),
                t.aad
            ));
            zero_vec(&mut plain);
            continue;
        }

        let bak = backup_path_for(&t.path, ".rekey.bak");
        write_bytes_atomic(&bak, &raw, 0o600)?;
        let (mode, uid_gid) = preserved_mode_and_owner(&t.path, t.kind.default_mode());
        write_bytes_atomic(&t.path, &resealed, mode)?;
        apply_owner_or_parent_gid(&t.path, uid_gid);

        let disk_plain = new_store.open_strict(
            &t.aad,
            &std::fs::read(&t.path)
                .map_err(|e| format!("回读 {} 失败：{e}", t.path.display()))?,
        )?;
        if disk_plain != plain {
            zero_vec(&mut plain);
            return Err(format!(
                "重加密回读校验失败（旧密文备份在 {}）：{}",
                bak.display(),
                t.path.display()
            ));
        }
        zero_vec(&mut plain);
        rekeyed += 1;
        out.push_str(&format!(
            "  已重加密 [{}]: {} → 备份 {}\n",
            t.kind.label(),
            t.path.display(),
            bak.display()
        ));
    }

    if dry_run {
        out.push_str(&format!(
            "dry-run 完成：计划重加密 {rekeyed} 项（{} → {}）；未改动任何文件\n",
            old_store.fingerprint().unwrap_or("-"),
            new_store.fingerprint().unwrap_or("-")
        ));
    } else {
        out.push_str(&format!(
            "rekey 完成：已重加密 {rekeyed} 项（{} → {}）\n\
             提示：确认新主密钥切换无误后，请清理 *.rekey.bak 备份。\n",
            old_store.fingerprint().unwrap_or("-"),
            new_store.fingerprint().unwrap_or("-")
        ));
    }
    Ok(out)
}

fn collect_targets(paths: &SecretsPathsConfig) -> Vec<Target> {
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let boot_canon: HashSet<PathBuf> = paths
        .bootstrap_files
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();

    let mut push = |p: PathBuf, kind: ItemKind, aad: String, reason: Option<&'static str>| {
        if !p.is_file() {
            return;
        }
        let key = p.canonicalize().unwrap_or_else(|_| p.clone());
        if seen.insert(key) {
            out.push(Target { path: p, kind, aad, skip_migrate_reason: reason });
        }
    };

    // 1. 微信多账号凭据（可能在 secrets_dir 下，先按显式类型注册以便优先归类）
    if paths.weixin_credential.is_file() {
        push(
            paths.weixin_credential.clone(),
            ItemKind::Weixin,
            SecretStore::aad_weixin().to_owned(),
            None,
        );
    }

    // 2. <config>/secrets/*
    if let Ok(rd) = std::fs::read_dir(&paths.secrets_dir) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            if !p.is_file() {
                continue;
            }
            let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let lower = fname.to_ascii_lowercase();
            let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
            let reason = if lower == "chuan_master" || lower.starts_with("chuan_master.") {
                Some("主密钥本身")
            } else if lower.ends_with(".cred") {
                Some("systemd 凭据密文")
            } else if lower.ends_with(".bak") || lower.contains(".bak.") || lower.contains(".tmp-")
            {
                Some("备份或临时文件")
            } else if boot_canon.contains(&canon)
                || lower == "telegram_token"
                || lower == "zai_key"
                || lower == "llm_api_key"
            {
                Some("systemd LoadCredential 引导凭据")
            } else {
                None
            };
            push(p.clone(), ItemKind::Secret, SecretStore::aad_for_token_file(&p), reason);
        }
    }

    // 3. <config>/secrets/ssh/*
    let ssh_dir = paths.secrets_dir.join("ssh");
    if let Ok(rd) = std::fs::read_dir(&ssh_dir) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            if !p.is_file() {
                continue;
            }
            let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let lower = fname.to_ascii_lowercase();
            let reason = if lower.ends_with(".bak")
                || lower.contains(".bak.")
                || lower.contains(".tmp-")
            {
                Some("备份或临时文件")
            } else {
                None
            };
            let aad = SecretStore::aad_ssh(fname);
            push(p, ItemKind::Ssh, aad, reason);
        }
    }

    // 4. <oauth_dir>/mcp-token 与 <oauth_dir>/<provider>/{tokens.json, access_token, pending.json}
    if paths.oauth_dir.is_dir() {
        let mcp = paths.oauth_dir.join("mcp-token");
        push(mcp, ItemKind::OauthMcp, SecretStore::aad_oauth_mcp().to_owned(), None);
        if let Ok(rd) = std::fs::read_dir(&paths.oauth_dir) {
            let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            dirs.sort();
            for d in dirs {
                if !d.is_dir() {
                    continue;
                }
                let Some(provider) = d.file_name().and_then(|s| s.to_str()) else { continue };
                push(
                    d.join("tokens.json"),
                    ItemKind::OauthTokens,
                    SecretStore::aad_oauth_tokens(provider),
                    None,
                );
                push(
                    d.join("access_token"),
                    ItemKind::OauthAccess,
                    SecretStore::aad_oauth_access(provider),
                    None,
                );
                push(
                    d.join("pending.json"),
                    ItemKind::OauthPending,
                    SecretStore::aad_oauth_pending(provider),
                    None,
                );
            }
        }
    }

    out
}

fn backup_path_for(path: &Path, suffix: &str) -> PathBuf {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("secret");
    let candidate = path.with_file_name(format!("{fname}{suffix}"));
    if !candidate.exists() {
        return candidate;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    path.with_file_name(format!("{fname}.{ts}{suffix}"))
}

fn preserved_mode_and_owner(path: &Path, default_mode: u32) -> (u32, Option<(u32, u32)>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Ok(meta) = std::fs::metadata(path) {
            let cur = meta.permissions().mode() & 0o777;
            // 收紧过宽权限：只保留属主读写和组读，绝不放回 o+rwx 或 g+wx。
            let safe_cur = cur & 0o640;
            let mode = if safe_cur == 0 { default_mode } else { safe_cur };
            return (mode, Some((meta.uid(), meta.gid())));
        }
    }
    (default_mode, None)
}

fn apply_owner_or_parent_gid(path: &Path, owner: Option<(u32, u32)>) {
    #[cfg(unix)]
    {
        if let Some((uid, gid)) = owner {
            let _ = std::os::unix::fs::chown(path, Some(uid), Some(gid));
            return;
        }
    }
    inherit_parent_gid(path);
}

fn inherit_parent_gid(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(meta) = path.parent().and_then(|d| std::fs::metadata(d).ok()) {
            let _ = std::os::unix::fs::chown(path, None, Some(meta.gid()));
        }
    }
}

fn read_secret_input(
    kind: &str,
    name: &str,
    force_stdin: bool,
    input_override: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    if let Some(bytes) = input_override {
        return Ok(bytes.to_vec());
    }
    #[cfg(unix)]
    let is_tty = !force_stdin && unsafe { libc::isatty(libc::STDIN_FILENO) == 1 };
    #[cfg(not(unix))]
    let is_tty = false;

    if !is_tty {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取标准输入失败：{e}"))?;
        return Ok(buf);
    }

    use std::io::Write;
    let prompt = if kind == "ssh" {
        format!("请输入 {name} 的 SSH 私钥内容（结束请按 Ctrl-D）：\n")
    } else {
        format!("请输入 {name} 的凭据值（不回显，回车结束）：")
    };
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let _guard = NoEchoGuard::enter();
    if kind == "ssh" {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取私钥输入失败：{e}"))?;
        eprintln!();
        Ok(buf)
    } else {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("读取输入失败：{e}"))?;
        eprintln!();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        Ok(trimmed.as_bytes().to_vec())
    }
}

#[cfg(unix)]
struct NoEchoGuard {
    orig: Option<libc::termios>,
}

#[cfg(unix)]
impl NoEchoGuard {
    fn enter() -> Self {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                return Self { orig: None };
            }
            let orig = t;
            t.c_lflag &= !libc::ECHO;
            let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
            Self { orig: Some(orig) }
        }
    }
}

#[cfg(unix)]
impl Drop for NoEchoGuard {
    fn drop(&mut self) {
        if let Some(orig) = self.orig {
            unsafe {
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
            }
        }
    }
}

#[cfg(not(unix))]
struct NoEchoGuard;
#[cfg(not(unix))]
impl NoEchoGuard {
    fn enter() -> Self { Self }
}

fn zero_array(bytes: &mut [u8]) {
    for b in bytes {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn zero_vec(buf: &mut Vec<u8>) {
    zero_array(buf.as_mut_slice());
    buf.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(root: &Path) -> SecretsPathsConfig {
        let sec = root.join("etc/chuan/secrets");
        let oauth = root.join("var/lib/chuan/oauth");
        std::fs::create_dir_all(&sec).unwrap();
        std::fs::create_dir_all(&oauth).unwrap();
        SecretsPathsConfig {
            secrets_dir: sec.clone(),
            oauth_dir: oauth,
            weixin_credential: sec.join("weixin.json"),
            bootstrap_files: vec![sec.join("telegram_token"), sec.join("zai_key")],
        }
    }

    fn s_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn init_master_set_status_migrate_rekey_full_flow() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let master = paths.secrets_dir.join("chuan_master");

        // 1) init-master
        let out = run_with(
            &s_args(&["init-master", "--out", &master.to_string_lossy()]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(out.contains("LoadCredentialEncrypted=chuan_master"), "{out}");
        assert!(master.is_file());
        // 不带 --force 拒绝覆盖
        assert!(
            run_with(
                &s_args(&["init-master", "--out", &master.to_string_lossy()]),
                Some(paths.clone()),
                None,
            )
            .is_err()
        );

        // 2) set --kind secret & --kind ssh（输出不能泄露明文）
        let secret_val = b"super-secret-api-value-123";
        let out_set = run_with(
            &s_args(&["set", "demo_api", "--master-key", &master.to_string_lossy()]),
            Some(paths.clone()),
            Some(secret_val),
        )
        .unwrap();
        assert!(!out_set.contains("super-secret-api-value-123"), "{out_set}");
        let secret_file = paths.secrets_dir.join("demo_api");
        let store1 = SecretStore::from_key_file(&master, true).unwrap();
        assert_eq!(store1.read_token_file(&secret_file).unwrap(), "super-secret-api-value-123");

        let ssh_key = b"-----BEGIN OPENSSH PRIVATE KEY-----\nFAKE_KEY\n-----END OPENSSH PRIVATE KEY-----\n";
        let out_ssh = run_with(
            &s_args(&[
                "set",
                "vps-a",
                "--kind",
                "ssh",
                "--master-key",
                &master.to_string_lossy(),
            ]),
            Some(paths.clone()),
            Some(ssh_key),
        )
        .unwrap();
        assert!(!out_ssh.contains("FAKE_KEY"), "{out_ssh}");
        let ssh_file = paths.secrets_dir.join("ssh/vps-a");
        assert_eq!(
            store1.read_bytes(&ssh_file, &SecretStore::aad_ssh("vps-a")).unwrap(),
            ssh_key
        );

        // 3) 放入各类明文文件：bootstrap + 静态 token + weixin + oauth
        write_bytes_atomic(&paths.secrets_dir.join("telegram_token"), b"tg-boot", 0o600).unwrap();
        let plain_svc = paths.secrets_dir.join("other_svc");
        write_bytes_atomic(&plain_svc, b"plain-svc-token-999", 0o640).unwrap();
        write_bytes_atomic(
            &paths.weixin_credential,
            br#"{"accounts":[{"bot_token":"wx-tok","bot_id":"b","user_id":"u","base_url":"https://x"}]}"#,
            0o640,
        )
        .unwrap();
        write_bytes_atomic(&paths.oauth_dir.join("mcp-token"), b"mcp-tok-plain", 0o600).unwrap();
        write_bytes_atomic(
            &paths.oauth_dir.join("demo/tokens.json"),
            br#"{"access_token":"acc-1","refresh_token":"ref-1"}"#,
            0o600,
        )
        .unwrap();
        write_bytes_atomic(&paths.oauth_dir.join("demo/access_token"), b"acc-1", 0o600).unwrap();

        // dry-run 不改任何文件
        let dry_out = run_with(
            &s_args(&["migrate", "--dry-run", "--master-key", &master.to_string_lossy()]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(dry_out.contains("dry-run 完成：计划加密 5 项"), "{dry_out}");
        assert!(!SecretStore::is_encrypted(&std::fs::read(&plain_svc).unwrap()));
        assert!(!paths.secrets_dir.join("other_svc.bak").exists());

        // real migrate
        let mig_out = run_with(
            &s_args(&["migrate", "--master-key", &master.to_string_lossy()]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(mig_out.contains("迁移完成：已加密 5 项"), "{mig_out}");
        assert!(!mig_out.contains("plain-svc-token-999"), "{mig_out}");
        // bootstrap 文件与 chuan_master 必须保持明文不动
        assert_eq!(std::fs::read(&paths.secrets_dir.join("telegram_token")).unwrap(), b"tg-boot");
        // 4 个目标全已变成密文，且备份保留
        assert!(SecretStore::is_encrypted(&std::fs::read(&plain_svc).unwrap()));
        assert!(SecretStore::is_encrypted(&std::fs::read(&paths.weixin_credential).unwrap()));
        assert!(SecretStore::is_encrypted(&std::fs::read(paths.oauth_dir.join("mcp-token")).unwrap()));
        assert!(SecretStore::is_encrypted(&std::fs::read(paths.oauth_dir.join("demo/tokens.json")).unwrap()));
        assert!(SecretStore::is_encrypted(&std::fs::read(paths.oauth_dir.join("demo/access_token")).unwrap()));
        assert!(paths.secrets_dir.join("other_svc.bak").exists());

        // 4) status 无泄漏且全数校验通过
        let st = run_with(
            &s_args(&["status", "--master-key", &master.to_string_lossy()]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(st.contains("解密失败 0"), "{st}");
        assert!(!st.contains("plain-svc-token-999") && !st.contains("wx-tok") && !st.contains("ref-1"));

        // 5) rekey：生成第二把主密钥并切换
        let master2 = dir.path().join("master2.key");
        run_with(
            &s_args(&["init-master", "--hex", "--out", &master2.to_string_lossy()]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        let rekey_dry = run_with(
            &s_args(&[
                "rekey",
                "--old-key",
                &master.to_string_lossy(),
                "--new-key",
                &master2.to_string_lossy(),
                "--dry-run",
            ]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(rekey_dry.contains("dry-run 完成：计划重加密 7 项"), "{rekey_dry}");
        // old key 此时仍能解密
        assert_eq!(store1.read_token_file(&plain_svc).unwrap(), "plain-svc-token-999");

        let rekey_out = run_with(
            &s_args(&[
                "rekey",
                "--old-key",
                &master.to_string_lossy(),
                "--new-key",
                &master2.to_string_lossy(),
            ]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(rekey_out.contains("rekey 完成：已重加密 7 项"), "{rekey_out}");

        // 旧密钥再也解不开，新密钥正常解密
        assert!(store1.read_token_file(&plain_svc).is_err());
        let store2 = SecretStore::from_key_file(&master2, true).unwrap();
        assert_eq!(store2.read_token_file(&plain_svc).unwrap(), "plain-svc-token-999");
        assert_eq!(
            store2.read_bytes(&ssh_file, &SecretStore::aad_ssh("vps-a")).unwrap(),
            ssh_key
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ssh_dir_mode = std::fs::metadata(paths.secrets_dir.join("ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let ssh_file_mode = std::fs::metadata(&ssh_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(ssh_dir_mode, 0o750);
            assert_eq!(ssh_file_mode, 0o440);
        }

        // 6) 通用参数放在子命令前后都应生效
        let st_before = run_with(
            &s_args(&["--master-key", &master2.to_string_lossy(), "status"]),
            Some(paths.clone()),
            None,
        )
        .unwrap();
        assert!(st_before.contains("解密失败 0"), "{st_before}");
    }
}
