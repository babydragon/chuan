//! 微信通道：ClawBot / iLink 长轮询。
//!
//! **本步只做文本**：收文本、发文本。图片/文件/语音先跳过并记一条 debug 日志——
//! 语音的取舍见 `docs/VOICE.md`，媒体通道见 `docs/WEIXIN.md`。
//!
//! 通道能力的硬事实（决定了这里为什么这么写）：
//! - **不能编辑消息**（F6）→ `Caps.edit = false`，渲染器只在定稿发一次
//! - **没有按钮**（F14）→ 审批走默认降级：文本 + `/approve <id>`
//! - **出站额度 10 条/入站**（F10）→ 回复必须分片合并，不刷进度

pub mod api;
pub mod fake;
pub mod login;
pub mod http;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_kernel::{
    Caps, Channel, ChannelError, ChannelId, EditOutcome, Inbound, InboundKind, MsgRef, View,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::offsets::OffsetStore;
use crate::view::render_plain;
use api::{Api, ApiError};

/// 扫码登录得到的凭据（宿主侧 0600 文件；不进沙盒，D18）。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Credential {
    pub bot_token: String,
    /// 服务端分配的 bot 身份（`xxx@im.bot`）
    pub bot_id: String,
    /// 扫码人自己的 id（`xxx@im.wechat`）
    pub user_id: String,
    pub base_url: String,
}

/// 凭据文件：**一个文件、多个账号**。一个 bot 只服务扫码的那个微信号，
/// 所以"多人"就是多条记录，各自一个 token（`WEIXIN.md` §1）。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Accounts {
    #[serde(default)]
    pub accounts: Vec<Credential>,
}

