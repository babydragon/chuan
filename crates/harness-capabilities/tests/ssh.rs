//! Loopback integration tests for `SshTool` (`russh` client + encrypted keys + host key pinning).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_capabilities::{NullEnv, SecretStore, SshHost, SshTool};
use harness_kernel::identity::ActorRole;
use harness_kernel::{
    ApprovalPolicy, BlockedReason, CallId, ConversationId, Domain, GateDecision, NullDocReader,
    NullOutbox, RunId, Tool, ToolCtx, Workspace,
};
use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{Auth, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct TestServer {
    allowed_client_key: PublicKey,
}

struct TestSession {
    allowed_client_key: PublicKey,
    channels: HashMap<ChannelId, russh::Channel<Msg>>,
    uploads: HashMap<ChannelId, (String, Vec<u8>)>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 取 `sh -c '...' sh '<arg>'...` 里最后一个 `sh` 后面的参数（测试路径不含单引号）。
fn command_args(cmd: &str) -> Vec<String> {
    let Some((_, rest)) = cmd.rsplit_once("' sh ") else {
        return Vec::new();
    };
    rest.split_whitespace()
        .map(|t| t.trim_matches('\'').to_owned())
        .collect()
}

impl russh::server::Server for TestServer {
    type Handler = TestSession;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        TestSession {
            allowed_client_key: self.allowed_client_key.clone(),
            channels: HashMap::new(),
            uploads: HashMap::new(),
        }
    }
}

impl russh::server::Handler for TestSession {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == "ops" && key.public_key.key_data() == self.allowed_client_key.key_data() {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let id = channel.id();
        self.channels.insert(id, channel);
        let _ = reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        let _ = session.channel_success(channel);
        if cmd.contains("umask 077; cat > \"$1\"") {
            let args = command_args(&cmd);
            let path = args.first().cloned().unwrap_or_default();
            self.uploads.insert(channel, (path, Vec::new()));
            return Ok(());
        }
        if cmd.contains("sha256sum \"$1\"") {
            let args = command_args(&cmd);
            let path = args.first().cloned().unwrap_or_default();
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let line = format!("{}  {path}\n", sha256_hex(&bytes));
                    let _ = session.data(channel, line.into_bytes());
                    let _ = session.exit_status_request(channel, 0);
                }
                Err(e) => {
                    let msg = format!("sha256sum: {e}\n");
                    let _ = session.extended_data(channel, 1, msg.into_bytes());
                    let _ = session.exit_status_request(channel, 1);
                }
            }
        } else if cmd.contains("cat \"$1\"") && !cmd.contains("cat >") {
            let args = command_args(&cmd);
            let path = args.first().cloned().unwrap_or_default();
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let _ = session.data(channel, bytes);
                    let _ = session.exit_status_request(channel, 0);
                }
                Err(e) => {
                    let msg = format!("cat: {e}\n");
                    let _ = session.extended_data(channel, 1, msg.into_bytes());
                    let _ = session.exit_status_request(channel, 1);
                }
            }
        } else if cmd.contains("mv -f \"$1\" \"$2\"") {
            let args = command_args(&cmd);
            let from = args.first().cloned().unwrap_or_default();
            let to = args.get(1).cloned().unwrap_or_default();
            match std::fs::rename(&from, &to) {
                Ok(()) => {
                    let _ = session.exit_status_request(channel, 0);
                }
                Err(e) => {
                    let msg = format!("mv: {e}\n");
                    let _ = session.extended_data(channel, 1, msg.into_bytes());
                    let _ = session.exit_status_request(channel, 1);
                }
            }
        } else if cmd.contains("rm -f \"$1\"") {
            let args = command_args(&cmd);
            let path = args.first().cloned().unwrap_or_default();
            let _ = std::fs::remove_file(&path);
            let _ = session.exit_status_request(channel, 0);
        } else if cmd == "sleep-long" {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = session.exit_status_request(channel, 0);
        } else if cmd == "fail-err" {
            let _ = session.data(channel, b"out-line\n".as_slice());
            let _ = session.extended_data(channel, 1, b"err-line\n".as_slice());
            let _ = session.exit_status_request(channel, 42);
        } else {
            let reply = format!("ran:{cmd}\n");
            let _ = session.data(channel, reply.into_bytes());
            let _ = session.exit_status_request(channel, 0);
        }
        let _ = session.eof(channel);
        let _ = session.close(channel);
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some((_, buf)) = self.uploads.get_mut(&channel) {
            buf.extend_from_slice(data);
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some((path, buf)) = self.uploads.remove(&channel) {
            match std::fs::write(&path, &buf) {
                Ok(()) => {
                    let _ = session.exit_status_request(channel, 0);
                }
                Err(e) => {
                    let msg = format!("write: {e}\n");
                    let _ = session.extended_data(channel, 1, msg.into_bytes());
                    let _ = session.exit_status_request(channel, 1);
                }
            }
            let _ = session.eof(channel);
            let _ = session.close(channel);
        }
        Ok(())
    }
}

