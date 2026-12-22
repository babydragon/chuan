//! 长期记忆工具：`remember`（写 / 合并替换）与 `memory_list`（只读查看带编号的记忆）。
//!
//! 记忆的 `scope` 有两种：`family`（全家共享）与 `user:<id>`（个人）。
//! `remember` 默认写 `family`；整理时允许把当前用户的个人记忆提升为 `family`，
//! 但不允许把家庭记忆降为个人，也绝不读取或替换其他用户的个人记忆。

use std::sync::Arc;

use async_trait::async_trait;
use harness_kernel::{
    Block, DocId, DocOp, DocWrite, EffectClass, ErrorCode, Tool, ToolCtx, ToolError,
    ToolOutput, ToolSpec,
};

const MAX_REPLACES: usize = 32;
const DEFAULT_LIST_LIMIT: usize = 500;
const MAX_LIST_LIMIT: usize = 1000;

fn resolve_user_id(identity: &Option<Arc<harness_kernel::Directory>>, ctx: &ToolCtx<'_>) -> String {
    let channel = ctx.conv.0.split(':').next().unwrap_or_default();
    match identity {
        Some(d) => d.resolve(channel, ctx.actor),
        None => ctx.actor.to_owned(),
    }
}

fn scope_tag(scope: &str) -> &'static str {
    if scope == "family" { "家庭" } else { "个人" }
}

pub struct RememberTool {
    /// 身份表：用来把"人"解析成跨通道稳定的 user id（D26）。
    /// 单测/子 agent 没有身份表时退化成地址本身。
    identity: Option<Arc<harness_kernel::Directory>>,
}

impl Default for RememberTool {
    fn default() -> Self {
        Self { identity: None }
    }
}

impl RememberTool {
    pub fn with_identity(mut self, d: Arc<harness_kernel::Directory>) -> Self {
        self.identity = Some(d);
        self
    }

    fn user_scope(&self, ctx: &ToolCtx<'_>) -> String {
        format!("user:{}", resolve_user_id(&self.identity, ctx))
    }
}

