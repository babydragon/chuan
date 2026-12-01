//! Loopback integration tests for `SshTool` (`russh` client + encrypted keys + host key pinning).

use std::collections::HashMap;
use std::path::Path;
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
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct TestServer {
    allowed_client_key: PublicKey,
}

struct TestSession {
    allowed_client_key: PublicKey,
    channels: HashMap<ChannelId, russh::Channel<Msg>>,
}

impl russh::server::Server for TestServer {
    type Handler = TestSession;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        TestSession {
            allowed_client_key: self.allowed_client_key.clone(),
            channels: HashMap::new(),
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
        if cmd == "sleep-long" {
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
}

fn ed25519_key(seed: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
}

async fn start_ssh_server(
    host_seed: u8,
    client_seed: u8,
) -> (u16, String, russh::server::RunningServerHandle) {
    let host_key = ed25519_key(host_seed);
    let fp = host_key.public_key().fingerprint(HashAlg::Sha256).to_string();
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

fn write_enc_key(dir: &Path, name: &str, store: &SecretStore, key: &PrivateKey) -> std::path::PathBuf {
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
    assert!(text.contains("exit=0") && text.contains("ran:uptime"), "{text}");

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
    assert!(audit.contains("node-a") && audit.contains("\"status\":\"ok\""), "{audit}");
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
        GateDecision::Blocked { reason: BlockedReason::MemberCeiling, .. }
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
    assert!(denied.message.contains("allow_commands"), "{}", denied.message);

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
