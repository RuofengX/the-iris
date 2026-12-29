//! A2UI 主工作区存储、校验、撤销快照与 `ui_get` / `ui_update` 工具实现。
//!
//! - 持久化 `<数据目录>/ui-workspace.json`（0600、随机临时文件 + rename 原子替换、目录 0700）。
//! - 校验复用 `jsonschema`（Draft 2020-12，禁用远程 ref 解析）+ 宿主图/动作/样式不变量。
//! - 串行提交用同步短临界区（锁内不跨 `await`），写盘与内存 revision 一起提交。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use flate2::Compression;
use flate2::write::DeflateEncoder;
use jsonschema::{Draft, Validator};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::config::UiMode;
use crate::scope::ScopeSnapshot;
use crate::state::HostState;

pub const SURFACE_ID: &str = "main";
pub const SCHEMA_VERSION: u32 = 2;
pub const CATALOG_ID: &str = "https://iris.local/catalogs/iris-main/v1/catalog.json";
pub const WORKSPACE_FILENAME: &str = "ui-workspace.json";

const EVENT_CHANNEL_CAPACITY: usize = 512;
const MAX_UNDO_SNAPSHOTS: usize = 50;
const MAX_BATCH_BYTES: usize = 128 * 1024;
const MAX_DATA_VALUE_BYTES: usize = 256 * 1024;
const MAX_COMPRESSED_ARCHIVE_BYTES: usize = 1024 * 1024;
const MAX_MESSAGES_PER_BATCH: usize = 100;
const MAX_PERSISTED_MESSAGES: usize = 100;
const MAX_LOG_BYTES: usize = 512 * 1024;
const MAX_REACHABLE_COMPONENTS: usize = 1000;
const MAX_TREE_DEPTH: usize = 16;
const MAX_DATA_ARRAY_INDEX: usize = 10_000;
const MAX_PROMPT_BYTES: usize = 65_536;

const MESSAGE_KINDS: [&str; 4] = [
    "createSurface",
    "updateComponents",
    "updateDataModel",
    "deleteSurface",
];

/// 14 套皮肤共享的超集组件白名单（不含 Surface / Modal / 媒体 / 地图 / Slider 等）。
const COMPONENT_WHITELIST: [&str; 24] = [
    "Split",
    "Row",
    "Column",
    "List",
    "Tabs",
    "Card",
    "Text",
    "Button",
    "TextField",
    "CheckBox",
    "Switch",
    "ChoicePicker",
    "Divider",
    "ConversationView",
    "BrowserView",
    "SidebarView",
    "MessageStreamView",
    "ComposerView",
    "StatGroup",
    "Stat",
    "Trend",
    "StepList",
    "DataTable",
    "Badge",
];

/// 对话流组件允许携带的展示配置字段（不含业务身份或样式属性）。
const STREAM_OPTIONAL_KEYS: [&str; 8] = [
    "weight",
    "layout",
    "showTools",
    "showReasoning",
    "showTimestamps",
    "compactTools",
    "headerText",
    "emptyText",
];

const FORBIDDEN_STYLE_PROPS: [&str; 8] = [
    "className",
    "style",
    "html",
    "color",
    "fontSize",
    "fontFamily",
    "borderRadius",
    "dangerouslySetInnerHTML",
];

const ACTION_EVENT_WHITELIST: [&str; 4] = [
    "send_message",
    "switch_conversation",
    "open_settings",
    "open_tools",
];

const FUNCTION_WHITELIST: [&str; 11] = [
    "required",
    "regex",
    "length",
    "numeric",
    "email",
    "formatString",
    "formatNumber",
    "and",
    "or",
    "not",
    "@index",
];

const ENVELOPE_KEYS: [&str; 5] = [
    "id",
    "component",
    "@catalogId",
    "@accessibility",
    "@metadata",
];

/// 最近一次提交被拒绝的错误（供 `ui_get` 与后续诊断读取，不携带超长详情）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastError {
    pub code: String,
    pub message: String,
}

/// 工作区提交/撤销/重置错误：带稳定错误码、可读原因与当前 revision。
#[derive(Debug, Clone)]
pub struct WorkspaceError {
    pub code: String,
    pub message: String,
    pub revision: u64,
}

impl WorkspaceError {
    fn new(code: &str, message: impl Into<String>, revision: u64) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            revision,
        }
    }

    fn revision_conflict(revision: u64) -> Self {
        Self::new(
            "revision_conflict",
            format!("expected_revision 不匹配，当前 revision={revision}"),
            revision,
        )
    }

    fn invariant(message: impl Into<String>, revision: u64) -> Self {
        Self::new("workspace_invariant_violation", message, revision)
    }

    fn limit(message: impl Into<String>, revision: u64) -> Self {
        Self::new("workspace_limit_exceeded", message, revision)
    }

    fn catalog(message: impl Into<String>, revision: u64) -> Self {
        Self::new("catalog_validation_failed", message, revision)
    }

    fn io(error: impl std::fmt::Display, revision: u64) -> Self {
        Self::new(
            "workspace_io_error",
            format!("写工作区文件失败: {error}"),
            revision,
        )
    }
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WorkspaceError {}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedWorkspace {
    #[serde(default = "legacy_schema_version")]
    schema_version: u32,
    #[serde(default = "default_surface_id")]
    surface_id: String,
    revision: u64,
    messages: Vec<Value>,
    #[serde(default)]
    last_error: Option<LastError>,
}

fn legacy_schema_version() -> u32 {
    1
}

fn default_surface_id() -> String {
    SURFACE_ID.to_string()
}

struct WorkspaceInner {
    revision: u64,
    /// 落盘重放序列：首条为折叠点 `createSurface` 完整快照，后续为增量消息。
    messages: Vec<Value>,
    components: BTreeMap<String, Value>,
    data_model: Value,
    undo_stack: VecDeque<(BTreeMap<String, Value>, Value)>,
    last_error: Option<LastError>,
}

impl WorkspaceInner {
    fn default_state(revision: u64, last_error: Option<LastError>) -> Self {
        let (components, data_model) = default_parts();
        Self {
            revision,
            messages: vec![snapshot_create_message(&components, &data_model)],
            components,
            data_model,
            undo_stack: VecDeque::new(),
            last_error,
        }
    }

    fn remember_error(&mut self, error: &WorkspaceError) {
        self.last_error = Some(LastError {
            code: error.code.clone(),
            message: error.message.chars().take(1000).collect(),
        });
    }
}

/// 主窗口工作区存储（挂在 `HostState` 的 `OnceLock` 上惰性初始化）。
pub struct WorkspaceStore {
    dir: PathBuf,
    inner: Mutex<WorkspaceInner>,
    validator: Result<Arc<Validator>, String>,
    events: broadcast::Sender<(String, Value)>,
}

impl WorkspaceStore {
    /// 生产构造：从 `dir/ui-workspace.json` 恢复，缺省使用默认快照。
    pub fn open(dir: PathBuf) -> Self {
        Self::with_validator_result(dir, production_validator())
    }

    /// 指定 JSON Schema 字符串构造（供测试或不依赖导出文件的调用方使用）。
    pub fn with_schema(dir: PathBuf, schema_json: &str) -> Result<Self, String> {
        let schema: Value = serde_json::from_str(schema_json).map_err(|e| e.to_string())?;
        let validator = compile_catalog_validator(&schema).map(Arc::new)?;
        Ok(Self::with_validator_result(dir, Ok(validator)))
    }

