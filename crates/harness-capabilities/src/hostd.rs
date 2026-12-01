//! `chuan hostd`：唯一的提权通道（D22 的 L2）。
//!
//! 它**不懂领域语义**：不做 `pkg.install` / `unit.start` 这种动词，只做四件事——
//! 校验对端、按 argv 前缀匹配授权表、`env -i` 执行、写审计。加一种新命令只改 TOML。
//!
//! 安全前提（每一条都不能省）：
//! - socket `0660 root:chuan`，`SO_PEERCRED` 再校一次 uid（组权限只是第一道）；
//! - `env -i`，只给 PATH 与 `DEBIAN_FRONTEND`；不挂凭据目录、不继承任何 `*_KEY`；
//! - 只接受 argv 数组，不走 shell；
//! - 授权表解析失败 → 全部拒绝（fail-closed），不回退上一版。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::grants::{ArgvGrant, Grants, GrantsCache, NEVER_MOUNT, PROTECTED};

/// 单次执行的输出上限（与工具侧一致，避免把整块日志灌进上下文）
const OUTPUT_CAP: usize = 64 * 1024;
const MAX_REQ_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Clone)]
pub struct HostdConfig {
    pub socket: PathBuf,
    pub config: PathBuf,
    pub audit: PathBuf,
    /// 只接受这个 uid 的连接（install.sh 传 `id -u chuan`）
    pub allow_uid: u32,
    /// socket 的组（= 服务账号的主组），让 chuan 能在文件系统层连进来
    pub allow_gid: u32,
    /// `snapshot = "dpkg"` 的条目在执行前把包清单存到这里
    pub snapshot_dir: PathBuf,
}

#[derive(serde::Deserialize)]
struct Request {
    argv: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct Response {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
    truncated: bool,
    /// 命中的授权条目（从 1 开始），审计与工具栏对账用
    grant_index: usize,
    error: Option<String>,
    /// 执行前做的快照文件（没有就是 None）
    snapshot: Option<String>,
}

/// argv 前缀匹配：逐项相等，不做 glob、不看参数个数。
///
/// 这是这套设计公认的弱点（`apt-get install` 一条等于放行它全部参数），
/// 兜底靠"逐次审批 + `-s` 预览 + dpkg 快照"，见 D22「代价」。
pub fn match_grant<'a>(grants: &'a Grants, argv: &[String]) -> Option<(usize, &'a ArgvGrant)> {
    if !grants.elevated_ok() || argv.is_empty() {
        return None;
    }
    grants
        .elevated
        .iter()
        .enumerate()
        .find(|(_, g)| !g.argv.is_empty() && argv.starts_with(&g.argv))
        .map(|(i, g)| (i + 1, g))
}

/// 变更前把已装包清单落盘。失败不阻断（宁可真跑失败也能回滚知道原状？不——失败就说明
/// 状态不可知，仍然继续执行但记 WARN：apt 自己有事务性，回滚信息缺失是可见的代价）。
fn take_snapshot(dir: &Path, argv: &[String]) -> Option<String> {
    let _ = std::fs::create_dir_all(dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("{ts}.txt"));
    if argv.is_empty() {
        return None;
    }
    match std::process::Command::new(&argv[0]).args(&argv[1..]).env_clear()
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .output()
    {
        Ok(o) if o.status.success() => {
            if let Err(e) = std::fs::write(&path, &o.stdout) {
                tracing::warn!(error = %e, "hostd: 写 dpkg 快照失败");
                return None;
            }
            tracing::info!(path = %path.display(), argv = ?argv, "hostd: 已存变更前快照");
            Some(path.display().to_string())
        }
        Ok(o) => {
            tracing::warn!(code = ?o.status.code(), argv = ?argv, "hostd: 快照命令失败");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, argv = ?argv, "hostd: 跑不了快照命令");
            None
        }
    }
}

fn truncate(s: &mut String, truncated: &mut bool) {
    if s.len() > OUTPUT_CAP {
        let mut end = OUTPUT_CAP;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        *truncated = true;
    }
}