impl Accounts {
    /// 从内存 JSON 字节解码；兼容旧格式（顶层直接是一个对象）。
    pub fn from_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        let v: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // 有 `accounts` 键 → 新格式；否则当作旧格式的单对象。
        // （不能靠 untagged：`#[serde(default)]` 会让空对象也匹配成 Accounts）
        let bad = |e: serde_json::Error| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
        if v.get("accounts").is_some() {
            serde_json::from_value(v).map_err(bad)
        } else {
            let one: Credential = serde_json::from_value(v).map_err(bad)?;
            Ok(Accounts { accounts: vec![one] })
        }
    }

    pub fn to_bytes(&self) -> std::io::Result<Vec<u8>> {
        serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// 读凭据。兼容旧格式：顶层直接是一个对象时当作一条。
    pub fn load(path: &std::path::Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        Self::from_bytes(&bytes)
    }

    /// 写凭据。**归属跟随所在目录**：`/var/lib/chuan` 属于服务账号，文件就归它，
    /// 所以用 root 跑登录也不用事后 chown。权限 0640（组可读，配合 0750 的目录）。
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, self.to_bytes()?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640))?;
            if let Some(meta) = path.parent().and_then(|d| std::fs::metadata(d).ok()) {
                use std::os::unix::fs::MetadataExt;
                // 目录属主是谁，文件就归谁（root 跑也能被 chuan 读）
                let _ = std::os::unix::fs::chown(path, Some(meta.uid()), Some(meta.gid()));
            }
        }
        Ok(())
    }

    /// 登录成功后合并：同一个人（`user_id`）覆盖，新的人追加。
    pub fn upsert(&mut self, c: Credential) {
        match self.accounts.iter_mut().find(|a| a.user_id == c.user_id) {
            Some(slot) => *slot = c,
            None => self.accounts.push(c),
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct WeixinConfig {
    /// 入站媒体落盘目录（宿主路径，沙盒里以 /media 只读可见）
    pub media_dir: std::path::PathBuf,
    /// 超过该秒数的入站消息直接丢弃（断网恢复后不追更）
    pub stale_after_s: i64,
    /// 长轮询游标在 store 里的 key
    pub cursor_key: String,
}

impl Default for WeixinConfig {
    fn default() -> Self {
        Self {
            media_dir: std::env::temp_dir().join("chuan-media"),
            stale_after_s: 300,
            cursor_key: "wx.buf".into(),
        }
    }
}

/// 一个账号 = 一个 bot（服务一个微信号）。
#[derive(Clone)]
pub struct Account<A: Api> {
    /// 绑定这个 bot 的微信号（`xxx@im.wechat`）——回复时按它反查用哪个 token
    pub user_id: String,
    /// `xxx@im.bot`，只用于游标 key 与日志
    pub bot_id: String,
    pub api: Arc<A>,
}

pub struct WeixinChannel<A: Api> {
    accounts: Vec<Account<A>>,
    offsets: Arc<dyn OffsetStore>,
    media_dir: std::path::PathBuf,
    stale_after_s: i64,
    cursor_key: String,
    caps: Caps,
    /// conversation → 最近一条入站消息的 `context_token`；回复必须原样带回（WEIXIN §3.2）
    ctx: Arc<Mutex<HashMap<String, String>>>,
}

impl<A: Api> WeixinChannel<A> {
    pub fn new(accounts: Vec<Account<A>>, offsets: Arc<dyn OffsetStore>, cfg: WeixinConfig) -> Self {
        assert!(!accounts.is_empty(), "至少需要一个微信账号");
        Self {
            accounts,
            offsets,
            media_dir: cfg.media_dir,
            stale_after_s: cfg.stale_after_s,
            cursor_key: cfg.cursor_key,
            caps: Caps {
                // 协议没有编辑接口（F6）：改了也只是"又被丢弃"，不如不发
                edit: false,
                // 没有按钮（F14）；内核的 deliver_prompt 默认降级成文本 + /approve
                buttons: false,
                // 微信不解析 Markdown，发出去是原样字符
                markdown: false,
                // 实测 5000 可过、20000 被拒；取保守值，超出由 deliver 分片
                max_text: 4000,
                // 不发中间态，这个值实际用不到
                min_edit_interval_ms: 5_000,
            },
            ctx: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 设置"正在输入"。best-effort：找不到账号或没有 ticket 都只是不发，不报错。
    async fn set_typing(&self, conversation: &str, on: bool) -> Result<(), ChannelError> {
        let Some(acc) = self.account_of(conversation) else {
            return Ok(());
        };
        let ctx = self.ctx_for(conversation, &acc.bot_id).await;
        if let Err(e) = acc.api.typing(conversation, &ctx, on).await {
            tracing::debug!(error = %e, on, "微信 typing 失败");
        }
        Ok(())
    }

    /// 这条会话该用哪个账号发：**按绑定者 id 反查**（一个 bot 只服务一个微信号）。
    fn account_of(&self, conversation: &str) -> Option<&Account<A>> {
        self.accounts.iter().find(|a| a.user_id == conversation)
    }

    fn ctx_of(&self, conversation: &str) -> String {
        self.ctx
            .lock()
            .unwrap()
            .get(conversation)
            .cloned()
            .unwrap_or_default()
    }

    /// 内存里没有就从磁盘取（重启后第一次主动发就靠这条）。
    async fn ctx_for(&self, conversation: &str, bot_id: &str) -> String {
        let mem = self.ctx_of(conversation);
        if !mem.is_empty() {
            return mem;
        }
        let key = format!("{}:{}:ctx:{}", self.cursor_key, bot_id, conversation);
        self.offsets.get(&key).await.unwrap_or_default()
    }
}

#[async_trait]
impl<A: Api + 'static> Channel for WeixinChannel<A> {
    fn id(&self) -> ChannelId {
        ChannelId("weixin".into())
    }

    fn caps(&self) -> Caps {
        self.caps.clone()
    }

    async fn run(
        &self,
        tx: mpsc::Sender<Inbound>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        // 每个账号一条独立的长轮询：游标分开（`wx.buf:<bot_id>`），
        // 一个账号掉线（-14）不能把其它账号一起带走。
        let mut set = tokio::task::JoinSet::new();
        for acc in &self.accounts {
            set.spawn(poll_account(
                Arc::clone(&acc.api),
                acc.bot_id.clone(),
                format!("{}:{}", self.cursor_key, acc.bot_id),
                Arc::clone(&self.offsets),
                self.stale_after_s,
                self.media_dir.clone(),
                tx.clone(),
                cancel.clone(),
                Arc::clone(&self.ctx),
            ));
        }

        let total = self.accounts.len();
        let mut errored = 0usize;
        let mut last_err: Option<ChannelError> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                r = set.join_next() => match r {
                    None => break,
                    Some(Ok(Err(e))) => {
                        errored += 1;
                        tracing::error!(error = %e, "微信账号的轮询结束");
                        last_err = Some(e);
                    }
                    Some(Ok(Ok(()))) => {}
                    Some(Err(e)) => {
                        errored += 1;
                        tracing::error!(error = %e, "微信轮询任务异常退出");
                    }
                }
            }
        }
        set.shutdown().await;
        // 只有"所有账号都失败"才算整条通道挂了；部分失败继续用剩下的
        if errored == total {
            return Err(last_err.unwrap_or(ChannelError::BadRequest("weixin: 全部账号停止".into())));
        }
        Ok(())
    }

    async fn deliver(&self, conversation: &str, view: View) -> Result<MsgRef, ChannelError> {
        // 先确认"这个微信号有没有对应的 bot"——这比"缺令牌"更能说明问题
        let acc = self.account_of(conversation).ok_or_else(|| {
            ChannelError::BadRequest(format!(
                "没有绑定这个微信号的 bot：{conversation}（先 weixin-login）"
            ))
        })?;
        let ctx = self.ctx_for(conversation, &acc.bot_id).await;
        if ctx.is_empty() {
            // 没有入站就没有 context_token（协议硬约束），只能等用户开口
            return Err(ChannelError::BadRequest(
                "缺少会话令牌：需要用户先发一条消息".into(),
            ));
        }
        let body = render_plain(&view);
        if body.trim().is_empty() {
            return Ok(MsgRef::default());
        }
        let mut last = MsgRef::default();
        for (i, part) in chunk(&body, self.caps.max_text).into_iter().enumerate() {
            let client_id = format!("chuan-{}-{i}", now_ms());
            let id = acc
                .api
                .send_text(conversation, &ctx, &part, &client_id)
                .await
                .map_err(map_err)?;
            last = MsgRef(id);
        }
        Ok(last)
    }

    async fn send_file(
        &self,
        conversation: &str,
        path: &str,
        name: &str,
        mime: &str,
        caption: &str,
    ) -> Result<MsgRef, ChannelError> {
        /// iLink 的媒体上限未验证（`WEIXIN.md` M1），先按 20MB 挡住
        const MAX_BYTES: usize = 20 * 1024 * 1024;
        let acc = self.account_of(conversation).ok_or_else(|| {
            ChannelError::BadRequest(format!("没有绑定这个微信号的 bot：{conversation}"))
        })?;
        let ctx = self.ctx_for(conversation, &acc.bot_id).await;
        if ctx.is_empty() {
            return Err(ChannelError::BadRequest("缺少会话令牌：需要用户先发一条消息".into()));
        }
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| ChannelError::BadRequest(format!("读取 {path} 失败：{e}")))?;
        if bytes.len() > MAX_BYTES {
            return Err(ChannelError::BadRequest(format!(
                "文件 {} MB 超过 20MB 上限",
                bytes.len() / 1024 / 1024
            )));
        }
        // 图片走 image_item，其余走 file_item（视频未支持）
        let media_type = if mime.starts_with("image/") { 1 } else { 3 };

        // 说明文字与媒体是**两条消息**，各占 1 条额度（WEIXIN §3.3）
        if !caption.trim().is_empty() {
            let cid = format!("chuan-cap-{}", now_ms());
            let _ = acc.api.send_text(conversation, &ctx, caption, &cid).await;
        }
        let up = acc
            .api
            .upload_media(conversation, &bytes, media_type)
            .await
            .map_err(map_err)?;
        let cid = format!("chuan-media-{}", now_ms());
        let id = if media_type == 1 {
            acc.api.send_image(conversation, &ctx, &up, &cid).await
        } else {
            acc.api
                .send_file_item(conversation, &ctx, &up, name, &cid)
                .await
        }
        .map_err(map_err)?;
        Ok(MsgRef(id))
    }

    async fn update(
        &self,
        _conversation: &str,
        _msg: &MsgRef,
        _view: View,
    ) -> Result<EditOutcome, ChannelError> {
        // 协议没有编辑接口。`Caps.edit=false` 时渲染器不会走到这里；
        // 这里返回 NotModified 是为了让 `clear_prompt` 的默认实现不至于报错。
        Ok(EditOutcome::NotModified)
    }

    async fn ack(&self, _callback: &str, _text: &str) -> Result<(), ChannelError> {
        // 没有回调按钮
        Ok(())
    }

    async fn typing(&self, conversation: &str) -> Result<(), ChannelError> {
        self.set_typing(conversation, true).await
    }

    async fn typing_stop(&self, conversation: &str) -> Result<(), ChannelError> {
        self.set_typing(conversation, false).await
    }
}