    fn with_validator_result(dir: PathBuf, validator: Result<Arc<Validator>, String>) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (inner, migrated) = load_inner(&dir);
        let store = Self {
            dir,
            inner: Mutex::new(inner),
            validator,
            events,
        };
        if migrated {
            // 旧版主画布只包含对话流，升级到新画板（侧栏 + 对话流 + 输入框）时迁移到新版默认简陋骨架并落盘。
            let inner = store.lock();
            let persisted = PersistedWorkspace {
                schema_version: SCHEMA_VERSION,
                surface_id: SURFACE_ID.to_string(),
                revision: inner.revision,
                messages: inner.messages.clone(),
                last_error: inner.last_error.clone(),
            };
            if let Ok(bytes) = serde_json::to_vec(&persisted) {
                let _ = atomic_write_private(
                    &store.dir,
                    WORKSPACE_FILENAME,
                    &bytes,
                    MAX_COMPRESSED_ARCHIVE_BYTES,
                );
            }
        }
        store
    }

    fn lock(&self) -> MutexGuard<'_, WorkspaceInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, Value)> {
        self.events.subscribe()
    }

    /// 非工作区广播（`mode` / `ui_style`），供人工配置切换共用同一 SSE 通道。
    pub fn publish(&self, event_name: &str, payload: Value) {
        let _ = self.events.send((event_name.to_string(), payload));
    }

    /// `GET /api/ui/workspace` 文档：第一条为包含当前完整 `components` 与 `dataModel` 的 `createSurface`。
    pub fn document(&self) -> Value {
        let inner = self.lock();
        let messages = vec![snapshot_create_message(
            &inner.components,
            &inner.data_model,
        )];
        json!({
            "schema_version": SCHEMA_VERSION,
            "surface_id": SURFACE_ID,
            "revision": inner.revision,
            "messages": messages,
        })
    }

    /// `ui_get` 的摘要：只含从 `root` 可达节点的 id/类型/子引用/短文本/绑定路径，不含 dataModel。
    pub fn summary(&self, include_summary: bool) -> Value {
        let inner = self.lock();
        if !include_summary {
            return json!([]);
        }
        let reachable = reachable_from_root(&inner.components).unwrap_or_default();
        let items: Vec<Value> = reachable
            .into_iter()
            .filter_map(|id| {
                let node = inner.components.get(&id)?;
                let mut entry = Map::new();
                entry.insert("id".to_string(), json!(id));
                entry.insert(
                    "component".to_string(),
                    node.get("component").cloned().unwrap_or(Value::Null),
                );
                let children = child_refs_of(node).unwrap_or_default();
                entry.insert("children".to_string(), json!(children));
                for key in ["title", "text", "label"] {
                    if let Some(text) = node.get(key).and_then(Value::as_str) {
                        entry.insert(
                            key.to_string(),
                            json!(text.chars().take(80).collect::<String>()),
                        );
                    }
                }
                let bindings = collect_bindings(node);
                if !bindings.is_empty() {
                    entry.insert("bindings".to_string(), json!(bindings));
                }
                Some(Value::Object(entry))
            })
            .collect();
        json!(items)
    }

    pub fn last_error(&self) -> Option<LastError> {
        self.lock().last_error.clone()
    }

    /// 提交一批 A2UI v1.0 消息（`ui_update` 与人工 `/messages` 共用同一校验与原子落盘路径）。
    pub async fn commit(
        &self,
        expected_revision: u64,
        messages: &[Value],
        source_kind: &str,
        reason: Option<String>,
    ) -> Result<Value, WorkspaceError> {
        let mut inner = self.lock();
        if expected_revision != inner.revision {
            return Err(WorkspaceError::revision_conflict(inner.revision));
        }
        match self.build_commit(&inner, messages) {
            Ok((
                next_messages,
                candidate_components,
                candidate_data_model,
                broadcast_messages,
                file_bytes,
            )) => {
                if let Err(error) = atomic_write_private(
                    &self.dir,
                    WORKSPACE_FILENAME,
                    &file_bytes,
                    MAX_COMPRESSED_ARCHIVE_BYTES,
                ) {
                    let err = WorkspaceError::io(error, inner.revision);
                    inner.remember_error(&err);
                    return Err(err);
                }
                let old_revision = inner.revision;
                let new_revision = old_revision + 1;
                let prev_snapshot = (inner.components.clone(), inner.data_model.clone());
                inner.undo_stack.push_back(prev_snapshot);
                while inner.undo_stack.len() > MAX_UNDO_SNAPSHOTS {
                    inner.undo_stack.pop_front();
                }
                inner.revision = new_revision;
                inner.messages = next_messages;
                inner.components = candidate_components;
                inner.data_model = candidate_data_model;
                inner.last_error = None;

                let mut payload = json!({
                    "type": "workspace",
                    "base_revision": old_revision,
                    "revision": new_revision,
                    "messages": broadcast_messages,
                    "source": {"kind": source_kind},
                });
                if let Some(reason) = reason.filter(|s| !s.is_empty()) {
                    payload["reason"] = Value::String(reason);
                }
                let _ = self.events.send(("workspace".to_string(), payload));
                Ok(json!({
                    "ok": true,
                    "revision": new_revision,
                    "applied": messages.len(),
                }))
            }
            Err(error) => {
                inner.remember_error(&error);
                Err(error)
            }
        }
    }

    /// 计算候选最终态、序列、体积与待广播消息（不落盘、不改 `inner`）。
    #[allow(clippy::type_complexity)]
    fn build_commit(
        &self,
        inner: &WorkspaceInner,
        messages: &[Value],
    ) -> Result<
        (
            Vec<Value>,
            BTreeMap<String, Value>,
            Value,
            Vec<Value>,
            Vec<u8>,
        ),
        WorkspaceError,
    > {
        let revision = inner.revision;
        if messages.is_empty() || messages.len() > MAX_MESSAGES_PER_BATCH {
            return Err(WorkspaceError::limit(
                format!("单批消息条数必须在 1..={MAX_MESSAGES_PER_BATCH} 之间"),
                revision,
            ));
        }
        let batch_bytes = serde_json::to_vec(messages)
            .map_err(|e| WorkspaceError::catalog(e.to_string(), revision))?;
        if batch_bytes.len() > MAX_BATCH_BYTES {
            return Err(WorkspaceError::limit(
                format!("单批消息超过 128KB（{} 字节）", batch_bytes.len()),
                revision,
            ));
        }

        let mut normalized = Vec::with_capacity(messages.len());
        for raw in messages {
            normalized.push(normalize_envelope(raw, revision)?);
        }

        let validator = self.validator.as_ref().map_err(|error| {
            WorkspaceError::catalog(format!("schema 编译失败，无法提交: {error}"), revision)
        })?;
        for message in &normalized {
            if validator.validate(message).is_err() {
                let collected = validator
                    .iter_errors(message)
                    .take(5)
                    .map(|e| format!("{}: {}", e.instance_path(), e))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(WorkspaceError::catalog(
                    collected.chars().take(1000).collect::<String>(),
                    revision,
                ));
            }
        }

        let mut candidate_components = inner.components.clone();
        let mut candidate_data_model = inner.data_model.clone();
        let mut has_create = false;
        for message in &normalized {
            if message.get("createSurface").is_some() {
                has_create = true;
            }
            apply_to_shadow(
                &mut candidate_components,
                &mut candidate_data_model,
                message,
                revision,
            )?;
        }

        let reachable = check_invariants(&candidate_components, revision)?;
        let reachable_set: BTreeSet<String> = reachable.into_iter().collect();
        candidate_components.retain(|id, _| reachable_set.contains(id));

        let mut next_log = if has_create {
            Vec::new()
        } else {
            inner.messages.clone()
        };
        if !has_create {
            next_log.extend(normalized.iter().cloned());
        }
        let log_oversized = next_log.len() > MAX_PERSISTED_MESSAGES
            || match serde_json::to_vec(&next_log) {
                Ok(bytes) => bytes.len() > MAX_LOG_BYTES,
                Err(_) => true,
            };
        if has_create || log_oversized {
            next_log = vec![snapshot_create_message(
                &candidate_components,
                &candidate_data_model,
            )];
        }

        // SSE 广播只发增量（createSurface 在已激活 surface 上会被前端拒绝）。
        let broadcast_messages = if has_create {
            snapshot_delta_messages(&candidate_components, &candidate_data_model)
        } else {
            normalized
        };

        let persisted = PersistedWorkspace {
            schema_version: SCHEMA_VERSION,
            surface_id: SURFACE_ID.to_string(),
            revision: revision + 1,
            messages: next_log.clone(),
            last_error: None,
        };
        let file_bytes =
            serde_json::to_vec(&persisted).map_err(|e| WorkspaceError::io(e, revision))?;
        check_archive_compressed_size(&file_bytes, revision)?;

        Ok((
            next_log,
            candidate_components,
            candidate_data_model,
            broadcast_messages,
            file_bytes,
        ))
    }

    /// 人工撤销上一批变更：弹出上一份快照作为新提交写入，revision 继续加 1。
    pub async fn undo(&self) -> Result<Value, WorkspaceError> {
        let mut inner = self.lock();
        let Some((target_components, target_data_model)) = inner.undo_stack.pop_back() else {
            return Err(WorkspaceError::new(
                "nothing_to_undo",
                "没有可撤销的界面快照",
                inner.revision,
            ));
        };
        let next_log = vec![snapshot_create_message(
            &target_components,
            &target_data_model,
        )];
        let persisted = PersistedWorkspace {
            schema_version: SCHEMA_VERSION,
            surface_id: SURFACE_ID.to_string(),
            revision: inner.revision + 1,
            messages: next_log.clone(),
            last_error: None,
        };
        let file_bytes = match serde_json::to_vec(&persisted) {
            Ok(bytes) => bytes,
            Err(error) => {
                inner
                    .undo_stack
                    .push_back((target_components, target_data_model));
                return Err(WorkspaceError::io(error, inner.revision));
            }
        };
        if let Err(error) = atomic_write_private(
            &self.dir,
            WORKSPACE_FILENAME,
            &file_bytes,
            MAX_COMPRESSED_ARCHIVE_BYTES,
        ) {
            inner
                .undo_stack
                .push_back((target_components, target_data_model));
            return Err(WorkspaceError::io(error, inner.revision));
        }
        let old_revision = inner.revision;
        let new_revision = old_revision + 1;
        inner.revision = new_revision;
        inner.messages = next_log;
        inner.components = target_components.clone();
        inner.data_model = target_data_model.clone();
        inner.last_error = None;
        let payload = json!({
            "type": "workspace",
            "base_revision": old_revision,
            "revision": new_revision,
            "messages": snapshot_delta_messages(&target_components, &target_data_model),
            "source": {"kind": "undo"},
        });
        let _ = self.events.send(("workspace".to_string(), payload));
        Ok(json!({"ok": true, "revision": new_revision}))
    }

    /// 人工恢复默认 `main`（侧栏 + 对话流 + 输入框的未装修简陋骨架），清空撤销栈，revision 加 1。
    pub async fn reset(&self) -> Result<Value, WorkspaceError> {
        let mut inner = self.lock();
        let (target_components, target_data_model) = default_parts();
        let next_log = vec![snapshot_create_message(
            &target_components,
            &target_data_model,
        )];
        let persisted = PersistedWorkspace {
            schema_version: SCHEMA_VERSION,
            surface_id: SURFACE_ID.to_string(),
            revision: inner.revision + 1,
            messages: next_log.clone(),
            last_error: None,
        };
        let file_bytes =
            serde_json::to_vec(&persisted).map_err(|e| WorkspaceError::io(e, inner.revision))?;
        atomic_write_private(
            &self.dir,
            WORKSPACE_FILENAME,
            &file_bytes,
            MAX_COMPRESSED_ARCHIVE_BYTES,
        )
        .map_err(|error| WorkspaceError::io(error, inner.revision))?;
        let old_revision = inner.revision;
        let new_revision = old_revision + 1;
        inner.revision = new_revision;
        inner.messages = next_log;
        inner.components = target_components.clone();
        inner.data_model = target_data_model.clone();
        inner.undo_stack.clear();
        inner.last_error = None;
        let payload = json!({
            "type": "workspace",
            "base_revision": old_revision,
            "revision": new_revision,
            "messages": snapshot_delta_messages(&target_components, &target_data_model),
            "source": {"kind": "reset"},
        });
        let _ = self.events.send(("workspace".to_string(), payload));
        Ok(json!({"ok": true, "revision": new_revision}))
    }
}