/// 通用安全校验（D22）：拒绝 NUL、`..`、指向强制遮蔽目录的参数，以及对 chuan 自身的 stop/disable/mask。
pub fn validate_argv(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("argv 为空".into());
    }
    for a in argv {
        if a.contains('\0') {
            return Err("参数不允许包含 NUL".into());
        }
        if Path::new(a)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("参数不允许包含 .. 路径分量：{a}"));
        }
        let candidate = a.split_once('=').map(|(_, v)| v).unwrap_or(a.as_str());
        if candidate.starts_with('/') {
            let norm = crate::grants::normalize(candidate)?;
            let canon = std::fs::canonicalize(&norm).unwrap_or_else(|_| norm.clone());
            for bad in PROTECTED.iter().chain(NEVER_MOUNT.iter()) {
                let b = Path::new(bad);
                if norm.starts_with(b) || canon.starts_with(b) {
                    return Err(format!("参数指向受保护路径 {bad}：{a}"));
                }
            }
        }
    }
    let bin = Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if bin == "systemctl" {
        let positional: Vec<&str> = argv[1..]
            .iter()
            .map(String::as_str)
            .filter(|a| !a.starts_with('-'))
            .collect();
        let has_destruct = positional
            .iter()
            .any(|a| matches!(*a, "stop" | "disable" | "mask"));
        let targets_self = positional.iter().any(|a| {
            let base = a.strip_suffix(".service").unwrap_or(a);
            matches!(base, "chuan" | "chuan-hostd")
        });
        if has_destruct && targets_self {
            return Err("拒绝停止或禁用 chuan / chuan-hostd（D22 自毁防护）".into());
        }
    }
    Ok(())
}

async fn read_capped<R: AsyncRead + Unpin>(mut r: R, cap: usize) -> std::io::Result<(String, bool)> {
    let mut kept: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = r.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if kept.len() < cap + 4 {
            let take = (cap + 4 - kept.len()).min(n);
            kept.extend_from_slice(&buf[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    let mut s = String::from_utf8_lossy(&kept).into_owned();
    truncate(&mut s, &mut truncated);
    Ok((s, truncated))
}

/// 审计：一行一条 JSONL。写失败只记日志，不影响执行结果（审计不能反过来阻断运维）。
fn audit_log(path: &Path, grant_index: usize, argv: &[String], code: Option<i32>, ms: u128) {
    let line = serde_json::json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "grant_index": grant_index,
        "argv": argv,
        "code": code,
        "ms": ms as u64,
    });
    let old = std::fs::metadata(path).ok().map(|m| m.len()).unwrap_or(0);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    if let Ok(mut f) = opts.open(path) {
        use std::io::Write;
        if old == 0 {
            // 首次创建：收紧成 0600（命令里可能带敏感参数，只给属主看）
            let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        }
        let _ = writeln!(f, "{line}");
    } else {
        tracing::warn!(path = %path.display(), "写审计失败");
    }
}

async fn handle(mut stream: UnixStream, cfg: &HostdConfig, grants: &GrantsCache) -> std::io::Result<()> {
    // 1. 对端身份：组权限之外的第二次校验
    let peer = stream.peer_cred()?;
    if peer.uid() != cfg.allow_uid {
        tracing::warn!(uid = peer.uid(), "hostd: 拒绝非服务账号的连接");
        return Ok(());
    }

    let (rd, mut wr) = stream.split();
    let mut buf = Vec::new();
    let n = BufReader::new(rd.take((MAX_REQ_BYTES + 1) as u64))
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(());
    }
    let started = Instant::now();

    let resp = if buf.len() > MAX_REQ_BYTES {
        Response {
            ok: false,
            code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            grant_index: 0,
            error: Some(format!("请求过大（上限 {MAX_REQ_BYTES} 字节）")),
            snapshot: None,
        }
    } else {
        let line = String::from_utf8_lossy(&buf);
        match serde_json::from_str::<Request>(&line) {
        Err(e) => Response {
            ok: false,
            code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            grant_index: 0,
            error: Some(format!("请求不是合法 JSON：{e}")),
            snapshot: None,
        },
        Ok(req) if req.argv.is_empty() => Response {
            ok: false,
            code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            grant_index: 0,
            error: Some("argv 为空".into()),
            snapshot: None,
        },
        Ok(req) => {
            if let Err(reason) = validate_argv(&req.argv) {
                Response {
                    ok: false,
                    code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    grant_index: 0,
                    snapshot: None,
                    error: Some(reason),
                }
            } else {
            let grants_now = grants.current();
            match match_grant(&grants_now, &req.argv) {
                None => {
                    tracing::info!(argv = ?req.argv, "hostd: 未命中授权表");
                    Response {
                        ok: false,
                        code: None,
                        stdout: String::new(),
                        stderr: String::new(),
                        truncated: false,
                        grant_index: 0,
                        snapshot: None,
                        error: Some(match grants_now.elevated_error() {
                            Some(r) => format!("提权授权不可用（{r}）——修好配置再试，不会回退旧授权"),
                            None => format!(
                                "命令不在 [[host_elevated.grant]] 里：{}。加一行业主授权后再试",
                                req.argv.join(" ")
                            ),
                        }),
                    }
                }
                Some((idx, g)) => {
                    // 快照不算提权：它由 hostd 自己决定，不需要主人再授权一条 argv。
                    let snapshot = match &g.snapshot_argv {
                        Some(argv) => take_snapshot(&cfg.snapshot_dir, argv),
                        None => None,
                    };
                    let mut cmd = tokio::process::Command::new(&req.argv[0]);
                    cmd.args(&req.argv[1..])
                        .env_clear()
                        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
                        .env("LANG", "C.UTF-8")
                        .env("DEBIAN_FRONTEND", "noninteractive")
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true);
                    let r = match cmd.spawn() {
                        Err(e) => Response {
                            ok: false,
                            code: None,
                            stdout: String::new(),
                            stderr: String::new(),
                            truncated: false,
                            grant_index: idx,
                            error: Some(format!("启动失败：{e}")),
                            snapshot: snapshot.clone(),
                        },
                        Ok(mut child) => {
                            let stdout_pipe = child.stdout.take().expect("piped");
                            let stderr_pipe = child.stderr.take().expect("piped");
                            let fut = async {
                                tokio::join!(
                                    read_capped(stdout_pipe, OUTPUT_CAP),
                                    read_capped(stderr_pipe, OUTPUT_CAP),
                                    child.wait()
                                )
                            };
                            match tokio::time::timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS), fut).await {
                                Ok((Ok((stdout, t1)), Ok((stderr, t2)), Ok(status))) => Response {
                                    ok: status.success(),
                                    code: status.code(),
                                    stdout,
                                    stderr,
                                    truncated: t1 || t2,
                                    grant_index: idx,
                                    error: None,
                                    snapshot: snapshot.clone(),
                                },
                                Ok((_, _, Err(e))) => Response {
                                    ok: false,
                                    code: None,
                                    stdout: String::new(),
                                    stderr: String::new(),
                                    truncated: false,
                                    grant_index: idx,
                                    error: Some(format!("执行失败：{e}")),
                                    snapshot: snapshot.clone(),
                                },
                                Ok((Err(e), _, _)) | Ok((_, Err(e), _)) => Response {
                                    ok: false,
                                    code: None,
                                    stdout: String::new(),
                                    stderr: String::new(),
                                    truncated: false,
                                    grant_index: idx,
                                    error: Some(format!("读取输出失败：{e}")),
                                    snapshot: snapshot.clone(),
                                },
                                Err(_) => {
                                    let _ = child.start_kill();
                                    let _ = child.wait().await;
                                    Response {
                                        ok: false,
                                        code: None,
                                        stdout: String::new(),
                                        stderr: String::new(),
                                        truncated: false,
                                        grant_index: idx,
                                        error: Some(format!("超时（{}ms）", DEFAULT_TIMEOUT_MS)),
                                        snapshot: snapshot.clone(),
                                    }
                                }
                            }
                        }
                    };
                    audit_log(&cfg.audit, idx, &req.argv, r.code, started.elapsed().as_millis());
                    r
                }
            }
            }
        }
        }
    };

    let body = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    wr.write_all(&body).await?;
    wr.write_all(b"\n").await?;
    wr.flush().await?;
    Ok(())
}