fn fnv(bytes: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 同一个 (scope, subject, predicate) 永远得到同一个 doc id → upsert 覆盖。
pub fn fact_id(scope: &str, subject: &str, predicate: &str) -> DocId {
    DocId(format!("fact-{:016x}", fnv(&format!("{scope}|{subject}|{predicate}"))))
}

#[async_trait]
impl Tool for RememberTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "remember".into(),
            description: "把一条**长期有效**的事实写进记忆（例如打印机型号、孩子的班级）。\
只记结论，不要记流水账；不要记密码、令牌等敏感信息。\
同一主体/属性优先复用已有的 subject + predicate 覆盖旧结论；\
整理记忆时可用 replaces 列出要合并替换的旧记忆编号（来自 memory_list），与写入在同一次操作里原子完成。\
需要合并成全家共用的结论时，可以把个人记忆提升为 family；不要把家庭记忆改成个人。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "subject": { "type": "string", "description": "主体，如 打印机 / 女儿" },
                    "predicate": { "type": "string", "description": "属性，如 型号 / 班级" },
                    "value": { "type": "string" },
                    "scope": { "type": "string", "enum": ["family", "user"], "default": "family",
                        "description": "全家都适用的写 family；只跟某一个人有关的写 user（系统会自动关联到人，跨通道共享）" },
                    "replaces": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选：要合并/替换的旧记忆编号（如 fact-0123456789abcdef）。只能填当前用户可见的家庭记忆或自己的个人记忆；把这些内容重写成上面的结论后旧条目会被原子删除。"
                    }
                },
                "required": ["subject", "predicate", "value"]
            }),
        }
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Idempotent { key: "remember".into() }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let get = |k: &str| {
            args.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let subject = get("subject").ok_or_else(|| {
            ToolError::new(ErrorCode::InvalidArgs, "需要 subject", false)
        })?;
        let predicate = get("predicate").ok_or_else(|| {
            ToolError::new(ErrorCode::InvalidArgs, "需要 predicate", false)
        })?;
        let value = get("value").ok_or_else(|| {
            ToolError::new(ErrorCode::InvalidArgs, "需要 value", false)
        })?;
        // 注意：`user` 不能直接当 scope 用——记忆注入按 `user:<id>` 查，
        // 直接写 "user" 会写进一个永远读不回来的作用域（旧实现的 bug）。
        let my_user_scope = self.user_scope(ctx);
        let scope = match get("scope").as_deref() {
            None | Some("family") => "family".to_string(),
            Some("user") => my_user_scope.clone(),
            Some(other) => {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgs,
                    format!("scope 只能是 family / user，收到 {other}"),
                    false,
                ))
            }
        };

        let replaces: Vec<String> = match args.get("replaces") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(items)) => {
                if items.len() > MAX_REPLACES {
                    return Err(ToolError::new(
                        ErrorCode::InvalidArgs,
                        format!("一次最多替换 {MAX_REPLACES} 条记忆，收到 {}", items.len()),
                        false,
                    ));
                }
                let mut ids: Vec<String> = Vec::new();
                for item in items {
                    let id = item
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            ToolError::new(ErrorCode::InvalidArgs, "replaces 里只能是记忆编号字符串", false)
                        })?;
                    if !ids.iter().any(|x| x == id) {
                        ids.push(id.to_owned());
                    }
                }
                ids
            }
            Some(_) => {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgs,
                    "replaces 必须是记忆编号数组",
                    false,
                ))
            }
        };

        let mut old: Vec<(String, String)> = Vec::new();
        for rid in &replaces {
            let doc = ctx
                .docs
                .get(rid)
                .await
                .map_err(|e| ToolError::new(ErrorCode::Unavailable, e, false))?
                .ok_or_else(|| {
                    ToolError::new(ErrorCode::NotFound, format!("要替换的记忆不存在：{rid}"), false)
                })?;
            if doc.kind != "fact" {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgs,
                    format!("只能整理长期记忆：{rid}"),
                    false,
                ));
            }
            if doc.scope != "family" && doc.scope != my_user_scope {
                return Err(ToolError::new(
                    ErrorCode::NotPermitted,
                    format!("这条记忆不在当前可整理的范围内：{rid}"),
                    false,
                ));
            }
            if scope != "family" && doc.scope != scope {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgs,
                    "家庭记忆不能合并成个人记忆",
                    false,
                ));
            }
            old.push((rid.clone(), doc.scope));
        }

        let id = fact_id(&scope, &subject, &predicate);
        // 目标 id 本身会被 upsert 覆盖，不需要再发一条 delete；其余旧条目全部原子删除。
        let deletes: Vec<(String, String)> =
            old.into_iter().filter(|(rid, _)| rid != &id.0).collect();
        let promoted = deletes.iter().filter(|(_, s)| s != &scope).count();

        let mut payload = serde_json::json!({
            "subject": subject, "predicate": predicate, "value": value,
            "confidence": "observed",
            "source_call": ctx.call.0,
        });
        if !deletes.is_empty() {
            payload["merged_from"] = serde_json::json!(
                deletes
                    .iter()
                    .map(|(rid, rscope)| serde_json::json!({"id": rid, "scope": rscope}))
                    .collect::<Vec<_>>()
            );
        }
        if promoted > 0 {
            payload["scope_promoted"] = serde_json::json!(true);
        }

        let mut doc_writes: Vec<DocWrite> = deletes
            .iter()
            .map(|(rid, rscope)| DocWrite {
                id: DocId(rid.clone()),
                kind: "fact".into(),
                scope: rscope.clone(),
                payload: serde_json::json!({}),
                version: 1,
                target: None,
                op: DocOp::Delete,
            })
            .collect();
        doc_writes.push(DocWrite {
            id: id.clone(),
            kind: "fact".into(),
            scope: scope.clone(),
            payload,
            version: 1,
            target: None,
            op: DocOp::Upsert,
        });

        let tag = scope_tag(&scope);
        let mut msg = if deletes.is_empty() {
            format!(
                "已记住（{tag}）：{subject} · {predicate} = {value}  [{}]",
                &id.0[..id.0.len().min(14)]
            )
        } else {
            format!(
                "已整理（{tag}）：{subject} · {predicate} = {value}  [{}]\n已合并并替换 {} 条旧记忆",
                &id.0[..id.0.len().min(14)],
                deletes.len(),
            )
        };
        if promoted > 0 {
            msg.push_str(&format!("（其中 {promoted} 条从个人提升为家庭）"));
        }
        Ok(ToolOutput {
            content: vec![Block::Paragraph(msg)],
            doc_writes,
            artifacts: Vec::new(),
        })
    }
}