fn production_validator() -> Result<Arc<Validator>, String> {
    static CACHE: OnceLock<Result<Arc<Validator>, String>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let text = include_str!("../schemas/a2ui-catalog.schema.json");
            let schema: Value = serde_json::from_str(text)
                .map_err(|e| format!("a2ui-catalog.schema.json 解析失败: {e}"))?;
            compile_catalog_validator(&schema).map(Arc::new)
        })
        .clone()
}

/// 编译 Draft 2020-12 离线校验器：不使用默认 HTTP/文件解析 feature，并尽量把同文档内 `$ref` 本地化。
fn compile_catalog_validator(schema: &Value) -> Result<Validator, String> {
    let mut schema = unwrap_schema_if_needed(schema);
    hoist_nested_def_maps(&mut schema);
    normalize_empty_combinators(&mut schema);
    let root_defs = schema
        .get("$defs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    localize_refs(&mut schema, &root_defs);
    jsonschema::options()
        .with_draft(Draft::Draft202012)
        .build(&schema)
        .map_err(|e| format!("{}: {e}", e.instance_path()))
}

/// 部分导出脚本把组件/函数映射直接放进 `$defs.components` / `$defs.functions`：
/// 在 Draft 2020-12 中 `$defs` 的每个值都是子 schema，函数名 `required` 会与 JSON Schema
/// 关键字 `required` 冲突导致元校验失败。这里把其中的条目扁平提升为独立 `$defs` 条目并改写引用。
fn hoist_nested_def_maps(schema: &mut Value) {
    let mut moved = Vec::new();
    if let Some(defs) = schema.get_mut("$defs").and_then(Value::as_object_mut) {
        for (group, prefix) in [("components", "iris_comp_"), ("functions", "iris_fn_")] {
            if let Some(Value::Object(entries)) = defs.remove(group) {
                for (name, def_schema) in entries {
                    let new_key = format!("{prefix}{name}");
                    defs.insert(new_key.clone(), def_schema);
                    moved.push((
                        format!("#/$defs/{group}/{name}"),
                        format!("#/$defs/{new_key}"),
                    ));
                }
            }
        }
    }
    if !moved.is_empty() {
        rewrite_ref_prefixes(schema, &moved);
    }
}

fn rewrite_ref_prefixes(value: &mut Value, mapping: &[(String, String)]) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                for (from, to) in mapping {
                    if reference == from || reference.starts_with(&format!("{from}/")) {
                        let rest = reference.strip_prefix(from.as_str()).unwrap_or("");
                        map.insert("$ref".to_string(), json!(format!("{to}{rest}")));
                        break;
                    }
                }
            }
            for child in map.values_mut() {
                rewrite_ref_prefixes(child, mapping);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_ref_prefixes(item, mapping);
            }
        }
        _ => {}
    }
}

/// JSON Schema 中空 `oneOf: []` / `anyOf: []` 语义恒假、`allOf: []` 语义恒真；
/// 规范化为布尔 schema（等价且符合 Draft 2020-12 元 schema 的 minItems 约束）。
fn normalize_empty_combinators(value: &mut Value) {
    if let Value::Object(map) = value {
        let empty_false = map
            .get("oneOf")
            .or_else(|| map.get("anyOf"))
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if empty_false {
            *value = Value::Bool(false);
            return;
        }
        let empty_allof = map
            .get("allOf")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if empty_allof {
            map.remove("allOf");
        }
        for child in map.values_mut() {
            normalize_empty_combinators(child);
        }
    } else if let Value::Array(items) = value {
        for item in items {
            normalize_empty_combinators(item);
        }
    }
}

fn unwrap_schema_if_needed(schema: &Value) -> Value {
    let Some(object) = schema.as_object() else {
        return schema.clone();
    };
    let schema_keys = [
        "type",
        "oneOf",
        "anyOf",
        "allOf",
        "$ref",
        "properties",
        "const",
        "enum",
    ];
    if schema_keys.iter().any(|key| object.contains_key(*key)) {
        return schema.clone();
    }
    for key in ["schema", "envelope", "agent_to_renderer"] {
        if let Some(inner) = object.get(key).filter(|v| v.is_object()) {
            return inner.clone();
        }
    }
    schema.clone()
}

fn localize_refs(value: &mut Value, root_defs: &Map<String, Value>) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str)
                && let Some((prefix, fragment)) = reference.split_once('#')
                && !prefix.is_empty()
                && fragment.starts_with("/$defs/")
            {
                let name = fragment
                    .trim_start_matches("/$defs/")
                    .split('/')
                    .next()
                    .unwrap_or("");
                if root_defs.contains_key(name) {
                    map.insert("$ref".to_string(), json!(format!("#{fragment}")));
                }
            }
            for child in map.values_mut() {
                localize_refs(child, root_defs);
            }
        }
        Value::Array(items) => {
            for item in items {
                localize_refs(item, root_defs);
            }
        }
        _ => {}
    }
}

fn load_inner(dir: &Path) -> (WorkspaceInner, bool) {
    let path = dir.join(WORKSPACE_FILENAME);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (WorkspaceInner::default_state(0, None), false);
        }
        Err(error) => {
            return (
                WorkspaceInner::default_state(
                    0,
                    Some(LastError {
                        code: "workspace_load_failed".to_string(),
                        message: format!(
                            "读取 ui-workspace.json 失败，暂用默认快照（原文件未覆盖）: {error}"
                        ),
                    }),
                ),
                false,
            );
        }
    };
    match parse_persisted(&raw) {
        Ok((inner, migrated)) => (inner, migrated),
        Err(message) => (
            WorkspaceInner::default_state(
                0,
                Some(LastError {
                    code: "workspace_load_failed".to_string(),
                    message: format!(
                        "恢复 ui-workspace.json 失败，暂用默认快照（原文件未覆盖）: {message}"
                    )
                    .chars()
                    .take(1000)
                    .collect(),
                }),
            ),
            false,
        ),
    }
}

fn parse_persisted(raw: &str) -> Result<(WorkspaceInner, bool), String> {
    let file: PersistedWorkspace = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if file.surface_id != SURFACE_ID || file.messages.is_empty() {
        return Err("surface_id 不是 main 或消息序列为空".to_string());
    }
    if file.schema_version < SCHEMA_VERSION {
        // 旧版存档只把 ConversationView 当主区：迁移到包含侧栏/对话流/输入框的新版简陋默认骨架，
        // 保留原 revision，保证已打开窗口的 revision 单调前进。
        return Ok((WorkspaceInner::default_state(file.revision, None), true));
    }
    let mut components = BTreeMap::new();
    let mut data_model = json!({});
    for message in &file.messages {
        let normalized = normalize_envelope(message, file.revision).map_err(|e| e.message)?;
        apply_to_shadow(&mut components, &mut data_model, &normalized, file.revision)
            .map_err(|e| e.message)?;
    }
    check_invariants(&components, file.revision).map_err(|e| e.message)?;
    Ok((
        WorkspaceInner {
            revision: file.revision,
            messages: file.messages,
            components,
            data_model,
            undo_stack: VecDeque::new(),
            last_error: file.last_error,
        },
        false,
    ))
}

fn check_archive_compressed_size(bytes: &[u8], revision: u64) -> Result<(), WorkspaceError> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(bytes)
        .map_err(|e| WorkspaceError::io(e, revision))?;
    let compressed = encoder
        .finish()
        .map_err(|e| WorkspaceError::io(e, revision))?;
    if compressed.len() > MAX_COMPRESSED_ARCHIVE_BYTES {
        return Err(WorkspaceError::limit(
            format!("压缩后存档超过 1MB（{} 字节）", compressed.len()),
            revision,
        ));
    }
    Ok(())
}