/// 入口：`chuan hostd --socket <sock> --config <toml> --audit <jsonl> --allow-uid <uid>`
pub async fn serve(cfg: HostdConfig) -> Result<(), String> {
    if let Some(dir) = cfg.socket.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建 socket 目录：{e}"))?;
    }
    // 旧的 socket 文件会让 bind 失败；先删（同目录同属主，删错了也只是自己）
    let _ = std::fs::remove_file(&cfg.socket);
    let listener = UnixListener::bind(&cfg.socket)
        .map_err(|e| format!("bind {}：{e}", cfg.socket.display()))?;
    // 0660 + root:服务组：组权限是第一道闸，SO_PEERCRED 是第二道。
    // 不 chown 的话 socket 属主是 root:root，chuan 连文件系统层都进不来。
    if cfg.allow_gid != 0 {
        let _ = std::os::unix::fs::chown(&cfg.socket, Some(0), Some(cfg.allow_gid));
    }
    let _ = std::fs::set_permissions(
        &cfg.socket,
        std::os::unix::fs::PermissionsExt::from_mode(0o660),
    );

    // 用 --allow-uid 展开 `%U`：hostd 是 root，拿自己 uid 展开会得到 /run/user/0
    let grants = Arc::new(GrantsCache::with_uid(&cfg.config, cfg.allow_uid));
    tracing::info!(
        socket = %cfg.socket.display(),
        config = %cfg.config.display(),
        allow_uid = cfg.allow_uid,
        "hostd 已启动"
    );

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(error = %e, "accept 失败");
                continue;
            }
        };
        let cfg = cfg.clone();
        let grants = Arc::clone(&grants);
        tokio::spawn(async move {
            if let Err(e) = handle(stream, &cfg, &grants).await {
                tracing::warn!(error = %e, "hostd 连接处理失败");
            }
        });
    }
}