/// 单个账号的长轮询。游标按 `bot_id` 分开，各存各的。
#[allow(clippy::too_many_arguments)]
async fn poll_account<A: Api + 'static>(
    api: Arc<A>,
    bot_id: String,
    cursor_key: String,
    offsets: Arc<dyn OffsetStore>,
    stale_after_s: i64,
    media_dir: std::path::PathBuf,
    tx: mpsc::Sender<Inbound>,
    cancel: CancellationToken,
    ctx: Arc<Mutex<HashMap<String, String>>>,
) -> Result<(), ChannelError> {
    let mut cursor = offsets.get(&cursor_key).await.unwrap_or_default();
    let mut longpoll_ms = 35_000i64;

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        match api.get_updates(&cursor, longpoll_ms).await {
            Ok(u) => {
                if !u.get_updates_buf.is_empty() {
                    cursor = u.get_updates_buf.clone();
                    offsets.set(&cursor_key, &cursor).await;
                }
                if u.longpolling_timeout_ms > 0 {
                    longpoll_ms = u.longpolling_timeout_ms.min(60_000);
                }
                for m in u.msgs {
                    // 先落媒体：图片给视觉、PDF 给打印/处理，都要文件先到 /media
                    let mut attachments = Vec::new();
                    for it in &m.item_list {
                        let (media, key, name) = match it.kind {
                            2 => match &it.image_item {
                                Some(i) => (
                                    i.media.clone(),
                                    i.aeskey.clone(),
                                    format!("image_{}.jpg", m.message_id),
                                ),
                                None => continue,
                            },
                            4 => match &it.file_item {
                                Some(f) => {
                                    let name = if f.file_name.is_empty() {
                                        format!("file_{}", m.message_id)
                                    } else {
                                        f.file_name.clone()
                                    };
                                    (
                                        f.media.clone(),
                                        f.media.as_ref().map(|x| x.aes_key.clone()).unwrap_or_default(),
                                        name,
                                    )
                                }
                                None => continue,
                            },
                            _ => continue,
                        };
                        let Some(media) = media else { continue };
                        if let Some(a) =
                            fetch_attachment(&*api, &media, &key, &name, &media_dir).await
                        {
                            attachments.push(a);
                        }
                    }

                    let text = match m.text() {
                        Some(t) => t,
                        None if !attachments.is_empty() => String::new(),
                        None => {
                            // 既没文字也没落成附件：**回一句**而不是静默（沉默会被当成坏了）
                            let kinds: Vec<&str> =
                                m.item_list.iter().map(|i| i.kind_name()).collect();
                            tracing::info!(bot = %bot_id, id = m.message_id, ?kinds, "微信消息没有可用内容，回提示");
                            let note = if kinds.iter().all(|k| *k == "voice") {
                                "🎤 这条语音我没法转成文字（微信没给转写），麻烦打字或再说一遍"
                            } else {
                                "📎 这类消息我暂时处理不了，先打字吧"
                            };
                            if !m.context_token.is_empty() {
                                let cid = format!("chuan-note-{}", now_ms());
                                if let Err(e) = api
                                    .send_text(&m.from_user_id, &m.context_token, note, &cid)
                                    .await
                                {
                                    tracing::debug!(bot = %bot_id, error = %e, "回提示失败");
                                }
                            }
                            continue;
                        }
                    };
                    let from = m.from_user_id.clone();
                    if from.is_empty() {
                        continue;
                    }
                    // 授权在 actor 统一做（D26）：这里必须先把 context_token 记下来，
                    // 否则未绑定的用户连"未授权"都收不到。
                    if stale_after_s > 0
                        && m.create_time_ms > 0
                        && now_ms() - m.create_time_ms > stale_after_s * 1000
                    {
                        continue;
                    }
                    if !m.context_token.is_empty() {
                        ctx.lock()
                            .unwrap()
                            .insert(from.clone(), m.context_token.clone());
                        // 落盘：重启后没有内存表，主动发（提醒/回复）还得靠它
                        offsets
                            .set(&format!("{cursor_key}:ctx:{from}"), &m.context_token)
                            .await;
                    }
                    let kind = if text.starts_with('/') {
                        InboundKind::Command
                    } else if !attachments.is_empty() {
                        InboundKind::Media
                    } else {
                        InboundKind::Text
                    };
                    let inbound = Inbound {
                        channel: ChannelId("weixin".into()),
                        conversation: from.clone(),
                        actor: from.clone(),
                        kind,
                        text: Some(text),
                        dedupe_key: m.message_id.to_string(),
                        callback_id: None,
                        msg: Some(MsgRef(m.message_id.to_string())),
                        received_at: if m.create_time_ms > 0 { m.create_time_ms } else { now_ms() },
                        attachments,
                    };
                    if tx.send(inbound).await.is_err() {
                        return Err(ChannelError::Closed);
                    }
                }
            }
            Err(ApiError::SessionExpired) => {
                // 一个 bot 失效只停它自己；其它账号继续（多账号时尤其重要）
                tracing::error!(bot = %bot_id, "微信会话失效（-14），需要重新执行 weixin-login");
                return Err(ChannelError::BadRequest(format!("weixin session expired: {bot_id}")));
            }
            Err(e) => {
                tracing::warn!(bot = %bot_id, error = %e, "微信轮询失败，2s 后重试");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
}

/// 下载 + 解密 + 落盘。失败只告警，返回 None（消息继续按"没有附件"处理）。
async fn fetch_attachment<A: Api>(
    api: &A,
    media: &api::MediaRef,
    key_hint: &str,
    name: &str,
    dir: &std::path::Path,
) -> Option<harness_kernel::Attachment> {
    /// iLink 的大小上限未验证（`WEIXIN.md` M1）；先按 20MB 挡住，避免把内存打满
    const MAX_BYTES: usize = 20 * 1024 * 1024;
    match api.download_media(media, key_hint).await {
        Ok(bytes) if bytes.len() > MAX_BYTES => {
            tracing::warn!(name, bytes = bytes.len(), "微信媒体超过 20MB，跳过");
            None
        }
        Ok(bytes) => {
            let mime = crate::media::sniff_mime(&bytes, name);
            match crate::media::save_media(dir, &bytes, name, &mime) {
                Ok(a) => {
                    tracing::info!(name, mime, bytes = bytes.len(), "微信媒体已落盘");
                    Some(a)
                }
                Err(e) => {
                    tracing::warn!(name, error = %e, "保存微信媒体失败");
                    None
                }
            }
        }
        Err(e) => {
            tracing::warn!(name, error = %e, "下载微信媒体失败");
            None
        }
    }
}

fn map_err(e: ApiError) -> ChannelError {
    match e {
        ApiError::Transport(t) => ChannelError::Transport(t),
        ApiError::Unavailable(d) => ChannelError::Transient(d),
        ApiError::BadRequest(b) => ChannelError::BadRequest(b),
        ApiError::SessionExpired => ChannelError::BadRequest("session expired".into()),
    }
}

/// 按字符数硬切。微信单条上限在 5000–20000 之间（未精确二分），4000 是保守值。
fn chunk(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        if cur.chars().count() >= max {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Accounts, Credential, chunk};

    #[test]
    fn chunk_splits_by_chars() {
        let t = "字".repeat(10);
        let parts = chunk(&t, 4);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].chars().count(), 4);
        assert_eq!(parts.concat(), t);
    }

    /// 凭据文件：0640，归属跟随所在目录——这样用 root 跑登录也不用事后 chown。
    #[test]
    fn credential_save_inherits_dir_owner() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weixin.json");
        let book = Accounts {
            accounts: vec![Credential {
                bot_token: "tok".into(),
                bot_id: "b@im.bot".into(),
                user_id: "u@im.wechat".into(),
                base_url: "https://ilinkai.weixin.qq.com".into(),
            }],
        };
        book.save(&path).unwrap();

        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o640, "组可读，服务账号才能读");
        let dm = std::fs::metadata(dir.path()).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (dm.uid(), dm.gid()), "归属跟随目录");

        let back = Accounts::load(&path).unwrap();
        assert_eq!(back.accounts.len(), 1);
        assert_eq!(back.accounts[0].bot_token, "tok");
        assert_eq!(back.accounts[0].user_id, "u@im.wechat");
    }

    /// 账号簿：同一个微信号重扫 → 覆盖那一条；新的人 → 追加；旧格式（单对象）也能读。
    #[test]
    fn accounts_merge_by_user_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weixin.json");
        let mk = |token: &str, user: &str| Credential {
            bot_token: token.into(),
            bot_id: format!("{user}-bot"),
            user_id: user.into(),
            base_url: "https://x".into(),
        };

        let mut book = Accounts::default();
        book.upsert(mk("t1", "a@im.wechat"));
        book.upsert(mk("t2", "b@im.wechat"));
        assert_eq!(book.accounts.len(), 2);
        book.upsert(mk("t1-new", "a@im.wechat"));
        assert_eq!(book.accounts.len(), 2, "同一个人不该变成两条");
        assert_eq!(book.accounts[0].bot_token, "t1-new");
        book.save(&path).unwrap();

        // 旧格式：顶层是单个对象
        std::fs::write(&path, r#"{"bot_token":"old","bot_id":"b","user_id":"c@im.wechat","base_url":"https://x"}"#).unwrap();
        let legacy = Accounts::load(&path).unwrap();
        assert_eq!(legacy.accounts.len(), 1);
        assert_eq!(legacy.accounts[0].bot_token, "old");
    }

    #[test]
    fn chunk_keeps_short_text_whole() {
        assert_eq!(chunk("你好", 4000), vec!["你好".to_string()]);
    }
}