fn atomic_write_private(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    max_compressed_bytes: usize,
) -> std::io::Result<()> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes)?;
    let compressed = encoder.finish()?;
    if compressed.len() > max_compressed_bytes {
        return Err(std::io::Error::other("压缩后存档超过大小上限"));
    }

    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let tmp_path = dir.join(format!(".{filename}.{}.tmp", crate::scope::random_hex(8)));
    let final_path = dir.join(filename);

    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        if final_path.exists() {
            std::fs::remove_file(&final_path)?;
        }
        std::fs::rename(&tmp_path, &final_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&final_path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

fn default_parts() -> (BTreeMap<String, Value>, Value) {
    // 默认未装修的简陋骨架：只有侧栏 + 对话流 + 输入框，放在极简横排里，不带装修卡片或额外装饰。
    // 用户手动点「装修界面」后，模型才用 ui_update 在此基础上做风格化装修。
    let components = BTreeMap::from([
        (
            "root".to_string(),
            json!({"id": "root", "component": "Row", "children": ["sidebar", "conversation"]}),
        ),
        (
            "sidebar".to_string(),
            json!({"id": "sidebar", "component": "SidebarView"}),
        ),
        (
            "conversation".to_string(),
            json!({"id": "conversation", "component": "Column", "children": ["stream", "composer"], "weight": 1}),
        ),
        (
            "stream".to_string(),
            json!({"id": "stream", "component": "MessageStreamView", "weight": 1}),
        ),
        (
            "composer".to_string(),
            json!({"id": "composer", "component": "ComposerView"}),
        ),
    ]);
    (components, json!({}))
}

fn snapshot_create_message(components: &BTreeMap<String, Value>, data_model: &Value) -> Value {
    let list: Vec<Value> = components.values().cloned().collect();
    let data = if data_model.is_object() {
        data_model.clone()
    } else {
        json!({})
    };
    json!({
        "version": "1.0",
        "createSurface": {
            "surfaceId": SURFACE_ID,
            "catalogId": CATALOG_ID,
            "components": list,
            "dataModel": data,
        }
    })
}

fn snapshot_delta_messages(components: &BTreeMap<String, Value>, data_model: &Value) -> Vec<Value> {
    let list: Vec<Value> = components.values().cloned().collect();
    vec![
        json!({
            "version": "1.0",
            "updateComponents": {"surfaceId": SURFACE_ID, "components": list}
        }),
        json!({
            "version": "1.0",
            "updateDataModel": {"surfaceId": SURFACE_ID, "path": "/", "value": data_model}
        }),
    ]
}

fn envelope_kind(
    message: &Value,
    revision: u64,
) -> Result<(&str, &Map<String, Value>), WorkspaceError> {
    let Some(object) = message.as_object() else {
        return Err(WorkspaceError::catalog("消息必须是 JSON 对象", revision));
    };
    if object.get("version").and_then(Value::as_str) != Some("1.0") {
        return Err(WorkspaceError::catalog(
            "消息 version 必须为字符串 \"1.0\"",
            revision,
        ));
    }
    let keys: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "version")
        .collect();
    if keys.len() != 1 || !MESSAGE_KINDS.contains(&keys[0]) {
        return Err(WorkspaceError::catalog(
            format!(
                "消息除 version 外必须恰好包含一个允许键（{}），收到: {keys:?}",
                MESSAGE_KINDS.join("/")
            ),
            revision,
        ));
    }
    let kind = keys[0];
    let Some(body) = object.get(kind).and_then(Value::as_object) else {
        return Err(WorkspaceError::catalog(
            format!("{kind} 载荷必须是对象"),
            revision,
        ));
    };
    Ok((kind, body))
}

fn normalize_envelope(raw: &Value, revision: u64) -> Result<Value, WorkspaceError> {
    let (kind, body) = envelope_kind(raw, revision)?;
    if body.get("surfaceId").and_then(Value::as_str) != Some(SURFACE_ID) {
        return Err(WorkspaceError::catalog(
            format!("{kind}.surfaceId 必须等于 \"main\""),
            revision,
        ));
    }
    if kind == "deleteSurface" {
        return Err(WorkspaceError::invariant(
            "main_not_deletable: main 主工作区不可删除（main surface cannot be deleted）",
            revision,
        ));
    }

    let mut message = raw.clone();
    let body_obj = message
        .get_mut(kind)
        .and_then(Value::as_object_mut)
        .expect("上面已校验为对象");
    if kind == "createSurface" {
        if let Some(theme) = body_obj.get("theme") {
            if !theme.is_null() {
                return Err(WorkspaceError::catalog(
                    "createSurface.theme 不允许指定：视觉完全由宿主二级风格决定",
                    revision,
                ));
            }
            body_obj.remove("theme");
        }
        match body_obj.get("catalogId") {
            None | Some(Value::Null) => {
                body_obj.insert("catalogId".to_string(), json!(CATALOG_ID));
            }
            Some(value) if value.as_str() == Some(CATALOG_ID) => {}
            Some(_) => {
                return Err(WorkspaceError::catalog(
                    format!("createSurface.catalogId 只能是 {CATALOG_ID}"),
                    revision,
                ));
            }
        }
        if let Some(data_model) = body_obj.get("dataModel") {
            if !data_model.is_object() {
                return Err(WorkspaceError::catalog(
                    "createSurface.dataModel 必须是对象",
                    revision,
                ));
            }
            check_single_value_size(data_model, revision)?;
        }
        if let Some(components) = body_obj.get("components") {
            check_components_array(components, revision)?;
        }
    } else if kind == "updateComponents" {
        let components = body_obj
            .get("components")
            .ok_or_else(|| WorkspaceError::catalog("updateComponents 缺少 components", revision))?;
        check_components_array(components, revision)?;
    } else if kind == "updateDataModel" {
        let value = body_obj
            .get("value")
            .ok_or_else(|| WorkspaceError::catalog("updateDataModel 缺少 value", revision))?;
        check_single_value_size(value, revision)?;
        if let Some(path) = body_obj.get("path")
            && !path.is_string()
        {
            return Err(WorkspaceError::catalog(
                "updateDataModel.path 必须是字符串",
                revision,
            ));
        }
    }
    Ok(message)
}

fn check_single_value_size(value: &Value, revision: u64) -> Result<(), WorkspaceError> {
    let bytes =
        serde_json::to_vec(value).map_err(|e| WorkspaceError::catalog(e.to_string(), revision))?;
    if bytes.len() > MAX_DATA_VALUE_BYTES {
        return Err(WorkspaceError::limit(
            format!("dataModel 单值超过 256KB（{} 字节）", bytes.len()),
            revision,
        ));
    }
    Ok(())
}

fn check_components_array(value: &Value, revision: u64) -> Result<(), WorkspaceError> {
    let Some(items) = value.as_array() else {
        return Err(WorkspaceError::catalog("components 必须是数组", revision));
    };
    if items.is_empty() {
        return Err(WorkspaceError::catalog("components 数组不能为空", revision));
    }
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(WorkspaceError::catalog("组件条目必须是对象", revision));
        };
        let id_ok = obj
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty() && id.chars().count() <= 200);
        if !id_ok {
            return Err(WorkspaceError::catalog(
                "组件条目必须有非空字符串 id",
                revision,
            ));
        }
        if obj.get("component").and_then(Value::as_str).is_none() {
            return Err(WorkspaceError::catalog(
                "组件条目必须有字符串 component 类型名",
                revision,
            ));
        }
    }
    Ok(())
}

fn apply_to_shadow(
    components: &mut BTreeMap<String, Value>,
    data_model: &mut Value,
    message: &Value,
    revision: u64,
) -> Result<(), WorkspaceError> {
    let (kind, body) = envelope_kind(message, revision)?;
    match kind {
        "createSurface" => {
            components.clear();
            if let Some(items) = body.get("components").and_then(Value::as_array) {
                for item in items {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        components.insert(id.to_string(), item.clone());
                    }
                }
            }
            *data_model = body.get("dataModel").cloned().unwrap_or_else(|| json!({}));
        }
        "updateComponents" => {
            if let Some(items) = body.get("components").and_then(Value::as_array) {
                for item in items {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        components.insert(id.to_string(), item.clone());
                    }
                }
            }
        }
        "updateDataModel" => {
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let value = body.get("value").cloned().unwrap_or(Value::Null);
            set_data_model_value(data_model, path, value, revision)?;
        }
        "deleteSurface" => {
            return Err(WorkspaceError::invariant(
                "main_not_deletable: main 主工作区不可删除",
                revision,
            ));
        }
        _ => {}
    }
    Ok(())
}