/// `memory_list`：只读列出当前用户可见的长期记忆（家庭 + 自己的个人记忆），带完整编号与 scope。
pub struct MemoryListTool {
    identity: Option<Arc<harness_kernel::Directory>>,
}

impl Default for MemoryListTool {
    fn default() -> Self {
        Self { identity: None }
    }
}

impl MemoryListTool {
    pub fn with_identity(mut self, d: Arc<harness_kernel::Directory>) -> Self {
        self.identity = Some(d);
        self
    }
}

#[async_trait]
impl Tool for MemoryListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory_list".into(),
            description: "查看长期记忆的完整编号、作用范围和内容。整理记忆前先用它核对编号；\
只返回全家共享的记忆和当前用户自己的个人记忆，不会看到别人的个人记忆。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["all", "family", "user"],
                        "default": "all",
                        "description": "all=家庭+自己的个人记忆（默认）；family=只看家庭记忆；user=只看自己的个人记忆"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_LIST_LIMIT,
                        "default": DEFAULT_LIST_LIMIT
                    }
                }
            }),
        }
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Pure
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let user_scope = format!("user:{}", resolve_user_id(&self.identity, ctx));
        let scopes = match args.get("scope").and_then(|v| v.as_str()).unwrap_or("all") {
            "all" => vec!["family".to_owned(), user_scope],
            "family" => vec!["family".to_owned()],
            "user" => vec![user_scope],
            other => {
                return Err(ToolError::new(
                    ErrorCode::InvalidArgs,
                    format!("scope 只能是 all / family / user，收到 {other}"),
                    false,
                ))
            }
        };
        let limit = match args.get("limit") {
            None | Some(serde_json::Value::Null) => DEFAULT_LIST_LIMIT,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    ToolError::new(ErrorCode::InvalidArgs, "limit 必须是整数", false)
                })?;
                (n as usize).clamp(1, MAX_LIST_LIMIT)
            }
        };
        let docs = ctx
            .docs
            .list_scoped("fact", &scopes, limit)
            .await
            .map_err(|e| ToolError::new(ErrorCode::Unavailable, e, false))?;
        if docs.is_empty() {
            return Ok(ToolOutput {
                content: vec![Block::Paragraph("还没有符合条件的长期记忆。".into())],
                doc_writes: Vec::new(),
                artifacts: Vec::new(),
            });
        }
        let capped = docs.len() >= limit;
        let mut out = format!("长期记忆（共 {} 条）：\n", docs.len());
        for d in &docs {
            let subj = d.payload["subject"].as_str().unwrap_or("?");
            let pred = d.payload["predicate"].as_str().unwrap_or("?");
            let val = d.payload["value"].as_str().unwrap_or("?");
            out.push_str(&format!(
                "- [{}] [{}] {} · {} = {}\n",
                d.id.0,
                scope_tag(&d.scope),
                subj,
                pred,
                val,
            ));
        }
        if capped {
            out.push_str("（达到本次条数上限，可能还有更多）\n");
        }
        out.push_str("整理合并时用 remember(subject, predicate, value, scope, replaces=[旧编号…])。\n");
        Ok(ToolOutput {
            content: vec![Block::Paragraph(out)],
            doc_writes: Vec::new(),
            artifacts: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_kernel::{ConversationId, Doc, DocId, DocReader, RunId, Workspace};

    #[test]
    fn fact_id_is_stable_and_scope_aware() {
        let a = fact_id("family", "打印机", "型号");
        let b = fact_id("family", "打印机", "型号");
        let c = fact_id("user:1", "打印机", "型号");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    struct FakeDocs {
        items: Vec<Doc>,
    }

    #[async_trait]
    impl DocReader for FakeDocs {
        async fn list(&self, kind: &str, limit: usize) -> Result<Vec<Doc>, String> {
            Ok(self
                .items
                .iter()
                .filter(|d| d.kind == kind)
                .take(limit)
                .cloned()
                .collect())
        }
        async fn get(&self, id: &str) -> Result<Option<Doc>, String> {
            Ok(self.items.iter().find(|d| d.id.0 == id).cloned())
        }
        async fn delete(&self, _id: &str) -> Result<bool, String> {
            Ok(false)
        }
    }

    fn fact(id: &str, scope: &str, subject: &str, predicate: &str, value: &str) -> Doc {
        Doc {
            id: DocId(id.into()),
            kind: "fact".into(),
            scope: scope.into(),
            payload: serde_json::json!({
                "subject": subject, "predicate": predicate, "value": value
            }),
            version: 1,
            valid_from: 0,
            valid_to: None,
        }
    }

    /// `scope=user` 必须落成 `user:<user id>`，且 id 与通道无关（D26）。
    #[tokio::test]
    async fn user_scope_maps_to_user_id() {
        let dir = Arc::new(harness_kernel::Directory {
            owner: Some("owner".into()),
            users: vec![harness_kernel::User {
                id: "owner".into(),
                name: None,
                channels: vec![
                    harness_kernel::Binding::parse("telegram:42").unwrap(),
                    harness_kernel::Binding::parse("weixin:abc@im.wechat").unwrap(),
                ],
            }],
        });
        let tool = RememberTool::default().with_identity(dir);
        let env = crate::NullEnv;
        let ws = Workspace { run: RunId("r".into()), root: "/tmp".into() };
        for (conv, actor) in [("telegram:42:0", "42"), ("weixin:abc@im.wechat:0", "abc@im.wechat")] {
            let ctx = ToolCtx {
                system_prompt: "",
                spawner: None,
                conv: ConversationId(conv.into()),
                actor,
                outbox: &harness_kernel::NullOutbox,
                docs: &harness_kernel::NullDocReader,
                run: RunId("r".into()),
                call: harness_kernel::CallId("call-1".into()),
                workspace: &ws,
                env: &env,
                cancel: tokio_util::sync::CancellationToken::new(),
            };
            let out = tool
                .execute(
                    serde_json::json!({"subject":"我","predicate":"过敏","value":"花生","scope":"user"}),
                    &ctx,
                )
                .await
                .unwrap();
            assert_eq!(out.doc_writes[0].scope, "user:owner", "conv={conv}");
        }
    }

    #[tokio::test]
    async fn execute_returns_doc_write() {
        let env = crate::NullEnv;
        let ws = Workspace { run: RunId("r".into()), root: "/tmp".into() };
        let ctx = ToolCtx {
            system_prompt: "",
            spawner: None,
            conv: ConversationId("c".into()),
            actor: "42",
            outbox: &harness_kernel::NullOutbox,
            docs: &harness_kernel::NullDocReader,
            run: RunId("r".into()),
            call: harness_kernel::CallId("call-1".into()),
            workspace: &ws,
            env: &env,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let out = RememberTool::default()
            .execute(
                serde_json::json!({"subject":"打印机","predicate":"型号","value":"HP M15"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out.doc_writes.len(), 1);
        assert_eq!(out.doc_writes[0].kind, "fact");
        assert_eq!(out.doc_writes[0].scope, "family");
        assert_eq!(out.doc_writes[0].payload["value"], "HP M15");
    }

    #[tokio::test]
    async fn remember_replaces_old_facts_atomically_and_can_promote_scope() {
        let docs = FakeDocs {
            items: vec![
                fact("fact-fam", "family", "地暖", "控温策略（旧）", "旧家庭结论"),
                fact("fact-per", "user:42", "地暖", "我的房间", "旧个人结论"),
            ],
        };
        let env = crate::NullEnv;
        let ws = Workspace { run: RunId("r".into()), root: "/tmp".into() };
        let ctx = ToolCtx {
            system_prompt: "",
            spawner: None,
            conv: ConversationId("telegram:1000:0".into()),
            actor: "42",
            outbox: &harness_kernel::NullOutbox,
            docs: &docs,
            run: RunId("r".into()),
            call: harness_kernel::CallId("call-1".into()),
            workspace: &ws,
            env: &env,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let out = RememberTool::default()
            .execute(
                serde_json::json!({
                    "subject":"地暖", "predicate":"控温策略", "value":"合并后的结论",
                    "scope":"family", "replaces":["fact-fam","fact-per"]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out.doc_writes.len(), 3, "2 delete + 1 upsert");
        assert!(matches!(out.doc_writes[0].op, DocOp::Delete));
        assert!(matches!(out.doc_writes[1].op, DocOp::Delete));
        let up = &out.doc_writes[2];
        assert!(matches!(up.op, DocOp::Upsert));
        assert_eq!(up.scope, "family");
        assert_eq!(up.payload["value"], "合并后的结论");
        assert_eq!(up.payload["merged_from"].as_array().unwrap().len(), 2);
        assert_eq!(up.payload["scope_promoted"], true);
        let text = format!("{:?}", out.content);
        assert!(text.contains("2 条"), "{text}");
        assert!(text.contains("1 条从个人提升为家庭"), "{text}");
    }

    #[tokio::test]
    async fn remember_rejects_demotion_and_other_users_scope() {
        let docs = FakeDocs {
            items: vec![
                fact("fact-fam", "family", "a", "b", "c"),
                fact("fact-other", "user:99", "x", "y", "z"),
            ],
        };
        let env = crate::NullEnv;
        let ws = Workspace { run: RunId("r".into()), root: "/tmp".into() };
        let ctx = ToolCtx {
            system_prompt: "",
            spawner: None,
            conv: ConversationId("telegram:1000:0".into()),
            actor: "42",
            outbox: &harness_kernel::NullOutbox,
            docs: &docs,
            run: RunId("r".into()),
            call: harness_kernel::CallId("call-1".into()),
            workspace: &ws,
            env: &env,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let err = RememberTool::default()
            .execute(
                serde_json::json!({
                    "subject":"x", "predicate":"y", "value":"z",
                    "scope":"user", "replaces":["fact-fam"]
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("家庭"), "{}", err.message);

        let err = RememberTool::default()
            .execute(
                serde_json::json!({
                    "subject":"x", "predicate":"y", "value":"z",
                    "scope":"family", "replaces":["fact-other"]
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("不在当前可整理的范围内"), "{}", err.message);
    }

    #[tokio::test]
    async fn memory_list_only_shows_family_and_own_user_scope() {
        let docs = FakeDocs {
            items: vec![
                fact("fact-fam", "family", "打印机", "型号", "HP M15"),
                fact("fact-mine", "user:42", "我", "过敏", "花生"),
                fact("fact-other", "user:99", "别人", "秘密", "不应出现"),
            ],
        };
        let env = crate::NullEnv;
        let ws = Workspace { run: RunId("r".into()), root: "/tmp".into() };
        let ctx = ToolCtx {
            system_prompt: "",
            spawner: None,
            conv: ConversationId("telegram:1000:0".into()),
            actor: "42",
            outbox: &harness_kernel::NullOutbox,
            docs: &docs,
            run: RunId("r".into()),
            call: harness_kernel::CallId("call-1".into()),
            workspace: &ws,
            env: &env,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let tool = MemoryListTool::default();
        let out = tool.execute(serde_json::json!({}), &ctx).await.unwrap();
        let text = format!("{:?}", out.content);
        assert!(text.contains("fact-fam"), "{text}");
        assert!(text.contains("[家庭]"), "{text}");
        assert!(text.contains("fact-mine"), "{text}");
        assert!(text.contains("[个人]"), "{text}");
        assert!(!text.contains("fact-other"), "{text}");
        assert!(!text.contains("不应出现"), "{text}");

        let out = tool
            .execute(serde_json::json!({"scope":"family"}), &ctx)
            .await
            .unwrap();
        let text = format!("{:?}", out.content);
        assert!(text.contains("fact-fam"), "{text}");
        assert!(!text.contains("fact-mine"), "{text}");
    }
}