/// 从命令行参数解析配置（`hostd` 之后的参数）
pub fn config_from_args(args: &[String]) -> Result<HostdConfig, String> {
    let mut cfg = HostdConfig {
        socket: PathBuf::from("/run/chuan/host.sock"),
        config: PathBuf::from("/etc/chuan/chuan.toml"),
        audit: PathBuf::from("/var/lib/chuan/host-access.jsonl"),
        allow_uid: 0,
        allow_gid: 0,
        snapshot_dir: PathBuf::from("/var/lib/chuan/pkg-snapshots"),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut take = |name: &str| -> Result<String, String> {
            it.next().cloned().ok_or_else(|| format!("{name} 缺少参数"))
        };
        match a.as_str() {
            "--socket" => cfg.socket = PathBuf::from(take("--socket")?),
            "--config" => cfg.config = PathBuf::from(take("--config")?),
            "--audit" => cfg.audit = PathBuf::from(take("--audit")?),
            "--allow-gid" => {
                cfg.allow_gid = take("--allow-gid")?
                    .parse()
                    .map_err(|_| "--allow-gid 需要数字".to_string())?
            }
            "--snapshot-dir" => cfg.snapshot_dir = PathBuf::from(take("--snapshot-dir")?),
            "--allow-uid" => {
                cfg.allow_uid = take("--allow-uid")?
                    .parse()
                    .map_err(|_| "--allow-uid 需要数字".to_string())?
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    if cfg.allow_uid == 0 {
        return Err("必须显式指定 --allow-uid（不允许 0）".into());
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants(toml: &str) -> Grants {
        crate::grants::from_toml(toml).unwrap()
    }

    const SAMPLE: &str = r#"
[[host_elevated.grant]]
argv = ["/usr/bin/apt-get", "install"]
approval = "once"
snapshot = "dpkg"

[[host_elevated.grant]]
argv = ["/usr/bin/systemctl", "restart"]
approval = "once"
"#;

    #[test]
    fn prefix_match_is_exact_per_item() {
        let g = grants(SAMPLE);
        let hit = match_grant(&g, &["/usr/bin/apt-get".into(), "install".into(), "-y".into()]);
        assert_eq!(hit.map(|(i, _)| i), Some(1));

        // 不是前缀就不匹配：remove 不能借用 install 的授权
        assert!(match_grant(&g, &["/usr/bin/apt-get".into(), "remove".into()]).is_none());
        // 只用第一个词也不匹配（argv 前缀要逐项相等）
        assert!(match_grant(&g, &["/usr/bin/apt-get".into()]).is_none());
    }

    #[test]
    fn locked_table_allows_nothing() {
        let g = Grants::locked("配置写坏了");
        assert!(match_grant(&g, &["/usr/bin/apt-get".into(), "install".into()]).is_none());
    }

    #[test]
    fn args_require_non_root_uid() {
        let a: Vec<String> = vec![
            "--socket".into(),
            "/tmp/s".into(),
            "--allow-uid".into(),
            "996".into(),
        ];
        let cfg = config_from_args(&a).unwrap();
        assert_eq!(cfg.allow_uid, 996);
        assert_eq!(cfg.socket, PathBuf::from("/tmp/s"));

        let bad: Vec<String> = vec!["--allow-uid".into(), "0".into()];
        assert!(config_from_args(&bad).is_err(), "uid 0 必须被拒");
    }

    #[test]
    fn output_truncation_respects_char_boundary() {
        let mut s = "汉".repeat(OUTPUT_CAP); // 3 字节/字，保证会截断
        let mut t = false;
        truncate(&mut s, &mut t);
        assert!(t);
        assert!(s.len() <= OUTPUT_CAP);
        assert!(std::str::from_utf8(s.as_bytes()).is_ok());
    }

    #[test]
    fn validate_argv_blocks_self_destruct_and_protected_paths() {
        assert!(validate_argv(&[
            "/usr/bin/systemctl".into(),
            "stop".into(),
            "chuan.service".into()
        ])
        .is_err());
        assert!(validate_argv(&[
            "/usr/bin/systemctl".into(),
            "disable".into(),
            "chuan-hostd".into()
        ])
        .is_err());
        // restart 与无关服务允许通过通用校验（是否放行仍看 grant 表）
        assert!(validate_argv(&[
            "/usr/bin/systemctl".into(),
            "restart".into(),
            "cups".into()
        ])
        .is_ok());
        assert!(validate_argv(&["/bin/cat".into(), "/etc/chuan/secrets/k".into()]).is_err());
        assert!(validate_argv(&["/bin/cat".into(), "/var/log/../etc/passwd".into()]).is_err());
    }
}