fn set_data_model_value(
    data_model: &mut Value,
    path: &str,
    value: Value,
    revision: u64,
) -> Result<(), WorkspaceError> {
    let segments = parse_pointer_segments(path, revision)?;
    if segments.is_empty() {
        *data_model = if value.is_null() { json!({}) } else { value };
        return Ok(());
    }

    let mut current = data_model;
    for (index, segment) in segments[..segments.len() - 1].iter().enumerate() {
        let next_is_index = segments[index + 1].parse::<usize>().is_ok();
        if current.is_null() {
            *current = if segment.parse::<usize>().is_ok() {
                json!([])
            } else {
                json!({})
            };
        }
        match current {
            Value::Object(object) => {
                let entry = object.entry(segment.clone()).or_insert(Value::Null);
                if entry.is_null() {
                    *entry = if next_is_index { json!([]) } else { json!({}) };
                }
                current = entry;
            }
            Value::Array(array) => {
                let idx = parse_array_index(segment, revision)?;
                if array.len() <= idx {
                    array.resize(idx + 1, Value::Null);
                }
                if array[idx].is_null() {
                    array[idx] = if next_is_index { json!([]) } else { json!({}) };
                }
                current = &mut array[idx];
            }
            _ => {
                return Err(WorkspaceError::invariant(
                    format!("dataModel 路径 {path} 在 {segment} 处穿过非对象/数组值"),
                    revision,
                ));
            }
        }
    }

    let last = &segments[segments.len() - 1];
    if last.parse::<usize>().is_ok() && current.is_null() {
        *current = json!([]);
    }
    if let Some(object) = current.as_object_mut() {
        if value.is_null() {
            object.remove(last);
        } else {
            object.insert(last.clone(), value);
        }
        return Ok(());
    }
    if let Some(array) = current.as_array_mut() {
        if last == "-" {
            array.push(value);
            return Ok(());
        }
        let idx = parse_array_index(last, revision)?;
        if value.is_null() && idx >= array.len() {
            return Ok(());
        }
        if array.len() <= idx {
            array.resize(idx + 1, Value::Null);
        }
        array[idx] = value;
        return Ok(());
    }
    Err(WorkspaceError::invariant(
        format!("dataModel 根或父节点不是对象/数组，无法写入 {path}"),
        revision,
    ))
}

fn parse_array_index(segment: &str, revision: u64) -> Result<usize, WorkspaceError> {
    if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WorkspaceError::invariant(
            format!("数组下标必须是数字: {segment}"),
            revision,
        ));
    }
    let idx = segment
        .parse::<usize>()
        .map_err(|_| WorkspaceError::invariant(format!("数组下标过大: {segment}"), revision))?;
    if idx > MAX_DATA_ARRAY_INDEX {
        return Err(WorkspaceError::limit(
            format!("数组下标超过 {MAX_DATA_ARRAY_INDEX}"),
            revision,
        ));
    }
    Ok(idx)
}

fn parse_pointer_segments(path: &str, revision: u64) -> Result<Vec<String>, WorkspaceError> {
    if path.is_empty() || path == "/" {
        return Ok(Vec::new());
    }
    if !path.starts_with('/') {
        return Err(WorkspaceError::catalog(
            format!("JSON Pointer 必须以 '/' 开头: {path}"),
            revision,
        ));
    }
    let mut out = Vec::new();
    for raw in path.split('/').filter(|part| !part.is_empty()) {
        let segment = unescape_pointer_segment(raw, revision)?;
        if matches!(segment.as_str(), "__proto__" | "constructor" | "prototype") {
            return Err(WorkspaceError::invariant(
                format!("禁止写入原型污染路径段: {segment}"),
                revision,
            ));
        }
        out.push(segment);
    }
    Ok(out)
}

fn unescape_pointer_segment(raw: &str, revision: u64) -> Result<String, WorkspaceError> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('/'),
                _ => {
                    return Err(WorkspaceError::catalog(
                        format!("非法 JSON Pointer 转义: {raw}"),
                        revision,
                    ));
                }
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn child_refs_of(component: &Value) -> Result<Vec<String>, WorkspaceError> {
    let mut refs = Vec::new();
    if let Some(child) = component.get("child") {
        if let Some(id) = child.as_str() {
            refs.push(id.to_string());
        } else if !child.is_null() {
            return Err(WorkspaceError::invariant(
                "child 引用必须是组件 id 字符串",
                0,
            ));
        }
    }
    if let Some(children) = component.get("children") {
        if let Some(array) = children.as_array() {
            for item in array {
                if let Some(id) = item.as_str() {
                    refs.push(id.to_string());
                } else {
                    return Err(WorkspaceError::invariant(
                        "children 数组元素必须是组件 id 字符串",
                        0,
                    ));
                }
            }
        } else if let Some(object) = children.as_object() {
            if let Some(template_id) = object.get("componentId").and_then(Value::as_str) {
                refs.push(template_id.to_string());
            } else {
                return Err(WorkspaceError::invariant(
                    "模板 children 必须含字符串 componentId",
                    0,
                ));
            }
        } else {
            return Err(WorkspaceError::invariant(
                "children 必须是字符串数组或模板对象",
                0,
            ));
        }
    }
    if let Some(array) = component.get("tabs").and_then(Value::as_array) {
        for tab in array {
            if let Some(id) = tab.get("child").and_then(Value::as_str) {
                refs.push(id.to_string());
            } else {
                return Err(WorkspaceError::invariant("tabs 每项必须含字符串 child", 0));
            }
        }
    }
    Ok(refs)
}

fn reachable_from_root(
    components: &BTreeMap<String, Value>,
) -> Result<Vec<String>, WorkspaceError> {
    if !components.contains_key("root") {
        return Err(WorkspaceError::invariant("工作区缺少 root 组件", 0));
    }
    let mut visited = BTreeSet::new();
    let mut on_path = BTreeSet::new();
    visit_component("root", 1, components, &mut on_path, &mut visited)?;
    let mut pre_order = Vec::with_capacity(visited.len());
    collect_pre_order("root", components, &mut BTreeSet::new(), &mut pre_order);
    Ok(pre_order)
}

fn visit_component(
    id: &str,
    depth: usize,
    components: &BTreeMap<String, Value>,
    on_path: &mut BTreeSet<String>,
    visited: &mut BTreeSet<String>,
) -> Result<(), WorkspaceError> {
    if on_path.contains(id) {
        return Err(WorkspaceError::invariant(
            format!("组件引用成环，涉及 {id}"),
            0,
        ));
    }
    if depth > MAX_TREE_DEPTH {
        return Err(WorkspaceError::limit(
            format!("组件树深度超过 {MAX_TREE_DEPTH}（在 {id} 处）"),
            0,
        ));
    }
    if visited.contains(id) {
        return Ok(());
    }
    let node = components
        .get(id)
        .ok_or_else(|| WorkspaceError::invariant(format!("引用了不存在的子组件: {id}"), 0))?;
    on_path.insert(id.to_string());
    let refs = child_refs_of(node).map_err(|e| WorkspaceError::invariant(e.message, 0))?;
    for child in refs {
        visit_component(&child, depth + 1, components, on_path, visited)?;
    }
    on_path.remove(id);
    visited.insert(id.to_string());
    if visited.len() > MAX_REACHABLE_COMPONENTS {
        return Err(WorkspaceError::limit(
            format!("可达组件数超过 {MAX_REACHABLE_COMPONENTS}"),
            0,
        ));
    }
    Ok(())
}

fn collect_pre_order(
    id: &str,
    components: &BTreeMap<String, Value>,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    if !seen.insert(id.to_string()) {
        return;
    }
    out.push(id.to_string());
    if let Some(node) = components.get(id) {
        for child in child_refs_of(node).unwrap_or_default() {
            collect_pre_order(&child, components, seen, out);
        }
    }
}

fn check_invariants(
    components: &BTreeMap<String, Value>,
    revision: u64,
) -> Result<Vec<String>, WorkspaceError> {
    if components
        .get("root")
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        != Some("root")
    {
        return Err(WorkspaceError::invariant(
            "root 组件必须存在且 id == \"root\"",
            revision,
        ));
    }
    let reachable = reachable_from_root(components)
        .map_err(|e| WorkspaceError::new(&e.code, e.message, revision))?;

    let mut has_conversation_view = false;
    let mut has_composer_view = false;
    for id in &reachable {
        let node = &components[id];
        let component_type = node.get("component").and_then(Value::as_str).unwrap_or("");
        if !COMPONENT_WHITELIST.contains(&component_type) {
            return Err(WorkspaceError::invariant(
                format!("组件类型不在白名单内: {component_type}（节点 {id}）"),
                revision,
            ));
        }
        if matches!(component_type, "ConversationView" | "MessageStreamView") {
            has_conversation_view = true;
        }
        if component_type == "ComposerView" {
            has_composer_view = true;
        }
        if let Some(catalog_id) = node.get("@catalogId")
            && catalog_id.as_str() != Some(CATALOG_ID)
        {
            return Err(WorkspaceError::invariant(
                format!("节点 {id} 的 @catalogId 不是 Iris 目录"),
                revision,
            ));
        }
        check_component_style_props(node, revision)?;
        match component_type {
            "BrowserView" => {
                check_component_extra_keys(node, id, &["weight", "instanceId"], component_type, revision)?;
            }
            "ConversationView" | "MessageStreamView" => {
                check_component_extra_keys(node, id, &STREAM_OPTIONAL_KEYS, component_type, revision)?;
                check_stream_options(node, id, revision)?;
            }
            "SidebarView" => {
                check_component_extra_keys(node, id, &["weight", "width"], component_type, revision)?;
                if let Some(width) = node.get("width") {
                    let valid = width.as_u64().is_some_and(|w| (160..=720).contains(&w));
                    if !valid {
                        return Err(WorkspaceError::invariant(
                            format!("SidebarView.width 必须是 160..=720 的整数（节点 {id}）"),
                            revision,
                        ));
                    }
                }
            }
            "ComposerView" => {
                check_component_extra_keys(node, id, &["weight", "placeholder"], component_type, revision)?;
                if let Some(ph) = node.get("placeholder") {
                    if !ph.as_str().is_some_and(|s| s.chars().count() <= 200) {
                        return Err(WorkspaceError::invariant(
                            format!("ComposerView.placeholder 必须是长度不超过 200 的字符串（节点 {id}）"),
                            revision,
                        ));
                    }
                }
            }
            _ => {}
        }
        scan_component_values(node, revision)?;
    }

    if !has_conversation_view {
        return Err(WorkspaceError::invariant(
            "主工作区可达组件树至少需要一个 MessageStreamView 或 ConversationView",
            revision,
        ));
    }
    if !has_composer_view {
        return Err(WorkspaceError::invariant(
            "主工作区可达组件树至少需要一个 ComposerView（保证用户始终可以输入消息）",
            revision,
        ));
    }
    Ok(reachable)
}

