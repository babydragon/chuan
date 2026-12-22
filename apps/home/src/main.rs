//! chuan 入口。配置优先级：CLI > 环境变量 > TOML > 内置默认。
//!
//! 用法：
//!   chuan [--config <toml>] [--provider <p>] [--model <m>] [--db <path>]
//!   chuan oauth-mcp <manifest|begin|finish|status|refresh|serve> ...
//!   chuan backup [...]

mod any_driver;
mod backup;
mod command_admin;
mod config;
mod oauth_mcp;
mod model_pick;
mod model_window;
mod offsets;
mod secrets_cli;
mod system_prompt;
mod workspace_gc;

use std::sync::Arc;

use harness_capabilities::{
    CapabilityTool, DelegateTool, DiskRoles, ExecTool, FilesTool, GrantsCache, LanCommandTool,
    ElevatedClient, ElevatedTool, HostEnv, HostTool,
    HttpServiceTool, InstallTool, KeepTool, McpCallTool, McpHub,
    KbFileTool, KbForgetTool, KbIngestTool, KbListTool, KbOutlineSetTool, KbOutlineTool,
    KbReadTool, KbSearchTool, KbSelectTool, PublishPlaybookTool, RollbackPlaybookTool,
    NetLogTool, MemoryListTool, OauthManifestTool, PlaybookTool, PublishSkillTool, ReadTool, RememberTool, RemindersTool, RemindTool,
    RoleTool,
    RollbackSkillTool, RunSkillTool, SandboxProfile, SendFileTool, ServiceTool, SkillCatalog, SshTool, SysTool, TaskTool,
    WebFetchTool,
    WriteTool,
};
use harness_channels::offsets::OffsetStore;
use harness_channels::telegram::http::HttpApi;
use harness_channels::telegram::{TelegramChannel, TelegramConfig};
use harness_channels::weixin::http::HttpApi as WeixinHttpApi;
use harness_channels::weixin::{Account, Accounts, WeixinChannel, WeixinConfig};
use harness_kernel::{ActorConfig, Channel, ConversationActor, Store, ToolRegistry};
use harness_store::SqliteStore;
use offsets::StoreOffsets;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 配置类错误：直接退出码 2。unit 里配了 `RestartPreventExitStatus=2`，
/// 所以「凭据缺失 / 身份为空」这类**重启一万次也没用**的错误不会把服务打成 failed 循环。
fn die_config(msg: impl std::fmt::Display) -> ! {
    eprintln!("配置错误: {msg}");
    std::process::exit(2);
}

/// 回收站目录：自改（服务/角色/规范）与被删资料的原件。
/// 统一按 `[trash] keep_days` 过期清理，避免"删了但永远占盘"。
fn trash_dirs(cfg: &config::Config) -> Vec<std::path::PathBuf> {
    let c = std::path::PathBuf::from(&cfg.config_dir);
    vec![
        std::path::PathBuf::from(&cfg.library_dir).join(".trash"),
        c.join("services.d/.trash"),
        c.join("roles/.trash"),
        c.join("playbooks/.trash"),
    ]
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 之前没装 subscriber：所有 tracing::* 都被丢掉了，卡住时无迹可查。
    // 默认 info，可用 RUST_LOG 覆盖；stderr 会被 systemd 收进 journald。
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    // 子命令：`chuan hostd ...`（root 单元，D22 的 L2）。它不是应用主流程，
    // 只做「argv 授权表 + env -i + 审计」，见 capabilities::hostd。
    let argv: Vec<String> = std::env::args().collect();
    if matches!(argv.get(1).map(String::as_str), Some("--version" | "-V")) {
        println!("chuan {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if argv.get(1).map(|s| s.as_str()) == Some("hostd") {
        let rest = &argv[2..];
        let cfg = match harness_capabilities::hostd::config_from_args(rest) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("hostd 参数错误：{e}");
                std::process::exit(2);
            }
        };
        return match harness_capabilities::hostd::serve(cfg).await {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("hostd 启动失败：{e}");
                std::process::exit(1);
            }
        };
    }

    if argv.get(1).map(String::as_str) == Some("oauth-mcp") {
        if let Err(e) = oauth_mcp::run(&argv[2..]).await {
            eprintln!("oauth-mcp: {e}");
            std::process::exit(2);
        }
        return Ok(());
    }

    if let Some(sec_args) = extract_subcommand(&argv, "secrets") {
        if let Err(e) = secrets_cli::run(&sec_args) {
            eprintln!("secrets: {e}");
            std::process::exit(2);
        }
        return Ok(());
    }

    let cli = match config::Cli::parse(std::env::args()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    if cli.command.as_deref() == Some("weixin-login") {
        use harness_channels::weixin::login::{Hooks, qr_login};
        // 只读 [weixin]/[proxy]：登录时配置还没填全，不能走全量校验
        let lc = match config::login_config(&cli) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("配置错误: {e}");
                std::process::exit(2);
            }
        };
        let credential_path = lc.credential_file.clone();
        let proxy = lc.proxy.clone();
        // 渲染在应用层：通道层只给二维码内容
        let hooks = Hooks {
            on_qr: Box::new(|img: &str| {
                println!("二维码内容：{img}\n");
                match qrcode::QrCode::new(img.as_bytes()) {
                    Ok(code) => {
                        let art = code
                            .render::<qrcode::render::unicode::Dense1x2>()
                            .quiet_zone(true)
                            .build();
                        println!("{art}");
                    }
                    Err(e) => println!("（终端渲染失败：{e}；请用上面的字符串自行生成二维码）"),
                }
                println!("用手机微信扫描上面的码（8 分钟内有效）。");
            }),
            ask_code: Box::new(|| {
                use std::io::Write;
                print!("手机上要求输入验证码，请输入：");
                std::io::stdout().flush().ok();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).ok()?;
                Some(line.trim().to_owned())
            }),
        };
        let cred = qr_login("https://ilinkai.weixin.qq.com", proxy.as_deref(), hooks)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        let path = std::path::Path::new(&credential_path);
        let secrets = harness_capabilities::SecretStore::from_env()
            .unwrap_or_else(|e| die_config(format!("加载主密钥失败：{e}")));
        // 合并而不是覆盖：同一个微信号重扫 → 更新那一条；新的人 → 追加
        let mut book = match load_weixin_accounts(path, &secrets) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Accounts::default(),
            Err(e) => die_config(format!("读取 {credential_path} 失败：{e}")),
        };
        let who = cred.user_id.clone();
        let bot = cred.bot_id.clone();
        book.upsert(cred);
        save_weixin_accounts(&book, path, &secrets)
            .map_err(|e| -> Box<dyn std::error::Error> {
                format!("写凭据 {credential_path} 失败：{e}").into()
            })?;
        println!("\n登录成功：{credential_path}（0640，归属跟随目录）");
        println!("账号簿里现在有 {} 个微信账号", book.accounts.len());
        println!("  bot  : {bot}");
        println!("  主人 : {who}");
        println!("\n下一步（两处配置，改完重启）：");
        println!("  1) [channels] enabled 里加上 \"weixin\"");
        println!(
            "  2) [identity] 里对应的人，channels 加上 \"weixin:{}\"",
            who
        );
        println!("  3) systemctl restart chuan");
        return Ok(());
    }

    let cfg = match config::load(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置错误: {e}");
            std::process::exit(2);
        }
    };

    if let Some(parent) = std::path::Path::new(&cfg.db).parent() {
        std::fs::create_dir_all(parent)?;
    }


    if cli.backup {
        return cmd_backup(&cfg).await;
    }
    daemon(&cfg).await
}