fn ed25519_key(seed: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
}

async fn start_ssh_server(
    host_seed: u8,
    client_seed: u8,
) -> (u16, String, russh::server::RunningServerHandle) {
    let host_key = ed25519_key(host_seed);
    let fp = host_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let client_pub = ed25519_key(client_seed).public_key().clone();

    let mut cfg = russh::server::Config::default();
    cfg.keys.push(host_key);
    let cfg = Arc::new(cfg);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut srv = TestServer {
        allowed_client_key: client_pub,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let running = srv.run_on_socket(cfg, &listener);
        let _ = tx.send(running.handle());
        let _ = running.await;
    });
    let handle = rx.await.unwrap();
    (port, fp, handle)
}

fn ctx_for<'a>(ws: &'a Workspace, env: &'a NullEnv, cancel: &'a CancellationToken) -> ToolCtx<'a> {
    ToolCtx {
        system_prompt: "",
        spawner: None,
        conv: ConversationId("c".into()),
        actor: "42",
        outbox: &NullOutbox,
        docs: &NullDocReader,
        run: RunId("r".into()),
        call: CallId("c".into()),
        workspace: ws,
        env,
        cancel: cancel.clone(),
    }
}

fn write_enc_key(
    dir: &Path,
    name: &str,
    store: &SecretStore,
    key: &PrivateKey,
) -> std::path::PathBuf {
    let ssh_dir = dir.join("secrets/ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let path = ssh_dir.join(name);
    let pem = key.to_openssh(LineEnding::LF).unwrap();
    store
        .write_encrypted_atomic(&path, &SecretStore::aad_ssh(name), pem.as_bytes(), 0o600)
        .unwrap();
    path
}

#[tokio::test]
async fn encrypted_key_exec_and_audit_log() {
    let dir = tempfile::tempdir().unwrap();
    let (port, fp, srv) = start_ssh_server(0x11, 0x22).await;
    let store = SecretStore::from_key_bytes([0x55; 32], "test");
    let key_path = write_enc_key(dir.path(), "node-a", &store, &ed25519_key(0x22));
    let log = dir.path().join("ssh-access.jsonl");

    let host = SshHost {
        name: "node-a".into(),
        host: "127.0.0.1".into(),
        port,
        user: "ops".into(),
        key_file: key_path,
        host_key: fp,
        timeout_s: 15,
        allow_commands: vec![],
        auto_approve: vec!["uptime".into()],
        secrets: store.clone(),
    };
    let tool = SshTool::new(vec![host], &log);
    tool.set_secrets(store);

    assert_eq!(tool.domain(), Domain::Remote);
    assert_eq!(tool.tier(), 1);
    assert!(tool.skip_approval(&serde_json::json!({"host":"node-a","command":"uptime"})));
    assert!(!tool.skip_approval(&serde_json::json!({"host":"node-a","command":"uname -a"})));

    let ws = Workspace {
        run: RunId("r".into()),
        root: dir.path().to_string_lossy().into(),
    };
    let env = NullEnv;
    let cancel = CancellationToken::new();
    let out = tool
        .execute(
            serde_json::json!({"host":"node-a","command":"uptime"}),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap();
    let text = format!("{:?}", out.content);
    assert!(
        text.contains("exit=0") && text.contains("ran:uptime"),
        "{text}"
    );

    let out_err = tool
        .execute(
            serde_json::json!({"host":"node-a","command":"fail-err"}),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap();
    let text_err = format!("{:?}", out_err.content);
    assert!(
        text_err.contains("exit=42") && text_err.contains("err-line"),
        "{text_err}"
    );

    let audit = std::fs::read_to_string(&log).unwrap();
    assert!(
        audit.contains("node-a") && audit.contains("\"status\":\"ok\""),
        "{audit}"
    );
    srv.shutdown("test done".into());
}

#[tokio::test]
async fn wrong_host_key_is_rejected_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let (port, _real_fp, srv) = start_ssh_server(0x12, 0x22).await;
    let wrong_fp = ed25519_key(0x99)
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let store = SecretStore::from_key_bytes([0x55; 32], "test");
    let key_path = write_enc_key(dir.path(), "node-a", &store, &ed25519_key(0x22));
    let log = dir.path().join("ssh-access.jsonl");

    let host = SshHost {
        name: "node-a".into(),
        host: "127.0.0.1".into(),
        port,
        user: "ops".into(),
        key_file: key_path,
        host_key: wrong_fp,
        timeout_s: 15,
        allow_commands: vec![],
        auto_approve: vec![],
        secrets: store,
    };
    let tool = SshTool::new(vec![host], &log);
    let ws = Workspace {
        run: RunId("r".into()),
        root: dir.path().to_string_lossy().into(),
    };
    let env = NullEnv;
    let cancel = CancellationToken::new();

    let err = tool
        .execute(
            serde_json::json!({"host":"node-a","command":"uptime"}),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("指纹不匹配"), "{}", err.message);
    let audit = std::fs::read_to_string(&log).unwrap();
    assert!(audit.contains("connect_error"), "{audit}");
    srv.shutdown("test done".into());
}

#[tokio::test]
async fn missing_master_key_allow_commands_member_block_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (port, fp, srv) = start_ssh_server(0x13, 0x23).await;
    let store = SecretStore::from_key_bytes([0x77; 32], "test");
    let key_path = write_enc_key(dir.path(), "node-a", &store, &ed25519_key(0x23));
    let log = dir.path().join("ssh-access.jsonl");

    // 1) 未加载主密钥读密文私钥必报错
    let no_key_host = SshHost {
        name: "node-a".into(),
        host: "127.0.0.1".into(),
        port,
        user: "ops".into(),
        key_file: key_path.clone(),
        host_key: fp.clone(),
        timeout_s: 1,
        allow_commands: vec!["sleep-long".into()],
        auto_approve: vec![],
        secrets: SecretStore::plaintext_only(),
    };
    let tool_nokey = SshTool::new(vec![no_key_host], &log);
    let ws = Workspace {
        run: RunId("r".into()),
        root: dir.path().to_string_lossy().into(),
    };
    let env = NullEnv;
    let cancel = CancellationToken::new();
    let err = tool_nokey
        .execute(
            serde_json::json!({"host":"node-a","command":"sleep-long"}),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("CHUAN_SEC_V1"), "{}", err.message);

    // 2) allow_commands 拒绝表外命令，且 Member 永远命中 Blocked
    let policy = ApprovalPolicy::default();
    assert!(matches!(
        policy.decide(ActorRole::Member, "ssh", Domain::Remote, true, false, false),
        GateDecision::Blocked {
            reason: BlockedReason::MemberCeiling,
            ..
        }
    ));

    let host = SshHost {
        name: "node-a".into(),
        host: "127.0.0.1".into(),
        port,
        user: "ops".into(),
        key_file: key_path,
        host_key: fp,
        timeout_s: 1,
        allow_commands: vec!["sleep-long".into()],
        auto_approve: vec![],
        secrets: store,
    };
    let tool = SshTool::new(vec![host], &log);

    let denied = tool
        .execute(
            serde_json::json!({"host":"node-a","command":"sleep-long; id"}),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(
        denied.message.contains("allow_commands"),
        "{}",
        denied.message
    );

    // 3) 超时触发取消
    let timed_out = tool
        .execute(
            serde_json::json!({"host":"node-a","command":"sleep-long","timeout_s":1}),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(timed_out.message.contains("超时"), "{}", timed_out.message);
    srv.shutdown("test done".into());
}

async fn transfer_fixture(
    dir: &tempfile::TempDir,
    host_seed: u8,
    client_seed: u8,
) -> (
    Arc<SshTool>,
    Workspace,
    String,
    PathBuf,
    russh::server::RunningServerHandle,
) {
    let (port, fp, srv) = start_ssh_server(host_seed, client_seed).await;
    let store = SecretStore::from_key_bytes([0x66; 32], "test");
    let key_path = write_enc_key(dir.path(), "node-a", &store, &ed25519_key(client_seed));
    let log = dir.path().join("ssh-access.jsonl");
    let host = SshHost {
        name: "node-a".into(),
        host: "127.0.0.1".into(),
        port,
        user: "ops".into(),
        key_file: key_path,
        host_key: fp,
        timeout_s: 15,
        allow_commands: vec![],
        auto_approve: vec![],
        secrets: store.clone(),
    };
    let tool = SshTool::new(vec![host], &log);
    tool.set_secrets(store);
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ws = Workspace {
        run: RunId("r".into()),
        root: ws_dir.to_string_lossy().into_owned(),
    };
    let remote_dir = dir.path().join("remote");
    std::fs::create_dir_all(&remote_dir).unwrap();
    let remote = remote_dir.join("blob.bin");
    (tool, ws, log.to_string_lossy().into_owned(), remote, srv)
}

#[tokio::test]
async fn put_get_stream_verifies_sha256_and_audit() {
    let dir = tempfile::tempdir().unwrap();
    let (tool, ws, log, remote, srv) = transfer_fixture(&dir, 0x14, 0x24).await;
    let payload: Vec<u8> = (0..200_000usize).map(|i| (i % 251) as u8).collect();
    let sha = sha256_hex(&payload);
    let ws_dir = PathBuf::from(&ws.root);
    std::fs::write(ws_dir.join("blob.bin"), &payload).unwrap();
    let remote_str = remote.to_string_lossy().into_owned();
    let env = NullEnv;
    let cancel = CancellationToken::new();

    assert!(!tool.skip_approval(&serde_json::json!({
        "action": "put", "host": "node-a", "local": "blob.bin",
        "remote": remote_str, "sha256": sha
    })));
    let hint = tool
        .approval_hint(&serde_json::json!({
            "action": "put", "host": "node-a", "local": "blob.bin",
            "remote": remote_str, "sha256": sha
        }))
        .unwrap();
    assert!(
        hint.contains("上传") && hint.contains("/ws/blob.bin") && hint.contains(&sha),
        "{hint}"
    );

    let out = tool
        .execute(
            serde_json::json!({
                "action": "put", "host": "node-a", "local": "blob.bin",
                "remote": remote_str, "sha256": sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap();
    let text = format!("{:?}", out.content);
    assert!(text.contains("校验通过") && text.contains(&sha), "{text}");
    assert_eq!(std::fs::read(&remote).unwrap(), payload);

    let out = tool
        .execute(
            serde_json::json!({
                "action": "get", "host": "node-a", "remote": remote_str,
                "local": "inbox/blob.bin", "sha256": sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap();
    let text = format!("{:?}", out.content);
    assert!(
        text.contains("已下载") && text.contains("校验通过"),
        "{text}"
    );
    assert_eq!(
        std::fs::read(ws_dir.join("inbox/blob.bin")).unwrap(),
        payload
    );

    // get 不传 sha256：框架仍会比对远端与本地哈希，并返回计算值。
    let out = tool
        .execute(
            serde_json::json!({
                "action": "get", "host": "node-a", "remote": remote_str,
                "local": "inbox2/blob.bin"
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap();
    let text = format!("{:?}", out.content);
    assert!(text.contains(&sha) && text.contains("校验通过"), "{text}");
    assert_eq!(
        std::fs::read(ws_dir.join("inbox2/blob.bin")).unwrap(),
        payload
    );

    for d in [ws_dir.clone(), ws_dir.join("inbox"), ws_dir.join("inbox2")] {
        for e in std::fs::read_dir(&d).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".chuan-tmp-"), "临时文件残留: {name}");
        }
    }
    let audit = std::fs::read_to_string(&log).unwrap();
    assert!(
        audit.contains("\"action\":\"put\"")
            && audit.contains("\"action\":\"get\"")
            && audit.contains("\"status\":\"ok\""),
        "{audit}"
    );
    srv.shutdown("test done".into());
}

#[tokio::test]
async fn put_get_reject_hash_mismatch_and_bad_paths() {
    let dir = tempfile::tempdir().unwrap();
    let (tool, ws, log, remote, srv) = transfer_fixture(&dir, 0x15, 0x25).await;
    let ws_dir = PathBuf::from(&ws.root);
    let payload = b"hello transfer\n".to_vec();
    let sha = sha256_hex(&payload);
    let bad_sha = "0".repeat(64);
    let ws_file = ws_dir.join("src.txt");
    std::fs::write(&ws_file, &payload).unwrap();
    let remote_str = remote.to_string_lossy().into_owned();
    let env = NullEnv;
    let cancel = CancellationToken::new();

    // 1) put 提交了错误 sha256：本地校验阶段就拒绝，不发网络、不写远端
    let err = tool
        .execute(
            serde_json::json!({
                "action": "put", "host": "node-a", "local": "src.txt",
                "remote": remote_str, "sha256": bad_sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(
        err.message.contains("不一致") && err.message.contains(&sha),
        "{}",
        err.message
    );
    assert!(!remote.exists());
    let audit = std::fs::read_to_string(&log).unwrap();
    assert!(audit.contains("\"status\":\"hash_mismatch\""), "{audit}");

    // 2) 正常 put 后，get 提交错误 sha256：远端哈希比对失败，不落本地文件
    tool.execute(
        serde_json::json!({
            "action": "put", "host": "node-a", "local": "src.txt",
            "remote": remote_str, "sha256": sha
        }),
        &ctx_for(&ws, &env, &cancel),
    )
    .await
    .unwrap();
    let err = tool
        .execute(
            serde_json::json!({
                "action": "get", "host": "node-a", "remote": remote_str,
                "local": "bad.txt", "sha256": bad_sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("不一致"), "{}", err.message);
    assert!(!ws_dir.join("bad.txt").exists());

    // 3) 路径越界/非法都在连接前拒绝
    let err = tool
        .execute(
            serde_json::json!({
                "action": "put", "host": "node-a", "local": "/etc/passwd",
                "remote": remote_str, "sha256": sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("相对 /ws"), "{}", err.message);
    let err = tool
        .execute(
            serde_json::json!({
                "action": "put", "host": "node-a", "local": "../outside",
                "remote": remote_str, "sha256": sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains(".."), "{}", err.message);
    let err = tool
        .execute(
            serde_json::json!({
                "action": "put", "host": "node-a", "local": "src.txt",
                "remote": "relative/path", "sha256": sha
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("绝对路径"), "{}", err.message);
    let err = tool
        .execute(
            serde_json::json!({
                "action": "get", "host": "node-a", "remote": "/etc/../etc/passwd",
                "local": "x.txt"
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains(".."), "{}", err.message);
    let err = tool
        .execute(
            serde_json::json!({
                "action": "get", "host": "node-a", "remote": remote_str,
                "local": "/tmp/x.txt"
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("相对 /ws"), "{}", err.message);

    // 4) 远端文件不存在：get 失败，不留下本地文件
    let missing = dir.path().join("remote/missing.bin");
    let err = tool
        .execute(
            serde_json::json!({
                "action": "get", "host": "node-a", "remote": missing.to_string_lossy(),
                "local": "missing.bin"
            }),
            &ctx_for(&ws, &env, &cancel),
        )
        .await
        .unwrap_err();
    assert!(
        err.message.contains("远端 sha256sum 失败"),
        "{}",
        err.message
    );
    assert!(!ws_dir.join("missing.bin").exists());

    #[cfg(unix)]
    {
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, ws_dir.join("link.txt")).unwrap();
        let outside_sha = sha256_hex(b"outside");
        let err = tool
            .execute(
                serde_json::json!({
                    "action": "put", "host": "node-a", "local": "link.txt",
                    "remote": remote_str, "sha256": outside_sha
                }),
                &ctx_for(&ws, &env, &cancel),
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("越出 /ws"), "{}", err.message);
    }
    srv.shutdown("test done".into());
}