fn check_component_extra_keys(
    node: &Value,
    id: &str,
    allowed: &[&str],
    component_type: &str,
    revision: u64,
) -> Result<(), WorkspaceError> {
    let extra: Vec<&String> = node
        .as_object()
        .map(|map| {
            map.keys()
                .filter(|key| !ENVELOPE_KEYS.contains(&key.as_str()) && !allowed.contains(&key.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if !extra.is_empty() {
        return Err(WorkspaceError::invariant(
            format!("{component_type} 包含不允许的属性（{id} 多余字段: {extra:?}）"),
            revision,
        ));
    }
    Ok(())
}

fn check_stream_options(node: &Value, id: &str, revision: u64) -> Result<(), WorkspaceError> {
    if let Some(layout) = node.get("layout") {
        let ok = layout
            .as_str()
            .is_some_and(|s| matches!(s, "bubble" | "compact" | "card" | "log"));
        if !ok {
            return Err(WorkspaceError::invariant(
                format!("{id} 的 layout 只能是 bubble/compact/card/log"),
                revision,
            ));
        }
    }
    for key in ["showTools", "showReasoning", "showTimestamps", "compactTools"] {
        if let Some(value) = node.get(key)
            && !value.is_boolean()
        {
            return Err(WorkspaceError::invariant(
                format!("{id} 的 {key} 必须是布尔值"),
                revision,
            ));
        }
    }
    for (key, max_chars) in [("headerText", 120usize), ("emptyText", 200usize)] {
        if let Some(value) = node.get(key)
            && !value.as_str().is_some_and(|s| s.chars().count() <= max_chars)
        {
            return Err(WorkspaceError::invariant(
                format!("{id} 的 {key} 必须是长度不超过 {max_chars} 的字符串"),
                revision,
            ));
        }
    }
    Ok(())
}

fn check_component_style_props(component: &Value, revision: u64) -> Result<(), WorkspaceError> {
    for container in [
        component.as_object(),
        component.get("props").and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    {
        for forbidden in FORBIDDEN_STYLE_PROPS {
            if container.contains_key(forbidden) {
                return Err(WorkspaceError::invariant(
                    format!("禁止样式注入属性 `{forbidden}`"),
                    revision,
                ));
            }
        }
    }
    Ok(())
}

fn scan_component_values(value: &Value, revision: u64) -> Result<(), WorkspaceError> {
    match value {
        Value::Object(map) => {
            if map.contains_key("functionCall") {
                return Err(WorkspaceError::invariant(
                    "禁止 functionCall 动作，只支持白名单 event",
                    revision,
                ));
            }
            if let Some(action) = map.get("action") {
                check_action_value(action, revision)?;
            }
            if let Some(call_name) = map.get("@call").and_then(Value::as_str) {
                check_function_name(call_name, revision)?;
            } else if map.contains_key("args")
                && let Some(call_name) = map.get("call").and_then(Value::as_str)
            {
                check_function_name(call_name, revision)?;
            }
            for child in map.values() {
                scan_component_values(child, revision)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                scan_component_values(item, revision)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_function_name(name: &str, revision: u64) -> Result<(), WorkspaceError> {
    if FUNCTION_WHITELIST.contains(&name) || name == "index" {
        return Ok(());
    }
    Err(WorkspaceError::invariant(
        format!("函数 `{name}` 不在纯计算白名单内"),
        revision,
    ))
}

fn check_action_value(action: &Value, revision: u64) -> Result<(), WorkspaceError> {
    let Some(object) = action.as_object() else {
        return Err(WorkspaceError::invariant("action 必须是对象", revision));
    };
    if object.contains_key("functionCall") {
        return Err(WorkspaceError::invariant(
            "action 禁止 functionCall",
            revision,
        ));
    }
    let Some(event) = object.get("event").and_then(Value::as_object) else {
        return Err(WorkspaceError::invariant(
            "action 只能包含白名单 event",
            revision,
        ));
    };
    let name = event.get("name").and_then(Value::as_str).unwrap_or("");
    if !ACTION_EVENT_WHITELIST.contains(&name) {
        return Err(WorkspaceError::invariant(
            format!("action 事件 `{name}` 不在白名单内"),
            revision,
        ));
    }
    Ok(())
}

fn collect_bindings(node: &Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    fn walk(value: &Value, out: &mut BTreeSet<String>) {
        if out.len() >= 20 {
            return;
        }
        match value {
            Value::Object(map) => {
                if let Some(path) = map.get("@path").and_then(Value::as_str) {
                    out.insert(path.chars().take(120).collect::<String>());
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    walk(node, &mut out);
    out.into_iter().take(20).collect()
}

/// A2UI Express 提示词临时注入判定：仅 A2UI 响应式模式 + 本机本地目标。
pub fn prompt_instructions(state: &HostState, is_local_target: bool) -> Option<String> {
    if !is_local_target {
        return None;
    }
    let mode = { state.config_snapshot().ui.mode };
    if mode != UiMode::A2uiResponsive {
        return None;
    }
    let prompt = include_str!("../assets/a2ui-express-prompt.md");
    if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
        return None;
    }
    Some(prompt.to_string())
}

/// 契约 12.1.7 命名别名（`a2ui::prompt_metadata`）。
pub fn prompt_metadata(state: &HostState, is_local_target: bool) -> Option<String> {
    prompt_instructions(state, is_local_target)
}

/// `ui_get` / `ui_update` 分发入口（审批、工具卡记录与 SSE 由 `agent_mcp` 统一处理）。
pub async fn call_ui(
    state: &Arc<HostState>,
    scope: &ScopeSnapshot,
    name: &str,
    input: &Value,
) -> Result<String, String> {
    if !scope.is_local_conversation {
        return Err("ui_forbidden: 对端会话不允许使用界面工具".to_string());
    }
    let object = input
        .as_object()
        .ok_or_else(|| "invalid_params: 工具入参必须是 JSON 对象".to_string())?;
    match name {
        "ui_get" => {
            for key in object.keys() {
                if key != "include_summary" {
                    return Err(format!("invalid_params: ui_get 不支持参数 `{key}`"));
                }
            }
            let include_summary = match object.get("include_summary") {
                None => true,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| "invalid_params: include_summary 必须是布尔值".to_string())?,
            };
            let config = state.config_snapshot();
            let store = state.ui_workspace();
            let last_error = store.last_error();
            Ok(json!({
                "ok": true,
                "mode": config.ui.mode.as_str(),
                "a2ui_style": config.ui.a2ui_style.as_str(),
                "revision": store.revision(),
                "surface_id": SURFACE_ID,
                "summary": store.summary(include_summary),
                "last_error": last_error,
            })
            .to_string())
        }
        "ui_update" => {
            let mode = { state.config_snapshot().ui.mode };
            if mode != UiMode::A2uiResponsive {
                return Err(
                    "ui_mode_inactive: ui_update 仅在 ui.mode=a2ui_responsive 时可用，当前为预设紧凑模式"
                        .to_string(),
                );
            }
            for key in object.keys() {
                if !matches!(key.as_str(), "expected_revision" | "messages" | "reason") {
                    return Err(format!("invalid_params: ui_update 不支持参数 `{key}`"));
                }
            }
            let expected_revision = object
                .get("expected_revision")
                .and_then(Value::as_u64)
                .ok_or_else(|| "invalid_params: expected_revision 必须是非负整数".to_string())?;
            let messages = object
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| "invalid_params: messages 必须是数组".to_string())?;
            let reason = match object.get("reason") {
                None => None,
                Some(value) => {
                    let text = value
                        .as_str()
                        .ok_or_else(|| "invalid_params: reason 必须是字符串".to_string())?;
                    if text.chars().count() > 200 {
                        return Err("invalid_params: reason 最长 200 字".to_string());
                    }
                    Some(text.to_string())
                }
            };
            let store = state.ui_workspace();
            store
                .commit(expected_revision, messages, "model", reason)
                .await
                .map(|value| value.to_string())
                .map_err(|error| {
                    format!(
                        "{error}（可修复提示：请调用 ui_get 读取最新 revision 与摘要，修正后重新提交）"
                    )
                })
        }
        other => Err(format!("unknown_ui_tool: 未知界面工具 {other}")),
    }
}

#[cfg(test)]
pub(crate) fn test_host_state(label: &str) -> (PathBuf, Arc<HostState>) {
    let dir = std::env::temp_dir().join(format!(
        "iris-ui-test-{}-{label}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = boxes::config::Config {
        local_root: Some(dir.join("local")),
        ..Default::default()
    };
    let boxes_service = Arc::new(boxes::service::Service::new(config).unwrap());
    let state = HostState::new(
        dir.clone(),
        "http://127.0.0.1:9".to_string(),
        crate::state::Tokens {
            infer: "infer-token".to_string(),
            host: "host-token".to_string(),
            skill: "skill-token".to_string(),
            khala_read: "kr".to_string(),
            khala_write: "kw".to_string(),
            boxes: "boxes-token".to_string(),
        },
        boxes_service,
    );
    (dir, state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{A2uiStyle, UiMode};

    const TEST_SCHEMA: &str = r#"{
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "required": ["version"],
        "properties": {"version": {"const": "1.0"}}
    }"#;

    fn open_test_store(label: &str) -> (PathBuf, WorkspaceStore) {
        let dir = std::env::temp_dir().join(format!(
            "iris-ws-store-{}-{label}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorkspaceStore::with_schema(dir.clone(), TEST_SCHEMA).unwrap();
        (dir, store)
    }

    fn update_components_msg(components: Value) -> Value {
        json!({"version": "1.0", "updateComponents": {"surfaceId": "main", "components": components}})
    }

    fn update_data_msg(path: &str, value: Value) -> Value {
        json!({"version": "1.0", "updateDataModel": {"surfaceId": "main", "path": path, "value": value}})
    }

    fn add_text_batch() -> Vec<Value> {
        vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["conversation", "note"]},
            {"id": "note", "component": "Text", "text": "你好界面"}
        ]))]
    }

    #[test]
    fn 默认快照合法且首条为完整快照() {
        let (dir, store) = open_test_store("default");
        let doc = store.document();
        assert_eq!(doc["schema_version"], 2);
        assert_eq!(doc["surface_id"], "main");
        assert_eq!(doc["revision"], 0);
        let messages = doc["messages"].as_array().unwrap();
        let create = &messages[0]["createSurface"];
        assert_eq!(create["surfaceId"], "main");
        assert_eq!(create["catalogId"], CATALOG_ID);
        assert!(create.get("theme").is_none());
        assert_eq!(create["dataModel"], json!({}));
        assert_eq!(create["components"].as_array().unwrap().len(), 5);
        assert!(!dir.join(WORKSPACE_FILENAME).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 旧版只含对话流的画布自动迁移为新默认骨架并落盘() {
        let (dir, store) = open_test_store("migrate-src");
        let persisted = PersistedWorkspace {
            schema_version: 1,
            surface_id: SURFACE_ID.to_string(),
            revision: 7,
            messages: vec![snapshot_create_message(
                &BTreeMap::from([
                    (
                        "root".to_string(),
                        json!({"id": "root", "component": "Column", "children": ["c"]}),
                    ),
                    (
                        "c".to_string(),
                        json!({"id": "c", "component": "ConversationView"}),
                    ),
                ]),
                &json!({}),
            )],
            last_error: None,
        };
        std::fs::write(
            dir.join(WORKSPACE_FILENAME),
            serde_json::to_vec(&persisted).unwrap(),
        )
        .unwrap();
        drop(store);

        let reopened = WorkspaceStore::with_schema(dir.clone(), TEST_SCHEMA).unwrap();
        let doc = reopened.document();
        assert_eq!(doc["schema_version"], 2);
        assert_eq!(doc["revision"], 7);
        let raw: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(WORKSPACE_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["schema_version"], 2);
        let summary = reopened.summary(true);
        let types: Vec<&str> = summary
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["component"].as_str())
            .collect();
        for want in ["SidebarView", "MessageStreamView", "ComposerView"] {
            assert!(types.contains(&want), "迁移后缺少 {want}: {types:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 新画板组件参数与输入框必需校验() {
        let (dir, store) = open_test_store("new-shell-invariants");
        // 缺 ComposerView：即便保留了 conversation Column 里的 stream，也把 composer 删掉后替换 children。
        let no_composer = vec![update_components_msg(json!([
            {"id": "stream", "component": "MessageStreamView"},
            {"id": "conversation", "component": "Column", "children": ["stream"]}
        ]))];
        assert_eq!(
            store.commit(0, &no_composer, "model", None).await.unwrap_err().code,
            "workspace_invariant_violation"
        );

        for bad_node in [
            json!({"id": "composer", "component": "ComposerView", "conversation_id": "x"}),
            json!({"id": "sidebar", "component": "SidebarView", "width": 40}),
            json!({"id": "stream", "component": "MessageStreamView", "layout": "neon"}),
            json!({"id": "stream", "component": "MessageStreamView", "showTools": "yes"}),
        ] {
            let batch = vec![update_components_msg(json!([bad_node]))];
            assert_eq!(
                store.commit(0, &batch, "model", None).await.unwrap_err().code,
                "workspace_invariant_violation"
            );
        }

        let good = vec![update_components_msg(json!([
            {
                "id": "stream", "component": "MessageStreamView",
                "layout": "compact", "showTools": false, "compactTools": true, "headerText": "任务流"
            },
            {"id": "composer", "component": "ComposerView", "placeholder": "输入任务…"},
            {"id": "sidebar", "component": "SidebarView", "width": 300}
        ]))];
        store.commit(0, &good, "model", None).await.unwrap();
        assert_eq!(store.revision(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 提交落盘权限与重启恢复及撤销() {
        let (dir, store) = open_test_store("persist");
        assert!(
            store
                .commit(99, &add_text_batch(), "model", None)
                .await
                .is_err()
        );

        let result = store
            .commit(0, &add_text_batch(), "model", None)
            .await
            .unwrap();
        assert_eq!(result, json!({"ok": true, "revision": 1, "applied": 1}));
        let path = dir.join(WORKSPACE_FILENAME);
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        }

        let reopened = WorkspaceStore::with_schema(dir.clone(), TEST_SCHEMA).unwrap();
        assert_eq!(reopened.revision(), 1);
        assert_eq!(reopened.document()["revision"], 1);
        // 撤销栈按契约只驻内存：重启后不恢复。
        assert_eq!(reopened.undo().await.unwrap_err().code, "nothing_to_undo");

        reopened
            .commit(
                1,
                &[update_data_msg("/note_count", json!(7))],
                "model",
                None,
            )
            .await
            .unwrap();
        assert_eq!(reopened.lock().data_model["note_count"], 7);
        // undo：revision 加 1 不回退，数据回到上一快照。
        let undone = reopened.undo().await.unwrap();
        assert_eq!(undone["revision"], 3);
        assert!(reopened.lock().data_model.get("note_count").is_none());
        assert_eq!(reopened.undo().await.unwrap_err().code, "nothing_to_undo");

        for i in 0..60 {
            reopened
                .commit(
                    3 + i,
                    &[update_data_msg("/counter", json!(i))],
                    "model",
                    None,
                )
                .await
                .unwrap();
        }
        assert_eq!(reopened.lock().undo_stack.len(), 50);

        let reset = reopened.reset().await.unwrap();
        assert_eq!(reset["revision"], 64);
        assert_eq!(reopened.undo().await.unwrap_err().code, "nothing_to_undo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 信封非法字段与主题与删除主区拒绝() {
        let (dir, store) = open_test_store("envelope");
        let bad_cases = vec![
            json!({"version": "0.9", "updateDataModel": {"surfaceId": "main", "value": 1}}),
            json!({"version": "1.0", "updateDataModel": {"surfaceId": "other", "value": 1}}),
            json!({"version": "1.0", "updateDataModel": {"value": 1}}),
            json!({"version": "1.0", "callRendererFunction": {"surfaceId": "main"}}),
            json!({
                "version": "1.0",
                "updateDataModel": {"surfaceId": "main", "value": 1},
                "createSurface": {"surfaceId": "main"}
            }),
            json!({"version": "1.0", "createSurface": {"surfaceId": "main", "theme": {"color": "red"}}}),
            json!({"version": "1.0", "createSurface": {"surfaceId": "main", "catalogId": "https://evil/catalog.json"}}),
        ];
        for message in bad_cases {
            let err = store
                .commit(0, &[message], "model", None)
                .await
                .unwrap_err();
            assert_eq!(err.code, "catalog_validation_failed", "{}", err.message);
            assert_eq!(store.revision(), 0);
        }

        let del_err = store
            .commit(
                0,
                &[json!({"version": "1.0", "deleteSurface": {"surfaceId": "main"}})],
                "model",
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(del_err.code, "workspace_invariant_violation");
        assert!(del_err.message.contains("main"));
        assert!(del_err.message.contains("不可删除"));
        assert_eq!(store.revision(), 0);
        assert!(store.last_error().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 宿主图与样式动作不变量全部拦截且失败不改状态() {
        let (dir, store) = open_test_store("invariants");
        let missing_cv = vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["t"]},
            {"id": "t", "component": "Text", "text": "x"}
        ]))];
        assert_eq!(
            store
                .commit(0, &missing_cv, "model", None)
                .await
                .unwrap_err()
                .code,
            "workspace_invariant_violation"
        );

        let cycle = vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["a"]},
            {"id": "a", "component": "Row", "children": ["root"]},
            {"id": "cv", "component": "ConversationView"}
        ]))];
        assert_eq!(
            store
                .commit(0, &cycle, "model", None)
                .await
                .unwrap_err()
                .code,
            "workspace_invariant_violation"
        );

        let dangling = vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["conversation", "ghost"]}
        ]))];
        assert_eq!(
            store
                .commit(0, &dangling, "model", None)
                .await
                .unwrap_err()
                .code,
            "workspace_invariant_violation"
        );

        for node in [
            json!({"id": "t", "component": "Text", "text": "hi", "className": "text-red-500"}),
            json!({"id": "t", "component": "Text", "text": "hi", "style": "color:red"}),
            json!({"id": "t", "component": "Text", "text": "hi", "color": "#f00"}),
            json!({"id": "t", "component": "Image", "src": "https://evil/x.png"}),
            json!({"id": "t", "component": "MapView"}),
            json!({"id": "t", "component": "ConversationView", "conversation_id": "other"}),
        ] {
            let batch = vec![update_components_msg(json!([
                {"id": "root", "component": "Column", "children": ["conversation", "t"]},
                node
            ]))];
            assert_eq!(
                store
                    .commit(0, &batch, "model", None)
                    .await
                    .unwrap_err()
                    .code,
                "workspace_invariant_violation"
            );
        }

        for action in [
            json!({"functionCall": {"@call": "openUrl", "args": {"url": "https://x"}}}),
            json!({"event": {"name": "openUrl", "context": {}}}),
        ] {
            let batch = vec![update_components_msg(json!([
                {"id": "root", "component": "Column", "children": ["conversation", "b"]},
                {"id": "b", "component": "Button", "action": action}
            ]))];
            assert_eq!(
                store
                    .commit(0, &batch, "model", None)
                    .await
                    .unwrap_err()
                    .code,
                "workspace_invariant_violation"
            );
        }

        let bad_fn = vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["conversation", "t"]},
            {"id": "t", "component": "Text", "text": {"@call": "openUrl", "args": {"url": "https://x"}}}
        ]))];
        assert_eq!(
            store
                .commit(0, &bad_fn, "model", None)
                .await
                .unwrap_err()
                .code,
            "workspace_invariant_violation"
        );

        let mut deep_comps = vec![
            json!({"id": "root", "component": "Column", "children": ["c1", "conversation"]}),
            json!({"id": "conversation", "component": "ConversationView"}),
        ];
        for i in 1..=16 {
            let next = if i == 16 {
                "leaf".to_string()
            } else {
                format!("c{}", i + 1)
            };
            deep_comps
                .push(json!({"id": format!("c{i}"), "component": "Column", "children": [next]}));
        }
        deep_comps.push(json!({"id": "leaf", "component": "Text", "text": "deep"}));
        assert_eq!(
            store
                .commit(
                    0,
                    &[update_components_msg(json!(deep_comps))],
                    "model",
                    None
                )
                .await
                .unwrap_err()
                .code,
            "workspace_limit_exceeded"
        );

        // 可达组件超过 1000
        let mut wide = vec![
            json!({"id": "root", "component": "List", "children": []}),
            json!({"id": "conversation", "component": "ConversationView"}),
        ];
        let mut ids = vec!["conversation".to_string()];
        for i in 0..1001 {
            let id = format!("n{i}");
            ids.push(id.clone());
            wide.push(json!({"id": id, "component": "Divider"}));
        }
        wide[0] = json!({"id": "root", "component": "List", "children": ids});
        assert_eq!(
            store
                .commit(0, &[update_components_msg(json!(wide))], "model", None)
                .await
                .unwrap_err()
                .code,
            "workspace_limit_exceeded"
        );

        let good = vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["conversation", "b"]},
            {"id": "b", "component": "Button", "action": {"event": {"name": "send_message", "userMessage": "你好"}}}
        ]))];
        store.commit(0, &good, "model", None).await.unwrap();
        assert_eq!(store.revision(), 1);

        let strict = WorkspaceStore::with_schema(
            dir.join("strict"),
            r#"{"type":"object","required":["never_field"]}"#,
        )
        .unwrap();
        let err = strict.commit(0, &good, "model", None).await.unwrap_err();
        assert_eq!(err.code, "catalog_validation_failed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 数据模型指针写入与上限检查() {
        let (dir, store) = open_test_store("pointer");
        store
            .commit(
                0,
                &[
                    update_data_msg("/user/name", json!("小明")),
                    update_data_msg("/a~1b/~0key", json!([1, 2])),
                    update_data_msg("/arr/2/name", json!("深层")),
                ],
                "user",
                None,
            )
            .await
            .unwrap();
        {
            let inner = store.lock();
            assert_eq!(inner.data_model["user"]["name"], "小明");
            assert_eq!(inner.data_model["a/b"]["~key"][1], 2);
            assert_eq!(inner.data_model["arr"][2]["name"], "深层");
        }
        store
            .commit(
                1,
                &[update_data_msg("/user/name", Value::Null)],
                "user",
                None,
            )
            .await
            .unwrap();
        assert!(store.lock().data_model["user"].get("name").is_none());
        let err = store
            .commit(
                2,
                &[update_data_msg("/__proto__/x", json!(1))],
                "user",
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "workspace_invariant_violation");
        let huge = "x".repeat(129 * 1024);
        let err = store
            .commit(2, &[update_data_msg("/big", json!(huge))], "user", None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "workspace_limit_exceeded");
        assert_eq!(store.revision(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 界面摘要不含完整数据且含绑定路径() {
        let (dir, store) = open_test_store("summary");
        {
            let mut inner = store.lock();
            inner.components.insert(
                "root".to_string(),
                json!({"id": "root", "component": "Column", "children": ["conversation", "field"]}),
            );
            inner.components.insert(
                "field".to_string(),
                json!({"id": "field", "component": "TextField", "label": "姓名", "value": {"@path": "/user/secret"}}),
            );
            inner.data_model = json!({"user": {"secret": "TOP_SECRET_DATA_VALUE"}});
        }
        let summary = store.summary(true).to_string();
        assert!(!summary.contains("TOP_SECRET_DATA_VALUE"));
        assert!(summary.contains("/user/secret"));
        assert_eq!(store.summary(false), json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 空_combinator_规范化等价语义() {
        let mut v = json!({"oneOf": []});
        normalize_empty_combinators(&mut v);
        assert_eq!(v, Value::Bool(false));
        let mut a = json!({"anyOf": []});
        normalize_empty_combinators(&mut a);
        assert_eq!(a, Value::Bool(false));
        let mut all = json!({"allOf": [], "type": "object"});
        normalize_empty_combinators(&mut all);
        assert_eq!(all, json!({"type": "object"}));
    }

    #[tokio::test]
    async fn 生产导出_schema_可离线编译且基本提交兼容() {
        assert!(
            production_validator().is_ok(),
            "生产 a2ui-catalog.schema.json 必须可离线编译: {:?}",
            production_validator().err()
        );
        let dir = std::env::temp_dir().join(format!(
            "iris-ws-prod-schema-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorkspaceStore::open(dir.clone());
        assert_eq!(store.revision(), 0);
        let ok = store
            .commit(
                0,
                &[update_data_msg("/_host/splits/test", json!([50, 50]))],
                "user",
                None,
            )
            .await;
        assert!(ok.is_ok(), "默认快照下合法 dataModel 更新应通过: {ok:?}");
        let bad = vec![update_components_msg(json!([
            {"id": "root", "component": "Column", "children": ["conversation", "x"]},
            {"id": "x", "component": "Text", "text": "hi", "className": "text-red-500"}
        ]))];
        assert!(store.commit(1, &bad, "user", None).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prompt_注入与_ui_工具按模式和作用域门控() {
        let (dir, state) = test_host_state("prompt-gate");
        assert!(prompt_instructions(state.as_ref(), true).is_none());
        {
            let mut cfg = state.config_snapshot();
            cfg.ui.mode = UiMode::A2uiResponsive;
            cfg.ui.a2ui_style = A2uiStyle::M3e;
            state.save_config(cfg).unwrap();
        }
        let prompt = prompt_instructions(state.as_ref(), true).expect("A2UI 模式本机注入");
        assert!(!prompt.trim().is_empty());
        assert!(prompt_instructions(state.as_ref(), false).is_none());

        let local_scope = state.ensure_local_scope("cv_ui_gate");
        let peer_scope = state.ensure_peer_scope(
            "cv_peer_gate",
            "peer1",
            "ctx_peer_gate",
            crate::scope::PeerScopePolicy::default(),
        );
        assert!(
            call_ui(&state, &peer_scope, "ui_get", &json!({}))
                .await
                .is_err()
        );

        let got: Value = serde_json::from_str(
            &call_ui(&state, &local_scope, "ui_get", &json!({}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(got["mode"], "a2ui_responsive");
        assert_eq!(got["a2ui_style"], "m3e");
        assert_eq!(got["surface_id"], "main");

        let out = call_ui(
            &state,
            &local_scope,
            "ui_update",
            &json!({"expected_revision": got["revision"], "messages": add_text_batch()}),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["applied"], 1);

        let mut cfg = state.config_snapshot();
        cfg.ui.mode = UiMode::PresetCompact;
        state.save_config(cfg).unwrap();
        assert!(prompt_instructions(state.as_ref(), true).is_none());
        assert!(
            call_ui(
                &state,
                &local_scope,
                "ui_update",
                &json!({"expected_revision": value["revision"], "messages": add_text_batch()})
            )
            .await
            .is_err()
        );
        assert!(
            call_ui(&state, &local_scope, "ui_get", &json!({}))
                .await
                .is_ok()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