async fn cmd_backup(cfg: &config::Config) -> Result<(), Box<dyn std::error::Error>> {
    let store = SqliteStore::open(&cfg.db).await?;
    let policy = backup::BackupPolicy {
        dir: cfg.backup_dir.clone().into(),
        keep_days: cfg.backup_keep_days,
        keep_min: cfg.backup_keep_min,
        max_total_mb: cfg.backup_max_mb,
    };
    std::fs::create_dir_all(&policy.dir)?;
    let target = backup::next_path(&policy.dir);
    store.backup_to(target.clone()).await?;
    let removed = backup::prune(&policy)?;
    println!(
        "backup: {} · pruned {removed} · keep_days={} keep_min={} max={}MB",
        target.display(),
        policy.keep_days,
        policy.keep_min,
        policy.max_total_mb
    );
    Ok(())
}

async fn daemon(cfg: &config::Config) -> Result<(), Box<dyn std::error::Error>> {
    // 单实例
    if let Some(parent) = std::path::Path::new(&cfg.lock).parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_file = std::fs::OpenOptions::new().create(true).write(true).open(&cfg.lock)?;
    {
        use std::os::unix::io::AsRawFd;
        if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            eprintln!("another instance is running (lock {})", cfg.lock);
            std::process::exit(1);
        }
    }

    let store = Arc::new(SqliteStore::open(&cfg.db).await?);
    let recovered = store.recover().await?;
    if recovered > 0 {
        println!("recovered {recovered} unfinished tool call(s)");
    }
    // 被杀掉的 run 补一条 interrupted，账本里不留"永远不结束"的 run；
    // 同时给用户留一句提示——重启导致的静默丢失，事后没人能发现。
    if let Ok(open) = store.open_runs().await {
        for (conv, run) in open {
            if let Ok(mut tx) = store.begin_write().await {
                let _ = tx
                    .append(harness_kernel::NewEvent {
                        conv: conv.clone(),
                        run: run.clone(),
                        turn: None,
                        kind: harness_kernel::EventKind::RunFinished,
                        payload: serde_json::json!({ "status": "interrupted" }),
                        dedupe_key: Some(format!("interrupted-{}", run.0)),
                    })
                    .await;
                let _ = tx.commit().await;
            }
            harness_kernel::notice::enqueue_restart(&*store, &conv).await;
        }
    }

    // 代理：CHUAN_PROXY 优先（兼容旧用法），否则用 [proxy] url。
    // 注意微信是**国内直连**，正常情况下不需要代理（docs/WEIXIN.md）。
    let tg_proxy = std::env::var("CHUAN_PROXY")
        .ok()
        .or_else(|| cfg.proxy.url.clone());

    // 空身份表 = 谁都不能用（D26）。放在这里而不是 config::load，
    // 否则 `weixin-login` 也会被挡住——而那时恰恰还没有 id 可填。
    if cfg.identity.users.is_empty() {
        die_config(
            "[identity] 里没有任何绑定：至少要有一条 [[identity.user]] + channels = [\"telegram:<id>\"]，\
             否则所有消息都会被当成未授权",
        );
    }

    match cfg.secrets.fingerprint() {
        Some(fp) => println!("secrets: CHUAN_SEC_V1 (fingerprint={fp})"),
        None => println!("secrets: plaintext-compat (未加载 chuan_master)"),
    }

    let mut channels: Vec<Arc<dyn Channel>> = Vec::new();
    for name in &cfg.enabled_channels {
        // 外部适配器优先：同名时由 socket 实现接管（D44，便于微信平滑迁移）
        if let Some(ad) = cfg.channel_adapters.iter().find(|a| &a.id == name) {
            let ch = harness_channels::socket::SocketChannel::bind(
                ad.clone(),
                std::path::PathBuf::from(&cfg.media_dir),
            )
            .unwrap_or_else(|e| die_config(format!("适配器 {name}: {e}")));
            channels.push(Arc::new(ch) as Arc<dyn Channel>);
            continue;
        }
        match name.as_str() {
        "weixin" => {
            let book = match load_weixin_accounts(
                std::path::Path::new(&cfg.weixin_credential),
                &cfg.secrets,
            ) {
                Ok(b) => b,
                Err(e) => die_config(format!(
                    "读取微信凭据 {} 失败：{e}（先跑 `chuan weixin-login`）",
                    cfg.weixin_credential
                )),
            };
            if book.accounts.is_empty() {
                die_config(format!(
                    "微信凭据 {} 里没有任何账号（先跑 `chuan weixin-login`）",
                    cfg.weixin_credential
                ));
            }
            let mut accs = Vec::new();
            for c in &book.accounts {
                if c.bot_token.is_empty() || c.user_id.is_empty() {
                    die_config(format!("微信凭据里有一条缺 bot_token 或 user_id：{}", c.bot_id));
                }
                let api = Arc::new(WeixinHttpApi::new(
                    c.bot_token.clone(),
                    c.base_url.clone(),
                    tg_proxy.as_deref(),
                )?);
                accs.push(Account {
                    user_id: c.user_id.clone(),
                    bot_id: c.bot_id.clone(),
                    api,
                });
            }
            println!("weixin: {} 个账号", accs.len());
            let offsets = Arc::new(StoreOffsets::new(Arc::clone(&store), "wx.buf"));
            channels.push(Arc::new(WeixinChannel::new(
                accs,
                offsets as Arc<dyn OffsetStore>,
                WeixinConfig {
                    media_dir: std::path::PathBuf::from(&cfg.media_dir),
                    stale_after_s: cfg.weixin_stale_s,
                    cursor_key: "wx.buf".into(),
                },
            )) as Arc<dyn Channel>);
        }
        "telegram" => {
            let api = Arc::new(HttpApi::with_proxy(cfg.token.clone(), tg_proxy.as_deref())?);
            let offsets = Arc::new(StoreOffsets::new(Arc::clone(&store), "tg.offset"));
            channels.push(Arc::new(TelegramChannel::new(
                api,
                offsets as Arc<dyn OffsetStore>,
                TelegramConfig {
                    media_dir: std::path::PathBuf::from(&cfg.media_dir),
                    stale_after_s: cfg.stale_after_s,
                },
            )) as Arc<dyn Channel>);
        }
        other => die_config(format!("未实现的通道：{other}")),
        }
    }
    println!(
        "channels: {:?}",
        channels.iter().map(|c| c.id().0.clone()).collect::<Vec<_>>()
    );

    std::fs::create_dir_all(&cfg.workspace)?;
    // 上次异常退出可能留下技能网关的 socket 目录（D41）：超过 1 小时的清掉。
    harness_capabilities::GatewaySession::sweep(&cfg.workspace);
    std::fs::create_dir_all(&cfg.media_dir)?;
    std::fs::create_dir_all(&cfg.library_dir)?;
    let gc = workspace_gc::sweep_now(
        std::path::Path::new(&cfg.workspace),
        cfg.workspace_keep_days,
        cfg.workspace_max_mb,
    );
    let mgc = workspace_gc::sweep_now(
        std::path::Path::new(&cfg.media_dir),
        cfg.media_keep_days,
        0,
    );
    // 回收站：自改（service/role/playbook）与被删资料的原件，过期才真删
    let trash_dirs = trash_dirs(&cfg);
    let mut trash_files = 0usize;
    for d in &trash_dirs {
        trash_files += workspace_gc::sweep_now(d, cfg.trash_keep_days, 0).removed_files;
    }
    if trash_files > 0 {
        println!(
            "trash gc: 彻底删除 {} 个过期文件（保留 {} 天）",
            trash_files, cfg.trash_keep_days
        );
    }
    if mgc.removed_files > 0 {
        println!("media gc: 删除 {} 个附件", mgc.removed_files);
    }
    if gc.removed_files > 0 {
        println!(
            "workspace gc: 删除 {} 个文件 / {} KB，保留 {} 个 / {} KB",
            gc.removed_files,
            gc.removed_bytes / 1024,
            gc.kept_files,
            gc.kept_bytes / 1024
        );
    }
    std::fs::create_dir_all(&cfg.inbox)?;
    std::fs::create_dir_all(&cfg.skills_dir)?;
    std::fs::create_dir_all(&cfg.playbooks_dir)?;

    // 运行时目录：venv 一次建好，之后只读挂进沙盒
    let rt = std::path::PathBuf::from(&cfg.runtime_dir);
    std::fs::create_dir_all(rt.join("py"))?;
    std::fs::create_dir_all(rt.join("node"))?;

    // 只判断 `bin/python3` 在不在会漏掉半成品：`ensurepip` 缺失时 venv 会创建出
    // 一个能跑但没有 pip 的目录，之后永远走"已存在"分支，install_deps 永久不可用。
    // 所以探针换成真的跑一次 `python3 -m pip --version`。
    let py = rt.join("py");
    match venv_probe(&py) {
        Ok(()) => allow_system_site_packages(&py),
        Err(reason) => {
            if py.join("bin/python3").exists() {
                println!("runtime: venv 不可用（{reason}），重建 {}", py.display());
            } else {
                println!("runtime: 创建 venv {}", py.display());
            }
            // --system-site-packages：apt 装在系统里的包（numpy/Pillow 这类大件）也能直接用，
            // 不必为它们在 riscv64 上现场编译。pip 装的包仍在 /py 里，优先命中。
            // 对已存在的目录重跑是安全的：会重写 bin/ 并重新执行 ensurepip，pip 包保留。
            let ok = std::process::Command::new("python3")
                .arg("-m")
                .arg("venv")
                .arg("--system-site-packages")
                .arg(&py)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                eprintln!("runtime: venv 创建失败，install_deps(pip) 将不可用");
                eprintln!(
                    "  → 多半缺 ensurepip：apt install python3-venv（Debian 系也可能是 python3.13-venv）"
                );
            } else if let Err(e) = venv_probe(&py) {
                eprintln!("runtime: venv 建好了但仍不可用（{e}）；install_deps(pip) 将不可用");
            } else {
                allow_system_site_packages(&py);
            }
        }
    }
    let skills = SkillCatalog::new(&cfg.skills_dir);
    // 所有 lane 共用同一份遮蔽配置：凭据目录不因 lane 不同而露出（D18）
    let sandbox = SandboxProfile::new(cfg.config_dir.join("secrets"));
    let env = sandbox.offline(
        &cfg.workspace,
        &cfg.inbox,
        &cfg.skills_dir,
        &cfg.media_dir,
        cfg.sandbox_mounts.clone(),
        &cfg.runtime_dir,
    );
    // KB 与记忆用同一个检索端口：工具在构造期拿到它，内核不需要认识 KB（不变量 15）
    let retriever: Arc<dyn harness_kernel::Retriever> =
        Arc::new(harness_store::Fts5Retriever::new(Arc::clone(&store)));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(ReadTool));
    tools.register(Arc::new(WriteTool));
    tools.register(Arc::new(ExecTool::sandboxed().with_proxy(cfg.proxy.clone())));
    // 内网调试 lane：有网卡，逐条审批；看不到宿主文件，但能读只读运行时（/py、/node）
    let lan_env: Arc<dyn harness_kernel::ExecutionEnv> = Arc::new(sandbox.lan(
        &cfg.workspace,
        cfg.sandbox_mounts.clone(),
        &cfg.runtime_dir,
    ));
    tools.register(Arc::new(ExecTool::lan(Arc::clone(&lan_env)).with_proxy(cfg.proxy.clone())));
    // 命令条目（D31）：同一条 lane，但不经 shell、参数域封闭，命中即免审批
    tools.register(Arc::new(LanCommandTool::new(
        Arc::new(harness_capabilities::CommandCache::new(&cfg.commands_dir)),
        Arc::clone(&lan_env),
        &cfg.workspace,
        &cfg.lan_log,
    )));
    // 装包 lane：有网络，只把运行时目录挂成可写（/rt）
    tools.register(Arc::new(InstallTool::new(
        Arc::new(sandbox.install(&cfg.workspace, &cfg.runtime_dir)),
        cfg.pip_index.clone(),
        cfg.npm_registry.clone(),
    )
    .with_proxy(cfg.proxy.clone())));
    tools.register(Arc::new(RememberTool::default().with_identity(Arc::clone(&cfg.identity))));
    tools.register(Arc::new(MemoryListTool::default().with_identity(Arc::clone(&cfg.identity))));
    tools.register(Arc::new(SendFileTool));
    tools.register(KeepTool::new(&cfg.library_dir));
    tools.register(FilesTool::new(&cfg.library_dir));
    // 资料库：原件入库 → 按页检索 → 取原页图
    tools.register(KbIngestTool::new(&cfg.library_dir, &cfg.media_dir));
    tools.register(KbSearchTool::new(Arc::clone(&retriever)));
    tools.register(Arc::new(KbReadTool));
    tools.register(KbFileTool::new(&cfg.library_dir));
    tools.register(Arc::new(KbListTool));
    tools.register(KbForgetTool::new(&cfg.library_dir));
    tools.register(Arc::new(KbOutlineSetTool));
    tools.register(Arc::new(KbOutlineTool));
    tools.register(Arc::new(KbSelectTool));
    tools.register(Arc::new(
        RemindTool::new(cfg.tz_offset_min)
            .with_skills(Arc::clone(&skills))
            .with_identity(Arc::clone(&cfg.identity)),
    ));
    // 只读的查看入口：与 remind 拆开，查一眼不该弹审批卡
    tools.register(Arc::new(
        RemindersTool::new(cfg.tz_offset_min).with_identity(Arc::clone(&cfg.identity)),
    ));
    tools.register(WebFetchTool::with_proxy(&cfg.net_log, &cfg.proxy)?);
    // http / mcp / service 三个工具常驻：agent 才能在运行时自己接新服务
    let mcp = McpHub::new(cfg.mcp_servers.clone());
    if !mcp.is_empty() {
        let names: Vec<&str> = cfg.mcp_servers.iter().map(|s| s.name.as_str()).collect();
        println!("mcp servers: {}", names.join(", "));
        mcp.connect_all().await;
    }
    tools.register(McpCallTool::new(Arc::clone(&mcp), &cfg.net_log));
    if !cfg.services.is_empty() {
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        println!("http services: {}", names.join(", "));
    }
    let http_svc = HttpServiceTool::with_proxy(cfg.services.clone(), &cfg.net_log, &cfg.proxy)?;
    http_svc.set_secrets(cfg.secrets.clone());
    tools.register(Arc::clone(&http_svc) as Arc<dyn harness_kernel::Tool>);
    let ssh_tool = SshTool::new(cfg.ssh_hosts.clone(), &cfg.ssh_log);
    ssh_tool.set_secrets(cfg.secrets.clone());
    if !cfg.ssh_hosts.is_empty() {
        let names: Vec<&str> = cfg.ssh_hosts.iter().map(|h| h.name.as_str()).collect();
        println!("ssh hosts: {}", names.join(", "));
    }
    tools.register(Arc::clone(&ssh_tool) as Arc<dyn harness_kernel::Tool>);
    // OAuth helper 把 access_token 写在 <state>/oauth/<provider>/ 下；
    // 那是第二个合法凭据来源（helper 可写、核心只读），`service add` 要认它。
    let state_root = std::path::Path::new(&cfg.db)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/chuan"));
    let mut svc_tool = ServiceTool::new(
        cfg.config_dir.join("services.d"),
        cfg.config_dir.join("secrets"),
        Arc::clone(&mcp),
        Arc::clone(&http_svc),
    )
    .with_oauth_root(state_root.join("oauth"))
    .with_secrets(cfg.secrets.clone())
    .with_ssh(Arc::clone(&ssh_tool))
    .with_proxy(cfg.proxy.clone());
    if let Ok(cred_dir) = std::env::var("CREDENTIALS_DIRECTORY") {
        let trimmed = cred_dir.trim();
        if !trimmed.is_empty() {
            svc_tool = svc_tool.with_credentials_root(std::path::PathBuf::from(trimmed));
        }
    }
    tools.register(svc_tool);
    // OAuth provider 清单（改自身 → 审批）：装完不用重启，helper 每次调用都重读。
    // 目录跟 services.d 同级（D48）：配置在 <config>，token 状态在 <state>。
    tools.register(
        OauthManifestTool::new(
            cfg.config_dir.join("oauth/providers.d"),
            state_root.join("oauth"),
        )
        .with_secret_roots(vec![
            cfg.config_dir.join("secrets"),
            cfg.config_dir.join("oauth"),
        ])
        .with_workspace(&cfg.workspace),
    );
    tools.register(NetLogTool::new(&cfg.net_log));
    let playbook_builtins = vec![
        ("import-skill", crate::system_prompt::IMPORT),
        ("distill", crate::system_prompt::DISTILL),
        ("schedule-job", crate::system_prompt::SCHEDULE_JOB),
        ("webhook", crate::system_prompt::WEBHOOK),
        ("capability", crate::system_prompt::CAPABILITY),
        ("timer", crate::system_prompt::TIMER),
        ("service", crate::system_prompt::SERVICE),
        ("service-gateway", crate::system_prompt::SERVICE_GATEWAY),
        ("oauth-provider", crate::system_prompt::OAUTH_PROVIDER),
    ];
    let playbook_topics: Vec<&'static str> = playbook_builtins.iter().map(|(k, _)| *k).collect();
    tools.register(PlaybookTool::new(&cfg.playbooks_dir, playbook_builtins));
    tools.register(PublishPlaybookTool::new(&cfg.playbooks_dir, playbook_topics));
    tools.register(RollbackPlaybookTool::new(&cfg.playbooks_dir));
    let skill_net_env: Arc<dyn harness_kernel::ExecutionEnv> =
        Arc::new(sandbox.skill_net(
            &cfg.workspace,
            &cfg.inbox,
            &cfg.skills_dir,
            cfg.sandbox_mounts.clone(),
            &cfg.runtime_dir,
        ));
    tools.register(Arc::new(
        RunSkillTool::new(Arc::clone(&skills))
            .with_network(Arc::clone(&skill_net_env))
            .with_services(Arc::clone(&http_svc)),
    ));
    tools.register(Arc::new(
        PublishSkillTool::new(Arc::clone(&skills))
            .with_network(Arc::clone(&skill_net_env))
            .with_services(Arc::clone(&http_svc)),
    ));
    tools.register(Arc::new(RollbackSkillTool::new(Arc::clone(&skills))));
    // 子 agent 委托（D19）。tier=1：子 agent 的工具集里没有它。
    tools.register(Arc::new(DelegateTool));
    // 父 agent 自己管理后台任务（查/停）；子 agent 拿不到（tier=1）。
    tools.register(Arc::new(TaskTool));
    // 宿主只读观测（D22 L3）：/proc、/sys 进程内读；units/journal 走固定命令直连（不经 bwrap）
    tools.register(Arc::new(SysTool));
    // 宿主执行（D22 L1）：可见范围由 [host.path] 定，按 mtime 热加载，改完不用重启
    let grants = Arc::new(GrantsCache::new(
        cfg.config_path
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("/etc/chuan/chuan.toml")),
    ));
    // `[sandbox] mounts` 里 ro = false 的条目和 `[host.path]` 的 rw 是同一个坑：
    // 源挂载在本进程里只读时，bwrap 的 --bind 只能继承 ro（`ProtectSystem=strict`
    // 没放开它）。启动就把话说明白，别等一次失败的写入去猜是 NAS 还是挂载参数。
    for m in cfg.sandbox_mounts.iter().filter(|m| !m.ro) {
        if let Some(view) = harness_capabilities::grants::covering_mount(&m.src) {
            if view.ro {
                tracing::warn!(
                    src = %m.src.display(),
                    mount = %view.mountpoint.display(),
                    "沙盒挂载标了可写，但源路径所在的挂载在本进程里是只读：沙盒里写入会 EROFS；\
                     把该路径写进服务单元的 ReadWritePaths（改 unit 后要 daemon-reload + restart）"
                );
            }
        }
    }
    // 审计与 hostd 写同一个文件（谁在什么时候动了宿主，一个 jq 就能看全）
    let host_audit = std::path::Path::new(&cfg.db)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/var/lib/chuan"))
        .join("host-access.jsonl");
    tools.register(Arc::new(HostTool::new(
        Arc::new(HostEnv::new(&cfg.workspace, Arc::clone(&grants))),
        Arc::clone(&grants),
        host_audit,
    )));
    // 提权通道的通用客户端：能跑什么全看 [[host_elevated.grant]]（没有发行版语义）。
    // 没有 chuan-hostd 就没有这条路；域默认 deny，要显式设成 ask 才可用。
    tools.register(Arc::new(ElevatedTool::new(
        ElevatedClient::new(
            std::env::var("CHUAN_HOSTD_SOCK").unwrap_or_else(|_| "/run/chuan/host.sock".into()),
        ),
        Arc::clone(&grants),
    )));
    // 权限申请（只写草稿，不改配置）：agent 被卡住时的唯一出口
    let capability_drafts = cfg.config_dir.join("capabilities");
    tools.register(Arc::new(
        CapabilityTool::new(&capability_drafts, Arc::clone(&grants))
            .with_commands(cfg.commands_dir.clone()),
    ));
    // 命令条目的安装器（D31）：只在主人批准后被内核调用，落 `commands.d/`
    let command_admin: Arc<dyn harness_kernel::CommandAdmin> =
        Arc::new(command_admin::CommandFiles::new(
            cfg.commands_dir.clone(),
            capability_drafts.join("commands"),
        ));
    // 角色管理（SelfModify → 逐次审批）：agent 可以注册"小弟"，主人批过才生效。
    tools.register(Arc::new(
        RoleTool::new(&cfg.roles_dir).with_allowed(cfg.agents.tools.clone()),
    ));

    let driver = any_driver::build(
        &cfg.provider,
        cfg.base_url.as_deref(),
        cfg.model.as_deref(),
        &cfg.api_key,
        cfg.llm_proxy.as_deref(),
        cfg.max_retries,
        cfg.retry_backoff_ms,
    )?;

    println!(
        "chuan {} · app={} · tz={} · db={} · provider={} · allowed={:?}",
        env!("CARGO_PKG_VERSION"),
        cfg.app_name,
        cfg.timezone,
        cfg.db,
        cfg.provider,
        cfg.identity.users.len()
    );
    println!(
        "sandbox: /ws(可写) /inbox(只读) /skills(只读) /media(只读) ← {} · skills={} · media={}",
        cfg.inbox, cfg.skills_dir, cfg.media_dir
    );
    if let Some(url) = &cfg.proxy.url {
        println!(
            "proxy: {}（沙盒={:?} web_fetch={:?} 服务={:?}）",
            url, cfg.proxy.sandbox, cfg.proxy.web_fetch, cfg.proxy.services
        );
    }
    println!(
        "context: 窗口 {} · 历史预算 {}（{}） · 来源 {}{}",
        if cfg.context_window > 0 {
            cfg.context_window.to_string()
        } else {
            "未知（用兜底 24000）".to_owned()
        },
        cfg.context_budget_tokens,
        cfg.context_budget_source,
        cfg.model_window_source,
        cfg.model_info.map(|i| {
            let mut caps = vec!["文本"];
            if i.supports_image() {
                caps.push("图片");
            }
            if i.supports_video() {
                caps.push("视频");
            }
            if i.supports_audio() {
                caps.push("音频");
            }
            format!(" · 模型能力：{}", caps.join("/"))
        })
        .unwrap_or_default()
    );
    println!(
        "vision: {}",
        if cfg.vision {
            "on（图片会作为多模态内容发给模型厂商，≤4 张/轮）"
        } else {
            "off（只给图片路径）"
        }
    );
    if !cfg.sandbox_mounts.is_empty() {
        let list: Vec<String> = cfg
            .sandbox_mounts
            .iter()
            .map(|m| format!("{}→{}{}", m.src.display(), m.dst.display(), if m.ro { "(ro)" } else { "(rw)" }))
            .collect();
        println!("sandbox mounts: {}", list.join(", "));
    }

    let actor = Arc::new(ConversationActor::with_channels(
        Arc::clone(&store),
        Arc::new(driver),
        Arc::new(tools),
        Arc::new(env),
        channels.clone(),
        ActorConfig {
            memory_inject_limit: cfg.memory_inject_limit,
            model: cfg.model.clone().unwrap_or_else(|| cfg.provider.clone()),
            max_turns: cfg.max_turns,
            wall_clock_ms: cfg.wall_clock_ms,
            lanes: harness_kernel::Lanes::new(cfg.lane_limits),
            agents: cfg.agents.clone(),
            workspace_root: cfg.workspace.clone(),
            system_prompt: cfg.system_prompt.clone(),
            policy: cfg.policy.clone(),
            context_budget_tokens: cfg.context_budget_tokens,
            context_window: cfg.context_window,
            skill_source: Some(Arc::clone(&skills) as Arc<dyn harness_kernel::SkillSource>),
            tool_source: if mcp.is_empty() {
                None
            } else {
                Some(Arc::clone(&mcp) as Arc<dyn harness_kernel::SkillSource>)
            },
            distill_prompt: cfg.distill_prompt.clone(),
            tz_offset_min: cfg.tz_offset_min,
            budget: cfg.budget,
            roles: Some(Arc::new(DiskRoles::new(&cfg.roles_dir))
                as Arc<dyn harness_kernel::RoleSource>),
            identity: Arc::clone(&cfg.identity),
            commands: Some(Arc::clone(&command_admin)),
            vision: cfg.vision,
            proxy_hint: cfg.proxy.url.as_ref().map(|url| {
                format!(
                    "宿主代理：{url}。只有这两条路能用到它：\n\
                     - `lan_exec(proxy=true)`：注入 http_proxy/https_proxy；该 lane 里 127.0.0.1 就是宿主。\n\
                     - `web_fetch`：有 `proxy` 参数；不传则先直连，失败自动重试代理。\n\
                     离线 `exec` 没有网络（也没有 proxy 参数），不要在它里面调外网。\n\
                     国内站点直连更快，不要默认开代理；代理地址不要写进技能或记忆，以本段为准。"
                )
            }),
            host_paths: Some(format!(
                "宿主路径（你在沙盒里看不到，只用于回答“该放哪/在哪改”；不要试图读取，也永远不要索取凭据内容）：\n\
                 - 凭据目录：{secrets}/（每个服务一个文件；SSH 私钥放 {secrets}/ssh/<name>，由主人创建）\n\
                 - 配置文件：{config}/chuan.toml；运行期新增的服务/SSH 主机：{config}/services.d/<name>.toml\n\
                 - playbook：{config}/playbooks/<topic>.md（用 playbook 工具取）\n\
                 - 技能：{skills}（用 publish_skill / rollback_skill 管理）\n\
                 - 文件库：{files}；聊天附件：{media}\n\
                 - 工作区（沙盒内 /ws）：{ws}",
                secrets = cfg.config_dir.join("secrets").display(),
                config = cfg.config_dir.display(),
                skills = cfg.skills_dir,
                files = cfg.library_dir,
                media = cfg.media_dir,
                ws = cfg.workspace,
            )),
        },
        Some(Arc::clone(&retriever)),
    ));

    for ch in &channels {
        if let Err(e) = ch.register_commands().await {
            eprintln!("register commands failed ({}): {e}", ch.id().0);
        }
    }

    let (tx, rx) = mpsc::channel(64);
    let cancel = CancellationToken::new();

    // workspace 定期清理（/ws 是草稿区，不是档案库）
    {
        let dir = std::path::PathBuf::from(&cfg.workspace);
        let media = std::path::PathBuf::from(&cfg.media_dir);
        let media_keep = cfg.media_keep_days;
        let keep_days = cfg.workspace_keep_days;
        let trash_keep = cfg.trash_keep_days;
        let trash_dirs = trash_dirs.clone();
        let max_mb = cfg.workspace_max_mb;
        let stop = cancel.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
            tick.tick().await; // 第一次立刻返回，启动时已清过，跳过
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        let m = workspace_gc::sweep_now(&media, media_keep, 0);
                        if m.removed_files > 0 {
                            tracing::info!(files = m.removed_files, "media gc");
                        }
                        for d in &trash_dirs {
                            let t = workspace_gc::sweep_now(d, trash_keep, 0);
                            if t.removed_files > 0 {
                                tracing::info!(files = t.removed_files, "trash gc");
                            }
                        }
                        let r = workspace_gc::sweep_now(&dir, keep_days, max_mb);
                        if r.removed_files > 0 {
                            tracing::info!(
                                files = r.removed_files,
                                bytes = r.removed_bytes,
                                kept = r.kept_files,
                                "workspace gc"
                            );
                        }
                    }
                    _ = stop.cancelled() => break,
                }
            }
        });
    }
    let mut pollers = Vec::new();
    for ch in &channels {
        let ch = Arc::clone(ch);
        let tx = tx.clone();
        let poll_cancel = cancel.clone();
        pollers.push(tokio::spawn(async move {
            if let Err(e) = ch.run(tx, poll_cancel).await {
                eprintln!("poll loop ended ({}): {e}", ch.id().0);
            }
        }));
    }
    // 主线程不再持有发送端：所有 poller 退出后 actor 才会收尾
    drop(tx);

    Arc::clone(&actor).spawn_scheduler(cancel.clone());
    println!("polling started");
    tokio::select! {
        r = actor.run(rx, cancel.clone()) => { r?; }
        _ = tokio::signal::ctrl_c() => { cancel.cancel(); }
    }
    for p in pollers {
        let _ = p.await;
    }
    Ok(())
}

/// 读取微信多账号凭据：兼容明文与 `CHUAN_SEC_V1` 加密信封（AAD = `weixin:accounts`）。
fn load_weixin_accounts(
    path: &std::path::Path,
    secrets: &harness_capabilities::SecretStore,
) -> std::io::Result<Accounts> {
    let raw = std::fs::read(path)?;
    let plain = secrets
        .open(harness_capabilities::SecretStore::aad_weixin(), &raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Accounts::from_bytes(&plain)
}

/// 原子写回微信多账号凭据：加载主密钥时以 `CHUAN_SEC_V1` 加密落盘，权限 `0640` 并继承父目录属主。
fn save_weixin_accounts(
    book: &Accounts,
    path: &std::path::Path,
    secrets: &harness_capabilities::SecretStore,
) -> std::io::Result<()> {
    let bytes = book.to_bytes()?;
    secrets
        .write_atomic(
            path,
            harness_capabilities::SecretStore::aad_weixin(),
            &bytes,
            0o640,
            true,
        )
        .map_err(std::io::Error::other)?;
    #[cfg(unix)]
    {
        if let Some(meta) = path.parent().and_then(|d| std::fs::metadata(d).ok()) {
            use std::os::unix::fs::MetadataExt;
            let _ = std::os::unix::fs::chown(path, Some(meta.uid()), Some(meta.gid()));
        }
    }
    Ok(())
}

/// venv 探针：能跑 `python3 -m pip --version` 才算可用（只跑 `import sys` 不够——
/// ensurepip 缺失时 python 可执行、pip 却不存在）。失败时返回可读原因，直接进日志。
fn venv_probe(py: &std::path::Path) -> Result<(), String> {
    let bin = py.join("bin/python3");
    if !bin.exists() {
        return Err("缺少 bin/python3".into());
    }
    let out = std::process::Command::new(&bin)
        .args(["-m", "pip", "--version"])
        .output()
        .map_err(|e| format!("无法执行 {}: {e}", bin.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first = stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return Err(format!("pip 探针退出码 {:?}", out.status.code()));
    }
    // 只留一行，避免把整段 traceback 灌进 journal
    Err(first.chars().take(160).collect())
}

/// 老 venv（没带 --system-site-packages）就地改标志，不用重建。
fn allow_system_site_packages(py: &std::path::Path) {
    let cfg = py.join("pyvenv.cfg");
    if let Ok(text) = std::fs::read_to_string(&cfg) {
        if text.contains("include-system-site-packages = false") {
            let _ = std::fs::write(
                &cfg,
                text.replace(
                    "include-system-site-packages = false",
                    "include-system-site-packages = true",
                ),
            );
            println!("runtime: venv 已允许读取系统包（include-system-site-packages=true）");
        }
    }
}

#[cfg(test)]
mod venv_tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("chuan-venv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn probe_rejects_missing_bin() {
        let d = tmp("nobin");
        let err = venv_probe(&d).unwrap_err();
        assert!(err.contains("缺少"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn probe_rejects_python_without_pip() {
        // 复现板上那种半成品：bin/python3 能执行，但没有 pip
        let d = tmp("nopip");
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let bin = d.join("bin/python3");
        std::fs::write(&bin, "#!/bin/sh\necho 'No module named pip' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let err = venv_probe(&d).unwrap_err();
        assert!(err.contains("No module named pip"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod weixin_secrets_tests {
    use super::*;
    use harness_capabilities::SecretStore;

    #[test]
    fn weixin_accounts_roundtrip_plaintext_and_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weixin.json");
        let mut book = Accounts::default();
        book.upsert(harness_channels::weixin::Credential {
            bot_token: "wx-secret-token-1".into(),
            bot_id: "bot@im.bot".into(),
            user_id: "user@im.wechat".into(),
            base_url: "https://ilinkai.weixin.qq.com".into(),
        });

        // 明文模式
        let plain_store = SecretStore::plaintext_only();
        save_weixin_accounts(&book, &path, &plain_store).unwrap();
        assert!(!SecretStore::is_encrypted(&std::fs::read(&path).unwrap()));
        let loaded = load_weixin_accounts(&path, &plain_store).unwrap();
        assert_eq!(loaded.accounts[0].bot_token, "wx-secret-token-1");

        // 加密模式
        let enc_store = SecretStore::from_key_bytes([0x8e; 32], "test");
        save_weixin_accounts(&book, &path, &enc_store).unwrap();
        let disk = std::fs::read(&path).unwrap();
        assert!(SecretStore::is_encrypted(&disk));
        let loaded_enc = load_weixin_accounts(&path, &enc_store).unwrap();
        assert_eq!(loaded_enc.accounts[0].bot_token, "wx-secret-token-1");

        // 无主密钥 / 错误主密钥不能读出
        assert!(load_weixin_accounts(&path, &plain_store).is_err());
        let wrong_store = SecretStore::from_key_bytes([0x11; 32], "wrong");
        assert!(load_weixin_accounts(&path, &wrong_store).is_err());
    }
}

/// 从 `argv` 中提取任意位置的顶层子命令（如 `--config /etc/chuan/chuan.toml secrets init-master`），
/// 跳过已知带值选项的参数位，避免把 `--config /tmp/secrets` 误认成子命令。
fn extract_subcommand(argv: &[String], name: &str) -> Option<Vec<String>> {
    let mut i = 1usize;
    while i < argv.len() {
        let cur = argv[i].as_str();
        if cur == name {
            let mut merged = Vec::with_capacity(argv.len().saturating_sub(2));
            merged.extend_from_slice(&argv[1..i]);
            merged.extend_from_slice(&argv[i + 1..]);
            return Some(merged);
        }
        if matches!(
            cur,
            "--config" | "--provider" | "--model" | "--db" | "--master-key" | "--oauth-dir"
        ) {
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod cli_subcommand_tests {
    use super::extract_subcommand;

    #[test]
    fn extracts_secrets_regardless_of_option_order_and_ignores_option_values() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            extract_subcommand(&s(&["chuan", "secrets", "status"]), "secrets"),
            Some(s(&["status"]))
        );
        assert_eq!(
            extract_subcommand(
                &s(&["chuan", "--config", "/etc/chuan/chuan.toml", "secrets", "init-master"]),
                "secrets"
            ),
            Some(s(&["--config", "/etc/chuan/chuan.toml", "init-master"]))
        );
        assert_eq!(
            extract_subcommand(&s(&["chuan", "--config", "secrets"]), "secrets"),
            None
        );
    }
}
