#![cfg(unix)]
//! 技能库集成测试：多根扫描、工具面、写入流程、MCP 传输。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use base64::Engine as _;
use rmcp::ClientHandler;
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    ErrorCode, ErrorData, GetSkillRequestParams, Implementation, PaginatedRequestParams,
    ReadResourceDirectoryRequestParams, ReadResourceRequestParams, ResourceContents,
    SkillResources,
};
use rmcp::service::{NotificationContext, RunningService, ServiceError, ServiceExt};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use skill::Library;
use skill::config::{Config, Root};
use skill::daemon::SkillHandler;
use skill::library::WriteSkillArgs;
use skill::model::{SkillRecord, ToolError};
use skill::tools::ToolSurface;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from("/tmp").join(format!(
            "the-iris-skill-it-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root(alias: &str, path: impl Into<PathBuf>, writable: bool, include_hidden: bool) -> Root {
    Root {
        alias: alias.to_string(),
        path: path.into(),
        writable,
        include_hidden,
    }
}

fn config(roots: Vec<Root>, page_size: usize) -> Config {
    Config {
        socket: PathBuf::from("/tmp/the-iris-skill-unused.sock"),
        socket_dir: String::new(),
        db: PathBuf::from("/tmp/the-iris-skill-unused.db"),
        include_nested: false,
        cache_ttl_ms: 5_000,
        page_size,
        read_only: false,
        dangerous: false,
        roots,
    }
}

fn write_skill(root: &Path, rel: &str, content: &str) {
    let dir = root.join(rel);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), content).unwrap();
}

fn simple_skill_md(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}")
}

fn write_simple_skill(root: &Path, rel: &str, name: &str, description: &str) {
    write_skill(
        root,
        rel,
        &simple_skill_md(name, description, &format!("# {name}\n")),
    );
}

async fn make_library(config: Config) -> Library {
    let lib = Library::open_in_memory(config).await.unwrap();
    lib.scan_all().await.unwrap();
    lib
}

fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.clone())
        .unwrap_or_default()
}

async fn call_tool_result(lib: &Library, tool: &str, args: Value) -> CallToolResult {
    let (client, server) = connect_mcp(Arc::new(lib.clone())).await;
    let arguments = args.as_object().cloned().unwrap_or_default();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments))
        .await
        .expect("工具调用不应抛协议错误");
    client.cancel().await.unwrap();
    server.abort();
    result
}

async fn call_value(lib: &Library, tool: &str, args: Value) -> Value {
    let result = call_tool_result(lib, tool, args).await;
    if result.is_error == Some(true) {
        panic!("工具 {tool} 失败：{}", result_text(&result));
    }
    serde_json::from_str(&result_text(&result)).unwrap()
}

async fn call_error(lib: &Library, tool: &str, args: Value) -> ToolError {
    let result = call_tool_result(lib, tool, args).await;
    if result.is_error != Some(true) {
        panic!("工具 {tool} 应失败却成功：{}", result_text(&result));
    }
    let value: Value = serde_json::from_str(&result_text(&result)).unwrap();
    serde_json::from_value(value["error"].clone()).unwrap()
}

async fn connect_mcp(lib: Arc<Library>) -> (RunningService<RoleClient, ClientConfig>, ServerGuard) {
    connect_mcp_handler(SkillHandler::new(lib)).await
}

/// 跑在独立临时 UDS 上的 skill 服务；结束时清理任务与套接字目录。
struct ServerGuard {
    _dir: TempDir,
    task: tokio::task::JoinHandle<()>,
}

impl ServerGuard {
    fn abort(&self) {
        self.task.abort();
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn connect_mcp_handler(
    handler: SkillHandler,
) -> (RunningService<RoleClient, ClientConfig>, ServerGuard) {
    let client_handler = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    connect_handler(handler, client_handler).await
}

async fn connect_handler<C>(
    handler: SkillHandler,
    client_handler: C,
) -> (RunningService<RoleClient, C>, ServerGuard)
where
    C: ClientHandler,
{
    let dir = TempDir::new("mcp-uds");
    let socket = dir.0.join("skill.sock");
    let listener = skill::daemon::bind_unix_with(
        &socket,
        skill::daemon::SocketOptions {
            mode: 0o660,
            group: None,
        },
    )
    .await
    .expect("绑定套接字失败");
    let task = tokio::spawn(async move {
        let _ = skill::daemon::serve_unix(listener, handler).await;
    });
    let http = reqwest::Client::builder()
        .unix_socket(socket.as_path())
        .build()
        .expect("构造 UDS HTTP 客户端失败");
    let transport = StreamableHttpClientTransport::with_client(
        http,
        StreamableHttpClientTransportConfig::with_uri(format!(
            "http://localhost{}",
            skill::daemon::MCP_PATH
        )),
    );
    let client = client_handler
        .serve(transport)
        .await
        .expect("客户端握手失败");
    (client, ServerGuard { _dir: dir, task })
}

fn tool_result_value(result: &rmcp::model::CallToolResult) -> Value {
    let text = result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .expect("缺少文本结果")
        .text
        .as_str();
    serde_json::from_str(text).unwrap_or_else(|error| panic!("结果不是 JSON：{error}: {text}"))
}

fn text_contents(result: &rmcp::model::ReadResourceResult) -> String {
    match &result.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => text.clone(),
        other => panic!("期望文本资源，实得 {other:?}"),
    }
}

fn blob_contents(result: &rmcp::model::ReadResourceResult) -> Vec<u8> {
    match &result.contents[0] {
        ResourceContents::BlobResourceContents { blob, .. } => {
            base64::engine::general_purpose::STANDARD
                .decode(blob)
                .unwrap()
        }
        other => panic!("期望二进制资源，实得 {other:?}"),
    }
}

#[tokio::test]
async fn 多根聚合_来源可见_嵌套默认隐藏_去重与诊断() {
    let tmp = TempDir::new("multi");
    let agents = tmp.0.join("agents");
    let pi = tmp.0.join("pi");
    let codex = tmp.0.join("codex");
    write_simple_skill(&agents, "alpha", "alpha", "可写根的技能");
    write_simple_skill(&agents, "parent", "parent", "父技能");
    write_simple_skill(&agents, "parent/child", "child", "嵌套子技能");
    write_simple_skill(&pi, "pi-only", "pi-only", "pi 独有");
    std::os::unix::fs::symlink(agents.join("alpha"), pi.join("alpha")).unwrap();
    std::os::unix::fs::symlink(pi.join("missing"), pi.join("broken")).unwrap();
    write_simple_skill(&codex, ".system/sys-skill", "sys-skill", "codex 内置");

    let cfg = config(
        vec![
            root("agents", &agents, true, false),
            root("pi", &pi, false, false),
            root("codex", &codex, false, true),
            root("missing", tmp.0.join("nope"), false, false),
        ],
        50,
    );
    let lib = make_library(cfg).await;

    let listed = call_value(&lib, "skills_list", json!({})).await;
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"alpha"));
    assert!(names.contains(&"parent"));
    assert!(names.contains(&"pi-only"));
    assert!(names.contains(&"sys-skill"));
    assert!(!names.contains(&"child"), "默认不列嵌套子技能：{names:?}");

    let skills = listed["skills"].as_array().unwrap();
    let alpha: Vec<&Value> = skills
        .iter()
        .filter(|item| item["name"] == "alpha")
        .collect();
    assert_eq!(alpha.len(), 1, "同一真实目录的 symlink 被去重");
    assert_eq!(alpha[0]["source"], "agents");
    assert_eq!(alpha[0]["uri"], "skill://agents/alpha/SKILL.md");

    let nested = call_value(&lib, "skills_list", json!({"nested": true})).await;
    let child = nested["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "child")
        .expect("nested=true 应列出子技能");
    assert_eq!(child["nested"], true);
    assert_eq!(child["source"], "agents");

    let by_query = call_value(&lib, "skills_list", json!({"query": "PI-ONLY"})).await;
    assert_eq!(by_query["count"], 1);
    assert_eq!(by_query["skills"][0]["name"], "pi-only");

    let by_source = call_value(&lib, "skills_list", json!({"source": "codex"})).await;
    assert_eq!(by_source["count"], 1);
    assert_eq!(by_source["skills"][0]["source"], "codex");

    // 全局诊断包含缺失根、断链与去重记录。
    let report = call_value(&lib, "skill_validate", json!({})).await;
    let codes: Vec<&str> = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"root_missing"), "{codes:?}");
    assert!(codes.contains(&"dangling_symlink"), "{codes:?}");
    assert!(codes.contains(&"duplicate_skill"), "{codes:?}");
    assert_eq!(report["ok"], false);

    // 嵌套子技能仍可按 uri/name 直接加载。
    let loaded = call_value(&lib, "skill_load", json!({"name": "child"})).await;
    assert_eq!(loaded["uri"], "skill://agents/parent/child/SKILL.md");
    assert_eq!(loaded["nested"], true);
    assert_eq!(loaded["body"], "# child\n");
    assert_eq!(loaded["source"], "agents");
}

#[tokio::test]
async fn 宽松_frontmatter_扩展字段_禁用技能与坏文件() {
    let tmp = TempDir::new("loose");
    let agents = tmp.0.join("agents");
    let long = "x".repeat(1100);
    write_skill(
        &agents,
        "loose",
        &format!(
            "---\n# 保留注释\nname: loose\ndescription: {long}\nallowed-tools:\n  - Read\n  - Write\ncompatibility:\n  - linux\nmetadata:\n  version: 4.8.1\n  triggers: [a, b]\ncustom-extra: keep\n---\n# Loose\n\n正文。\n"
        ),
    );
    write_skill(
        &agents,
        "hidden",
        &simple_skill_md("hidden", "隐藏技能", "# Hidden\n").replace(
            "description: 隐藏技能\n",
            "description: 隐藏技能\ndisable-model-invocation: true\n",
        ),
    );
    write_skill(
        &agents,
        "broken",
        "---\nname: [oops\ndescription: x\n---\n坏文件正文\n",
    );
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;

    let listed = call_value(&lib, "skills_list", json!({})).await;
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"loose"));
    assert!(names.contains(&"broken"));
    assert!(
        !names.contains(&"hidden"),
        "disable-model-invocation 应隐藏"
    );

    let loaded = call_value(&lib, "skill_load", json!({"name": "loose"})).await;
    assert_eq!(
        loaded["description"].as_str().unwrap().chars().count(),
        1100
    );
    assert_eq!(loaded["frontmatter"]["custom-extra"], "keep");
    assert_eq!(
        loaded["frontmatter"]["allowed-tools"],
        json!(["Read", "Write"])
    );
    assert_eq!(loaded["frontmatter"]["metadata"]["version"], "4.8.1");
    assert_eq!(loaded["body"], "# Loose\n\n正文。\n");
    let codes: Vec<&str> = loaded["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"description_too_long"), "{codes:?}");
    assert!(codes.contains(&"allowed_tools_not_string"), "{codes:?}");
    assert!(codes.contains(&"compatibility_not_string"), "{codes:?}");
    assert!(codes.contains(&"metadata_non_string_values"), "{codes:?}");

    // 坏 frontmatter 只给诊断，仍可按目录名加载正文。
    let broken = call_value(&lib, "skill_load", json!({"name": "broken"})).await;
    assert_eq!(broken["name"], "broken");
    assert_eq!(broken["description"], "");
    assert_eq!(broken["body"], "坏文件正文\n");
    let broken_codes: Vec<&str> = broken["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["code"].as_str().unwrap())
        .collect();
    assert!(
        broken_codes.contains(&"invalid_frontmatter"),
        "{broken_codes:?}"
    );
    assert!(broken_codes.contains(&"missing_name"), "{broken_codes:?}");
    assert!(
        broken_codes.contains(&"missing_description"),
        "{broken_codes:?}"
    );

    let validation = call_value(&lib, "skill_validate", json!({"name": "broken"})).await;
    assert_eq!(validation["ok"], false);
    let validation = call_value(&lib, "skill_validate", json!({"name": "loose"})).await;
    assert_eq!(validation["ok"], false);

    let global = call_value(&lib, "skill_validate", json!({})).await;
    assert_eq!(global["skill_count"], 3);
    let with_diags = global["skills_with_diagnostics"].as_array().unwrap();
    assert!(with_diags.iter().any(|item| item["name"] == "loose"));
    assert!(with_diags.iter().any(|item| item["name"] == "broken"));
    assert!(!with_diags.iter().any(|item| item["name"] == "hidden"));
}

#[tokio::test]
async fn 重名技能按名加载返回候选_按_uri_可读() {
    let tmp = TempDir::new("dupname");
    let agents = tmp.0.join("agents");
    let claude = tmp.0.join("claude");
    write_simple_skill(&agents, "dup", "dup", "来自 agents");
    write_simple_skill(&claude, "dup", "dup", "来自 claude");
    let lib = make_library(config(
        vec![
            root("agents", &agents, true, false),
            root("claude", &claude, false, false),
        ],
        50,
    ))
    .await;

    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert_eq!(listed["count"], 2);
    let sources: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["source"].as_str().unwrap())
        .collect();
    assert_eq!(sources, ["agents", "claude"]);

    let error = call_error(&lib, "skill_load", json!({"name": "dup"})).await;
    assert_eq!(error.code, "ambiguous_name");
    let candidates = error.details.as_ref().unwrap()["candidates"]
        .as_array()
        .unwrap();
    assert_eq!(candidates.len(), 2);

    let loaded = call_value(
        &lib,
        "skill_load",
        json!({"uri": "skill://claude/dup/SKILL.md"}),
    )
    .await;
    assert_eq!(loaded["description"], "来自 claude");
    assert_eq!(loaded["source"], "claude");

    let report = call_value(&lib, "skill_validate", json!({})).await;
    let codes: Vec<&str> = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"duplicate_name"), "{codes:?}");
}

#[tokio::test]
async fn skill_read_文本_二进制_与路径安全() {
    let tmp = TempDir::new("read");
    let agents = tmp.0.join("agents");
    let skill_dir = agents.join("reader");
    write_skill(
        &agents,
        "reader",
        "---\nname: reader\ndescription: r\n---\nbody\n",
    );
    fs::create_dir_all(skill_dir.join("references")).unwrap();
    fs::create_dir_all(skill_dir.join("bin")).unwrap();
    fs::write(skill_dir.join("references/a.md"), "hello 世界").unwrap();
    let binary = vec![0u8, 1, 2, 255, 10];
    fs::write(skill_dir.join("bin/data.bin"), &binary).unwrap();
    fs::write(skill_dir.join("big.bin"), vec![b'a'; 200]).unwrap();
    let secret = tmp.0.join("secret.txt");
    fs::write(&secret, "secret").unwrap();
    std::os::unix::fs::symlink(&secret, skill_dir.join("leak.txt")).unwrap();

    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;
    let uri = "skill://agents/reader/SKILL.md";

    let text = call_value(
        &lib,
        "skill_read",
        json!({"uri": uri, "path": "references/a.md"}),
    )
    .await;
    assert_eq!(text["encoding"], "utf8");
    assert_eq!(text["content"], "hello 世界");
    assert!(text["digest"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(text["mime_type"], "text/markdown");

    let blob = call_value(
        &lib,
        "skill_read",
        json!({"uri": uri, "path": "bin/data.bin"}),
    )
    .await;
    assert_eq!(blob["encoding"], "base64");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(blob["content"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, binary);

    for bad in [
        "../secret.txt",
        "/etc/passwd",
        "references/../../x",
        "a//b",
        "",
    ] {
        let error = call_error(&lib, "skill_read", json!({"uri": uri, "path": bad})).await;
        assert_eq!(error.code, "invalid_path", "{bad:?}");
    }
    let escape = call_error(&lib, "skill_read", json!({"uri": uri, "path": "leak.txt"})).await;
    assert_eq!(escape.code, "path_escape");
    // 没有大小上限：200 字节的文件完整读出。
    let full = call_value(&lib, "skill_read", json!({"uri": uri, "path": "big.bin"})).await;
    assert_eq!(full["size"], 200);
    let missing = call_error(&lib, "skill_read", json!({"uri": uri, "path": "nope.md"})).await;
    assert_eq!(missing.code, "not_found");

    let loaded = call_value(&lib, "skill_load", json!({"uri": uri})).await;
    let files: Vec<&str> = loaded["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert!(files.contains(&"references/a.md"));
    assert!(files.contains(&"bin/data.bin"));
    assert!(!files.contains(&"leak.txt"), "symlink 逃逸不进入清单");
    assert!(!files.contains(&"SKILL.md"), "files 只列支持文件");
}

#[tokio::test]
async fn 写入流程_create_write_patch_file_delete() {
    let tmp = TempDir::new("write");
    let agents = tmp.0.join("agents");
    let claude = tmp.0.join("claude");
    write_simple_skill(&claude, "readonly", "readonly", "只读技能");
    // agents 目录尚不存在，skill_create 应自动创建可写根。
    let lib = make_library(config(
        vec![
            root("agents", &agents, true, false),
            root("claude", &claude, false, false),
        ],
        50,
    ))
    .await;

    let created = call_value(
        &lib,
        "skill_create",
        json!({
            "name": "created",
            "description": "新建技能",
            "body": "# Created\n",
            "license": "MIT",
            "frontmatter": {"allowed-tools": ["Read"]}
        }),
    )
    .await;
    assert_eq!(created["created"], true);
    assert_eq!(created["uri"], "skill://agents/created/SKILL.md");
    assert_eq!(created["source"], "agents");
    let skill_dir = agents.join("created");
    let disk = fs::read(skill_dir.join("SKILL.md")).unwrap();
    assert_eq!(created["digest"], rmcp::model::sha256_digest(&disk));
    let disk_text = String::from_utf8(disk).unwrap();
    assert!(disk_text.contains("name: created"));
    assert!(disk_text.contains("description: 新建技能"));
    assert!(disk_text.contains("license: MIT"));
    assert!(disk_text.contains("allowed-tools:"));

    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert!(
        listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "created")
    );

    // 重复创建、非法名、只读根与未知根。
    let dup = call_error(
        &lib,
        "skill_create",
        json!({"name": "created", "description": "x"}),
    )
    .await;
    assert_eq!(dup.code, "already_exists");
    let bad_name = call_error(
        &lib,
        "skill_create",
        json!({"name": "Bad_Name", "description": "x"}),
    )
    .await;
    assert_eq!(bad_name.code, "invalid_name");
    let ro = call_error(
        &lib,
        "skill_create",
        json!({"name": "x-skill", "description": "x", "source": "claude"}),
    )
    .await;
    assert_eq!(ro.code, "read_only_root");
    let unknown = call_error(
        &lib,
        "skill_create",
        json!({"name": "x-skill", "description": "x", "source": "nope"}),
    )
    .await;
    assert_eq!(unknown.code, "unknown_root");

    // skill_write：只改正文，保留 frontmatter 原始文本。
    let loaded = call_value(&lib, "skill_load", json!({"name": "created"})).await;
    let d1 = loaded["digest"].as_str().unwrap().to_string();
    let updated = call_value(
        &lib,
        "skill_write",
        json!({"uri": created["uri"], "body": "# Updated\n", "expected_digest": d1}),
    )
    .await;
    assert_eq!(updated["updated"], true);
    let d2 = updated["digest"].as_str().unwrap().to_string();
    assert_ne!(d1, d2);
    let text_after = fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
    assert!(text_after.ends_with("---\n# Updated\n"), "{text_after:?}");
    assert!(text_after.contains("name: created"));
    assert!(text_after.contains("license: MIT"));
    assert_eq!(d2, rmcp::model::sha256_digest(text_after.as_bytes()));
    let loaded = call_value(&lib, "skill_load", json!({"name": "created"})).await;
    assert_eq!(loaded["body"], "# Updated\n");

    // 旧摘要被拒绝。
    let stale = call_error(
        &lib,
        "skill_write",
        json!({"uri": created["uri"], "body": "x", "expected_digest": d1}),
    )
    .await;
    assert_eq!(stale.code, "digest_mismatch");
    assert_eq!(stale.details.as_ref().unwrap()["actual"], d2);

    // frontmatter_patch：改、增、删，同时保留未触及的行。
    let patch = call_value(
        &lib,
        "skill_write",
        json!({
            "uri": created["uri"],
            "frontmatter_patch": {"version": 2, "license": null, "description": "更新后的描述"},
            "expected_digest": d2
        }),
    )
    .await;
    let d3 = patch["digest"].as_str().unwrap().to_string();
    let text_after = fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
    assert!(text_after.contains("version: 2"), "{text_after:?}");
    assert!(!text_after.contains("license: MIT"), "{text_after:?}");
    assert!(
        text_after.contains("description: 更新后的描述"),
        "{text_after:?}"
    );
    assert!(text_after.contains("allowed-tools:"), "{text_after:?}");
    assert!(text_after.contains("# Updated\n"));
    let loaded = call_value(&lib, "skill_load", json!({"name": "created"})).await;
    assert_eq!(loaded["description"], "更新后的描述");
    assert_eq!(loaded["frontmatter"]["version"], 2);
    assert!(loaded["frontmatter"].get("license").is_none());
    assert!(
        !loaded["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["severity"] == "error"),
        "{:?}",
        loaded["diagnostics"]
    );

    // 不允许改名。
    let rename = call_error(
        &lib,
        "skill_write",
        json!({
            "uri": created["uri"],
            "frontmatter_patch": {"name": "other"},
            "expected_digest": d3
        }),
    )
    .await;
    assert_eq!(rename.code, "invalid_skill_md");

    // 完整替换。
    let full = simple_skill_md("created", "完整替换", "# Full\n");
    let replaced = call_value(
        &lib,
        "skill_write",
        json!({"uri": created["uri"], "content": full, "expected_digest": d3}),
    )
    .await;
    let d4 = replaced["digest"].as_str().unwrap().to_string();
    let loaded = call_value(&lib, "skill_load", json!({"name": "created"})).await;
    assert_eq!(loaded["description"], "完整替换");
    assert_eq!(loaded["body"], "# Full\n");

    // 无效内容被拒绝。
    let bad_content = call_error(
        &lib,
        "skill_write",
        json!({"uri": created["uri"], "content": "no frontmatter", "expected_digest": d4}),
    )
    .await;
    assert_eq!(bad_content.code, "invalid_skill_md");

    // 只读根拒绝写入。
    let ro_loaded = call_value(&lib, "skill_load", json!({"name": "readonly"})).await;
    let ro_digest = ro_loaded["digest"].as_str().unwrap();
    let ro_write = call_error(
        &lib,
        "skill_write",
        json!({
            "uri": ro_loaded["uri"],
            "body": "# nope\n",
            "expected_digest": ro_digest
        }),
    )
    .await;
    assert_eq!(ro_write.code, "read_only_root");
    let ro_file = call_error(
        &lib,
        "skill_write_file",
        json!({"uri": ro_loaded["uri"], "path": "x.md", "content": "x"}),
    )
    .await;
    assert_eq!(ro_file.code, "read_only_root");
    let ro_delete = call_error(
        &lib,
        "skill_delete",
        json!({"uri": ro_loaded["uri"], "expected_digest": ro_digest}),
    )
    .await;
    assert_eq!(ro_delete.code, "read_only_root");

    // skill_write_file：创建、覆盖、摘要校验、路径与 symlink 拒绝、编码。
    let written = call_value(
        &lib,
        "skill_write_file",
        json!({"uri": created["uri"], "path": "references/guide.md", "content": "# Guide\n"}),
    )
    .await;
    assert_eq!(written["written"], true);
    assert_eq!(written["path"], "references/guide.md");
    assert_eq!(
        fs::read_to_string(skill_dir.join("references/guide.md")).unwrap(),
        "# Guide\n"
    );
    let guide_digest = written["digest"].as_str().unwrap().to_string();
    let loaded = call_value(&lib, "skill_load", json!({"name": "created"})).await;
    assert!(
        loaded["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "references/guide.md")
    );
    let read = call_value(
        &lib,
        "skill_read",
        json!({"uri": created["uri"], "path": "references/guide.md"}),
    )
    .await;
    assert_eq!(read["content"], "# Guide\n");

    let mismatch = call_error(
        &lib,
        "skill_write_file",
        json!({
            "uri": created["uri"],
            "path": "references/guide.md",
            "content": "x",
            "expected_digest": "sha256:0000"
        }),
    )
    .await;
    assert_eq!(mismatch.code, "digest_mismatch");
    let overwritten = call_value(
        &lib,
        "skill_write_file",
        json!({
            "uri": created["uri"],
            "path": "references/guide.md",
            "content": "# Guide 2\n",
            "expected_digest": guide_digest
        }),
    )
    .await;
    assert_eq!(overwritten["written"], true);

    let binary = vec![0u8, 255, 1, 2];
    let binary_b64 = base64::engine::general_purpose::STANDARD.encode(&binary);
    let written_bin = call_value(
        &lib,
        "skill_write_file",
        json!({
            "uri": created["uri"],
            "path": "bin/raw.bin",
            "content": binary_b64,
            "encoding": "base64"
        }),
    )
    .await;
    assert_eq!(written_bin["written"], true);
    assert_eq!(fs::read(skill_dir.join("bin/raw.bin")).unwrap(), binary);
    let read_bin = call_value(
        &lib,
        "skill_read",
        json!({"uri": created["uri"], "path": "bin/raw.bin"}),
    )
    .await;
    assert_eq!(read_bin["encoding"], "base64");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(read_bin["content"].as_str().unwrap())
            .unwrap(),
        binary
    );

    let outside = tmp.0.join("outside.txt");
    fs::write(&outside, "outside").unwrap();
    std::os::unix::fs::symlink(&outside, skill_dir.join("leak.md")).unwrap();
    let outside_dir = tmp.0.join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, skill_dir.join("linkdir")).unwrap();

    for bad in [
        "SKILL.md",
        "../escape.md",
        "/tmp/escape.md",
        "references",
        "a//b",
    ] {
        let error = call_error(
            &lib,
            "skill_write_file",
            json!({"uri": created["uri"], "path": bad, "content": "x"}),
        )
        .await;
        assert!(
            matches!(error.code.as_str(), "invalid_arguments" | "invalid_path"),
            "{bad:?} -> {}",
            error.code
        );
    }
    let symlink_error = call_error(
        &lib,
        "skill_write_file",
        json!({"uri": created["uri"], "path": "leak.md", "content": "x"}),
    )
    .await;
    assert_eq!(symlink_error.code, "symlink_not_allowed");
    let symlink_dir_error = call_error(
        &lib,
        "skill_write_file",
        json!({"uri": created["uri"], "path": "linkdir/x.md", "content": "x"}),
    )
    .await;
    assert_eq!(symlink_dir_error.code, "symlink_not_allowed");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    assert!(!outside_dir.join("x.md").exists());

    // 原子写不留下临时文件。
    let leftovers: Vec<String> = fs::read_dir(&skill_dir)
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // skill_delete：摘要不符拒绝，匹配后删除目录与索引。
    let loaded = call_value(&lib, "skill_load", json!({"name": "created"})).await;
    let current_digest = loaded["digest"].as_str().unwrap().to_string();
    let wrong = call_error(
        &lib,
        "skill_delete",
        json!({"uri": created["uri"], "expected_digest": "sha256:bad"}),
    )
    .await;
    assert_eq!(wrong.code, "digest_mismatch");
    assert!(skill_dir.join("SKILL.md").exists());
    let deleted = call_value(
        &lib,
        "skill_delete",
        json!({"uri": created["uri"], "expected_digest": current_digest}),
    )
    .await;
    assert_eq!(deleted["deleted"], true);
    assert!(!skill_dir.exists());
    let gone = call_error(&lib, "skill_load", json!({"name": "created"})).await;
    assert_eq!(gone.code, "not_found");
    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert!(
        !listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "created")
    );
}

#[tokio::test]
async fn 外部修改通过_mtime_刷新索引() {
    let tmp = TempDir::new("refresh");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "fresh", "fresh", "旧描述");
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;
    let loaded = call_value(&lib, "skill_load", json!({"name": "fresh"})).await;
    assert_eq!(loaded["description"], "旧描述");

    // 直接改磁盘上的 SKILL.md（不经过服务端写工具）。
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::write(
        agents.join("fresh/SKILL.md"),
        simple_skill_md("fresh", "新描述更长了", "# New\n"),
    )
    .unwrap();
    let loaded = call_value(&lib, "skill_load", json!({"name": "fresh"})).await;
    assert_eq!(loaded["description"], "新描述更长了");
    assert_eq!(loaded["body"], "# New\n");

    // 根下新增技能目录。
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    write_simple_skill(&agents, "added", "added", "新增");
    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert!(
        listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "added")
    );

    // 删除技能目录。
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::remove_dir_all(agents.join("added")).unwrap();
    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert!(
        !listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "added")
    );
}

fn support_file<'a>(loaded: &'a Value, path: &str) -> &'a Value {
    loaded["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == path)
        .unwrap_or_else(|| panic!("skill_load 的文件清单里没有 {path}"))
}

#[tokio::test]
async fn 原地修改支持文件时索引摘要与大小会刷新() {
    let tmp = TempDir::new("support-refresh");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "doc", "doc", "带支持文件");
    fs::create_dir_all(agents.join("doc/references")).unwrap();
    fs::write(agents.join("doc/references/a.md"), "旧内容\n").unwrap();
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;

    let loaded = call_value(&lib, "skill_load", json!({"name": "doc"})).await;
    let before = support_file(&loaded, "references/a.md").clone();
    let file_uri = before["uri"].as_str().unwrap().to_string();

    // 不走写入 API，直接原地改支持文件内容：不动 SKILL.md，也不增删文件。
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::write(agents.join("doc/references/a.md"), "新内容更长一些\n").unwrap();

    let loaded = call_value(&lib, "skill_load", json!({"name": "doc"})).await;
    let after = support_file(&loaded, "references/a.md");
    let read = call_value(
        &lib,
        "skill_read",
        json!({"uri": file_uri, "path": "references/a.md"}),
    )
    .await;
    assert_ne!(
        after["digest"], before["digest"],
        "支持文件改动后索引摘要要刷新"
    );
    assert_ne!(
        after["size"], before["size"],
        "支持文件改动后索引大小要刷新"
    );
    assert_eq!(
        after["digest"], read["digest"],
        "索引摘要要与 skill_read 一致"
    );
    assert_eq!(after["size"], read["size"], "索引大小要与 skill_read 一致");

    // 直接删掉支持文件：references 目录 mtime 变了、技能目录 mtime 没变，
    // 索引仍要重扫并移除该条目。
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::remove_file(agents.join("doc/references/a.md")).unwrap();
    let loaded = call_value(&lib, "skill_load", json!({"name": "doc"})).await;
    assert!(
        loaded["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|file| file["path"] != "references/a.md"),
        "已删除的支持文件不应再出现在索引里"
    );
}

#[tokio::test]
async fn 子目录内新增与删除文件时索引会刷新() {
    let tmp = TempDir::new("subdir-refresh");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "docs", "docs", "带子目录");
    fs::create_dir_all(agents.join("docs/references")).unwrap();
    fs::write(agents.join("docs/references/a.md"), "已有文件\n").unwrap();
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;

    let loaded = call_value(&lib, "skill_load", json!({"name": "docs"})).await;
    assert_eq!(
        support_file(&loaded, "references/a.md")["path"],
        "references/a.md"
    );
    assert!(
        loaded["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|file| file["path"] != "references/b.md"),
        "索引里一开始没有 references/b.md"
    );

    // 直接在子目录里新增文件：技能目录 mtime 不变，只有 references 的 mtime 变。
    let skill_dir_mtime = fs::metadata(agents.join("docs"))
        .unwrap()
        .modified()
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::write(agents.join("docs/references/b.md"), "新增文件\n").unwrap();
    assert_eq!(
        fs::metadata(agents.join("docs"))
            .unwrap()
            .modified()
            .unwrap(),
        skill_dir_mtime,
        "新增子目录内文件不应改技能目录 mtime"
    );

    let loaded = call_value(&lib, "skill_load", json!({"name": "docs"})).await;
    let added = support_file(&loaded, "references/b.md");
    let added_uri = added["uri"].as_str().unwrap().to_string();
    let read = call_value(
        &lib,
        "skill_read",
        json!({"uri": added_uri, "path": "references/b.md"}),
    )
    .await;
    assert_eq!(
        added["digest"], read["digest"],
        "新文件的索引摘要要与 skill_read 一致"
    );
    assert_eq!(
        added["size"], read["size"],
        "新文件的索引大小要与 skill_read 一致"
    );

    // 再删掉子目录里的文件，同样要重扫出来。
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::remove_file(agents.join("docs/references/a.md")).unwrap();
    let loaded = call_value(&lib, "skill_load", json!({"name": "docs"})).await;
    assert!(
        loaded["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|file| file["path"] != "references/a.md"),
        "已删除的子目录文件不应再出现在索引里"
    );
    assert_eq!(
        support_file(&loaded, "references/b.md")["path"],
        "references/b.md"
    );
}

#[tokio::test]
async fn 根级_symlink_越界不暴露技能元数据() {
    let tmp = TempDir::new("symlink-scope");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "real", "real", "正常技能");
    let outside = tmp.0.join("outside");
    write_simple_skill(&outside, "leaked", "leaked", "根外技能");
    std::os::unix::fs::symlink(&outside, agents.join("out")).unwrap();
    std::os::unix::fs::symlink("/", agents.join("slash")).unwrap();

    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 50)).await);

    // 兼容性工具面只看得到已配置根内的技能。
    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert!(
        listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["name"] != "leaked"),
        "{listed}"
    );
    let load = call_error(&lib, "skill_load", json!({"name": "leaked"})).await;
    assert_eq!(load.code, "not_found");
    let by_uri = call_error(
        &lib,
        "skill_load",
        json!({"uri": "skill://agents/leaked/SKILL.md"}),
    )
    .await;
    assert_eq!(by_uri.code, "not_found");
    let validate = call_value(&lib, "skill_validate", json!({})).await;
    let diag_codes: Vec<&str> = validate["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|diagnostic| diagnostic["code"].as_str())
        .collect();
    assert!(
        diag_codes.contains(&"symlink_outside_roots"),
        "{diag_codes:?}"
    );

    // SEP-2640 与资源表面也不露元数据。
    let (client, server) = connect_mcp(Arc::clone(&lib)).await;
    let skills = client.peer().list_skills(None).await.unwrap();
    assert!(
        skills
            .skills
            .iter()
            .all(|skill| skill.frontmatter.name != "leaked")
    );
    let uri = "skill://agents/leaked/SKILL.md";
    let get = client
        .peer()
        .get_skill(GetSkillRequestParams::new(uri))
        .await;
    assert!(get.is_err(), "越界 symlink 的技能不应能被 skills/get 取出");
    let resources = client.peer().list_resources(None).await.unwrap();
    assert!(
        resources
            .resources
            .iter()
            .all(|resource| resource.uri != uri)
    );
    let read = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(uri))
        .await;
    assert!(read.is_err(), "越界 symlink 的技能资源不应可读");
    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn symlink_技能目录被读写工具拒绝() {
    let tmp = TempDir::new("skill-dir-symlink");
    let agents = tmp.0.join("agents");
    let store = tmp.0.join("store");
    // alias -> store/target：指向另一个已配置根，扫描允许；但读写工具不跟随 symlink。
    fs::create_dir_all(&agents).unwrap();
    write_simple_skill(&store, "target", "alias", "指向别的根的技能");
    std::os::unix::fs::symlink(store.join("target"), agents.join("alias")).unwrap();
    let lib = Arc::new(
        make_library(config(
            vec![
                root("agents", &agents, true, false),
                root("store", &store, false, false),
            ],
            50,
        ))
        .await,
    );

    let uri = "skill://agents/alias/SKILL.md";
    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert_eq!(listed["count"], 1, "{listed}");
    assert_eq!(listed["skills"][0]["uri"], uri);

    // 读工具不跟随 symlink 技能目录。
    let load = call_error(&lib, "skill_load", json!({"name": "alias"})).await;
    assert_eq!(load.code, "symlink_not_allowed");
    let read = call_error(&lib, "skill_read", json!({"uri": uri, "path": "SKILL.md"})).await;
    assert_eq!(read.code, "symlink_not_allowed");

    // 写工具同样拒绝，不往 symlink 目标写东西。
    let write = call_error(
        &lib,
        "skill_write",
        json!({"uri": uri, "body": "# Nope\n", "expected_digest": "sha256:0"}),
    )
    .await;
    assert_eq!(write.code, "symlink_not_allowed");
    let write_file = call_error(
        &lib,
        "skill_write_file",
        json!({"uri": uri, "path": "x.md", "content": "x"}),
    )
    .await;
    assert_eq!(write_file.code, "symlink_not_allowed");
    let delete = call_error(
        &lib,
        "skill_delete",
        json!({"uri": uri, "expected_digest": "sha256:0"}),
    )
    .await;
    assert_eq!(delete.code, "symlink_not_allowed");
    // 创建同名技能也不允许顶掉 symlink。
    let create = call_error(
        &lib,
        "skill_create",
        json!({"name": "alias", "description": "x"}),
    )
    .await;
    assert_eq!(create.code, "already_exists");
    assert!(
        fs::symlink_metadata(agents.join("alias"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!store.join("target/x.md").exists());
    assert!(
        fs::read_to_string(store.join("target/SKILL.md"))
            .unwrap()
            .contains("指向别的根的技能")
    );

    // SEP-2640 资源读取与目录列举也拒绝。
    let (client, server) = connect_mcp(Arc::clone(&lib)).await;
    let resource = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(uri))
        .await;
    assert!(resource.is_err());
    let directory = client
        .peer()
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://agents/alias",
        ))
        .await;
    assert!(directory.is_err());
    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn skill_delete_级联清理嵌套子技能与文件索引() {
    let tmp = TempDir::new("delete-cascade");
    let agents = tmp.0.join("agents");
    // 磁盘上先摆好父技能、嵌套子技能与支持文件，首次全量扫描会把两者都索引。
    write_simple_skill(&agents, "parent", "parent", "父技能");
    write_simple_skill(&agents, "parent/nested", "child", "子技能");
    fs::write(agents.join("parent/nested/ref.md"), "ref").unwrap();
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;

    let (parent, parent_files) = lib.load_skill(None, Some("parent")).await.unwrap();
    let (child, child_files) = lib.load_skill(None, Some("child")).await.unwrap();
    assert!(!parent_files.is_empty());
    assert!(!child_files.is_empty());
    let listed = call_value(&lib, "skills_list", json!({"nested": true})).await;
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"parent"), "{names:?}");
    assert!(names.contains(&"child"), "{names:?}");

    let deleted = call_value(
        &lib,
        "skill_delete",
        json!({"uri": parent.uri, "expected_digest": parent.digest.clone()}),
    )
    .await;
    assert_eq!(deleted["deleted"], true);
    assert!(
        !agents.join("parent").exists(),
        "技能目录（含嵌套子技能）应被递归删除"
    );
    // 不经刷新直接查文件表：删除时索引已经级联清掉父与嵌套子技能的文件。
    assert!(
        lib.load_files(parent.id).await.unwrap().is_empty(),
        "父技能的文件索引应被级联删除"
    );
    assert!(
        lib.load_files(child.id).await.unwrap().is_empty(),
        "嵌套子技能的文件索引应被级联删除"
    );

    // 后续列表与按名加载都看不到已删技能。
    let listed = call_value(&lib, "skills_list", json!({"nested": true})).await;
    assert_eq!(listed["count"], 0, "{listed}");
    let parent_gone = call_error(&lib, "skill_load", json!({"name": "parent"})).await;
    assert_eq!(parent_gone.code, "not_found");
    let child_gone = call_error(&lib, "skill_load", json!({"name": "child"})).await;
    assert_eq!(child_gone.code, "not_found");
    assert!(lib.all_skills().await.unwrap().is_empty());
}

#[tokio::test]
async fn uds_http_技能扩展与工具面() {
    let tmp = TempDir::new("mcp");
    let agents = tmp.0.join("agents");
    write_skill(
        &agents,
        "mcp-demo",
        "---\nname: mcp-demo\ndescription: MCP 演示\n---\n# 正文\n",
    );
    let skill_dir = agents.join("mcp-demo");
    fs::create_dir_all(skill_dir.join("references")).unwrap();
    fs::write(skill_dir.join("references/guide.md"), "guide content").unwrap();
    fs::create_dir_all(skill_dir.join("bin")).unwrap();
    let binary = vec![0u8, 255, 1];
    fs::write(skill_dir.join("bin/blob.bin"), &binary).unwrap();
    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 50)).await);
    let (client, server) = connect_mcp(lib.clone()).await;

    let info = client.peer().peer_info().expect("缺少握手信息");
    let capabilities = &info.capabilities;
    assert!(capabilities.tools.is_some());
    assert!(capabilities.resources.is_some());
    assert!(capabilities.supports_skills());
    assert!(capabilities.supports_directory_read());
    assert!(capabilities.skills().unwrap().directory_read);

    let tools = client.peer().list_tools(None).await.unwrap();
    let names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    for expected in [
        "skills_list",
        "skill_load",
        "skill_read",
        "skill_validate",
        "skill_create",
        "skill_write",
        "skill_write_file",
        "skill_delete",
    ] {
        assert!(names.contains(&expected), "缺少工具 {expected}: {names:?}");
    }

    // 兼容工具面：成功与失败都作为工具结果文本返回。
    let args = json!({"query": "mcp"}).as_object().unwrap().clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skills_list").with_arguments(args))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    let value = tool_result_value(&result);
    assert_eq!(value["count"], 1);
    assert_eq!(
        value["skills"][0]["uri"],
        "skill://agents/mcp-demo/SKILL.md"
    );

    let args = json!({"name": "mcp-demo"}).as_object().unwrap().clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skill_load").with_arguments(args))
        .await
        .unwrap();
    let loaded = tool_result_value(&result);
    assert_eq!(loaded["body"], "# 正文\n");
    assert!(
        loaded["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "references/guide.md")
    );

    let args = json!({"uri": "skill://agents/mcp-demo/SKILL.md", "path": "../x"})
        .as_object()
        .unwrap()
        .clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skill_read").with_arguments(args))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(tool_result_value(&result)["error"]["code"], "invalid_path");

    let args = json!({}).as_object().unwrap().clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("nope").with_arguments(args))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(tool_result_value(&result)["error"]["code"], "unknown_tool");

    // SEP-2640: skills/list、skills/get、resources/*。
    let skills = client.peer().list_skills(None).await.unwrap();
    assert_eq!(skills.skills.len(), 1);
    let skill = &skills.skills[0];
    assert_eq!(skill.uri, "skill://agents/mcp-demo/SKILL.md");
    assert_eq!(skill.frontmatter.name, "mcp-demo");
    let SkillResources::Files(files) = &skill.resources else {
        panic!("期望文件清单");
    };
    let skill_md = files
        .iter()
        .find(|file| file.uri == "skill://agents/mcp-demo/SKILL.md")
        .expect("清单应含 SKILL.md");
    assert_eq!(
        skill_md.digest,
        rmcp::model::sha256_digest(fs::read(skill_dir.join("SKILL.md")).unwrap().as_slice())
    );
    assert!(
        files
            .iter()
            .any(|file| file.uri == "skill://agents/mcp-demo/references/guide.md")
    );
    assert_eq!(
        skill.meta.as_ref().unwrap().0.get("source"),
        Some(&Value::String("agents".into()))
    );

    let got = client
        .peer()
        .get_skill(GetSkillRequestParams::new(
            "skill://agents/mcp-demo/SKILL.md",
        ))
        .await
        .unwrap();
    assert_eq!(got.skill.uri, "skill://agents/mcp-demo/SKILL.md");
    let missing = client
        .peer()
        .get_skill(GetSkillRequestParams::new("skill://agents/nope/SKILL.md"))
        .await;
    assert!(missing.is_err());

    let resource = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(
            "skill://agents/mcp-demo/SKILL.md",
        ))
        .await
        .unwrap();
    assert!(text_contents(&resource).contains("# 正文"));

    let guide = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(
            "skill://agents/mcp-demo/references/guide.md",
        ))
        .await
        .unwrap();
    assert_eq!(text_contents(&guide), "guide content");

    let blob = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(
            "skill://agents/mcp-demo/bin/blob.bin",
        ))
        .await
        .unwrap();
    assert_eq!(blob_contents(&blob), binary);

    let missing_resource = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(
            "skill://agents/mcp-demo/nope.md",
        ))
        .await;
    assert!(missing_resource.is_err());

    let resources = client.peer().list_resources(None).await.unwrap();
    assert_eq!(resources.resources.len(), 1);
    assert_eq!(
        resources.resources[0].uri,
        "skill://agents/mcp-demo/SKILL.md"
    );

    let directory = client
        .peer()
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://agents/mcp-demo",
        ))
        .await
        .unwrap();
    let names: Vec<&str> = directory
        .resources
        .iter()
        .map(|resource| resource.name.as_str())
        .collect();
    assert!(names.contains(&"SKILL.md"), "{names:?}");
    assert!(names.contains(&"references"), "{names:?}");
    assert!(names.contains(&"bin"), "{names:?}");
    let references = directory
        .resources
        .iter()
        .find(|resource| resource.name == "references")
        .unwrap();
    assert!(references.is_directory());

    let sub = client
        .peer()
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://agents/mcp-demo/references",
        ))
        .await
        .unwrap();
    assert_eq!(sub.resources.len(), 1);
    assert_eq!(sub.resources[0].name, "guide.md");

    // 通过 MCP 工具创建技能后，列表可见且磁盘已写入。
    let args = json!({
        "name": "mcp-created",
        "description": "通过 MCP 创建",
        "body": "# MC\n"
    })
    .as_object()
    .unwrap()
    .clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skill_create").with_arguments(args))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    assert!(agents.join("mcp-created/SKILL.md").exists());
    let skills = client.peer().list_skills(None).await.unwrap();
    assert!(
        skills
            .skills
            .iter()
            .any(|skill| skill.frontmatter.name == "mcp-created")
    );

    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn 工具面按端点裁剪_读_写_dangerous() {
    let tmp = TempDir::new("surface");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "alpha", "alpha", "技能");
    let cfg = config(vec![root("agents", &agents, true, false)], 50);
    let lib = Arc::new(make_library(cfg).await);

    async fn tool_names(client: &RunningService<RoleClient, ClientConfig>) -> Vec<String> {
        client
            .peer()
            .list_tools(None)
            .await
            .unwrap()
            .tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect()
    }

    // 读端点：只注册读工具，写工具当作未知工具拒绝。
    let (client, server) = connect_mcp_handler(SkillHandler::with_surface(
        Arc::clone(&lib),
        ToolSurface::Read,
    ))
    .await;
    let names = tool_names(&client).await;
    assert_eq!(names.len(), 4, "读端点应只有四个读工具：{names:?}");
    for expected in ["skills_list", "skill_load", "skill_read", "skill_validate"] {
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    }
    let args = json!({"name": "beta", "description": "x"})
        .as_object()
        .unwrap()
        .clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skill_create").with_arguments(args.clone()))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(tool_result_value(&result)["error"]["code"], "unknown_tool");
    client.cancel().await.unwrap();
    server.abort();

    // 写端点：加创建/改写工具，但 skill_delete 不在列表里。
    let (client, server) = connect_mcp_handler(SkillHandler::with_surface(
        Arc::clone(&lib),
        ToolSurface::Write,
    ))
    .await;
    let names = tool_names(&client).await;
    assert!(names.iter().any(|name| name == "skill_create"), "{names:?}");
    assert!(names.iter().any(|name| name == "skill_write"), "{names:?}");
    assert!(
        names.iter().any(|name| name == "skill_write_file"),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "skill_delete"),
        "写端点不能注册 skill_delete：{names:?}"
    );
    let delete_args = json!({"name": "alpha", "expected_digest": "sha256:0"})
        .as_object()
        .unwrap()
        .clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skill_delete").with_arguments(delete_args))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(tool_result_value(&result)["error"]["code"], "unknown_tool");
    client.cancel().await.unwrap();
    server.abort();

    // dangerous 端点：才有 skill_delete。
    let (client, server) = connect_mcp_handler(SkillHandler::with_surface(
        Arc::clone(&lib),
        ToolSurface::Dangerous,
    ))
    .await;
    let names = tool_names(&client).await;
    assert!(names.iter().any(|name| name == "skill_delete"), "{names:?}");
    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn uds_http_分页() {
    let tmp = TempDir::new("page");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "one", "one", "一");
    write_simple_skill(&agents, "two", "two", "二");
    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 1)).await);
    let (client, server) = connect_mcp(lib).await;

    let first = client.peer().list_skills(None).await.unwrap();
    assert_eq!(first.skills.len(), 1);
    let cursor = first.next_cursor.expect("应有下一页游标");
    let second = client
        .peer()
        .list_skills(Some(
            PaginatedRequestParams::default().with_cursor(Some(cursor)),
        ))
        .await
        .unwrap();
    assert_eq!(second.skills.len(), 1);
    assert!(second.next_cursor.is_none());

    let first = client.peer().list_resources(None).await.unwrap();
    assert_eq!(first.resources.len(), 1);
    let cursor = first.next_cursor.expect("资源列表也应分页");
    let second = client
        .peer()
        .list_resources(Some(
            PaginatedRequestParams::default().with_cursor(Some(cursor)),
        ))
        .await
        .unwrap();
    assert_eq!(second.resources.len(), 1);
    assert!(second.next_cursor.is_none());

    client.cancel().await.unwrap();
    server.abort();
}

#[derive(Clone)]
struct NotifyClient {
    config: ClientConfig,
    notified: Arc<AtomicBool>,
}

impl ClientHandler for NotifyClient {
    fn get_info(&self) -> ClientConfig {
        self.config.clone()
    }

    fn on_resource_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        self.notified.store(true, Ordering::SeqCst);
        std::future::ready(())
    }
}

#[tokio::test]
async fn 配置_include_nested_列出嵌套技能() {
    let tmp = TempDir::new("nestedcfg");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "parent", "parent", "父");
    write_simple_skill(&agents, "parent/child", "child", "子");
    let mut cfg = config(vec![root("agents", &agents, true, false)], 50);
    cfg.include_nested = true;
    let lib = Arc::new(make_library(cfg).await);

    let listed = call_value(&lib, "skills_list", json!({})).await;
    assert_eq!(listed["count"], 2);
    assert!(
        listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "child" && item["nested"] == true)
    );

    let (client, server) = connect_mcp(lib).await;
    let skills = client.peer().list_skills(None).await.unwrap();
    assert_eq!(skills.skills.len(), 2);
    assert!(
        skills
            .skills
            .iter()
            .any(|skill| skill.frontmatter.name == "child")
    );
    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn 写入后发送_list_changed_通知() {
    let tmp = TempDir::new("notify");
    let agents = tmp.0.join("agents");
    fs::create_dir_all(&agents).unwrap();
    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 50)).await);
    let notified = Arc::new(AtomicBool::new(false));
    let client_handler = NotifyClient {
        config: ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        ),
        notified: notified.clone(),
    };
    let (client, server) = connect_handler(SkillHandler::new(lib), client_handler).await;

    let args = json!({
        "name": "notify-demo",
        "description": "通知测试",
        "body": "# N\n"
    })
    .as_object()
    .unwrap()
    .clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skill_create").with_arguments(args))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !notified.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        notified.load(Ordering::SeqCst),
        "写入后应收到 notifications/resources/list_changed"
    );
    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn skills_list_与_resources_list_按_page_size_翻页并拒绝无效游标() {
    let tmp = TempDir::new("paging");
    let agents = tmp.0.join("agents");
    for name in ["alpha", "beta", "gamma", "delta", "epsilon"] {
        write_simple_skill(&agents, name, name, "分页技能");
    }
    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 2)).await);
    let (client, server) = connect_mcp(lib).await;

    // skills/list：游标是偏移量字符串，每页 page_size 条。
    let first = client.peer().list_skills(None).await.unwrap();
    assert_eq!(first.skills.len(), 2, "每页 page_size=2 条");
    assert_eq!(
        first.next_cursor.as_deref(),
        Some("2"),
        "游标是偏移量字符串"
    );
    let second = client
        .peer()
        .list_skills(Some(
            PaginatedRequestParams::default().with_cursor(first.next_cursor.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(second.skills.len(), 2);
    assert_eq!(second.next_cursor.as_deref(), Some("4"));
    let third = client
        .peer()
        .list_skills(Some(
            PaginatedRequestParams::default().with_cursor(second.next_cursor.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(third.skills.len(), 1);
    assert!(third.next_cursor.is_none(), "最后一页没有游标");
    let mut names: Vec<String> = first
        .skills
        .iter()
        .chain(&second.skills)
        .chain(&third.skills)
        .map(|skill| skill.frontmatter.name.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["alpha", "beta", "delta", "epsilon", "gamma"],
        "翻页要不重不漏"
    );

    // 非数字游标是 JSON-RPC 参数错误；越过末尾的游标拿到空页。
    let bad = mcp_error(
        client
            .peer()
            .list_skills(Some(
                PaginatedRequestParams::default().with_cursor(Some("abc".to_string())),
            ))
            .await
            .expect_err("非数字游标应被拒"),
    );
    assert_eq!(bad.code, ErrorCode::INVALID_PARAMS);
    assert!(bad.message.contains("无效游标"), "实际：{}", bad.message);
    let past = client
        .peer()
        .list_skills(Some(
            PaginatedRequestParams::default().with_cursor(Some("999".to_string())),
        ))
        .await
        .unwrap();
    assert!(past.skills.is_empty());
    assert!(past.next_cursor.is_none());

    // resources/list：同一个 page_size 与游标规则。
    let first = client.peer().list_resources(None).await.unwrap();
    assert_eq!(first.resources.len(), 2);
    assert_eq!(first.next_cursor.as_deref(), Some("2"));
    let second = client
        .peer()
        .list_resources(Some(
            PaginatedRequestParams::default().with_cursor(first.next_cursor.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(second.resources.len(), 2);
    assert_eq!(second.next_cursor.as_deref(), Some("4"));
    let third = client
        .peer()
        .list_resources(Some(
            PaginatedRequestParams::default().with_cursor(second.next_cursor.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(third.resources.len(), 1);
    assert!(third.next_cursor.is_none());
    let mut uris: Vec<String> = first
        .resources
        .iter()
        .chain(&second.resources)
        .chain(&third.resources)
        .map(|resource| resource.uri.clone())
        .collect();
    uris.sort();
    assert_eq!(
        uris,
        [
            "skill://agents/alpha/SKILL.md",
            "skill://agents/beta/SKILL.md",
            "skill://agents/delta/SKILL.md",
            "skill://agents/epsilon/SKILL.md",
            "skill://agents/gamma/SKILL.md"
        ]
    );
    let bad = mcp_error(
        client
            .peer()
            .list_resources(Some(
                PaginatedRequestParams::default().with_cursor(Some("x1".to_string())),
            ))
            .await
            .expect_err("非数字游标应被拒"),
    );
    assert_eq!(bad.code, ErrorCode::INVALID_PARAMS);

    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn 目录读取按_page_size_分页且游标在子目录上同样生效() {
    let tmp = TempDir::new("dirpage");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "paged", "paged", "分页目录");
    let skill_dir = agents.join("paged");
    fs::create_dir_all(skill_dir.join("references")).unwrap();
    fs::write(skill_dir.join("notes.md"), "n").unwrap();
    for name in ["a.md", "b.md", "c.md"] {
        fs::write(skill_dir.join("references").join(name), name).unwrap();
    }
    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 2)).await);
    let (client, server) = connect_mcp(lib).await;

    // 技能根目录的直接子项：SKILL.md、notes.md、references，按名字排序。
    let first = client
        .peer()
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://agents/paged",
        ))
        .await
        .unwrap();
    assert_eq!(first.resources.len(), 2, "每页 page_size=2 条");
    assert_eq!(first.next_cursor.as_deref(), Some("2"));
    let names: Vec<&str> = first
        .resources
        .iter()
        .map(|resource| resource.name.as_str())
        .collect();
    assert_eq!(names, ["SKILL.md", "notes.md"], "{names:?}");
    let skill_md = &first.resources[0];
    let meta = skill_md
        .meta
        .as_ref()
        .expect("目录项要带 source/digest 元数据");
    assert_eq!(meta.0.get("source"), Some(&Value::String("agents".into())));
    assert_eq!(meta.0.get("nested"), Some(&Value::Bool(false)));
    assert!(
        meta.0.get("digest").is_some_and(Value::is_string),
        "普通文件要带 digest：{:?}",
        meta.0
    );

    let second = client
        .peer()
        .read_resource_directory(
            ReadResourceDirectoryRequestParams::new("skill://agents/paged").with_cursor("2"),
        )
        .await
        .unwrap();
    assert_eq!(second.resources.len(), 1);
    assert!(second.next_cursor.is_none(), "最后一页没有游标");
    let references = &second.resources[0];
    assert_eq!(references.name, "references");
    assert!(references.is_directory(), "子目录要保留目录语义");
    assert!(
        references
            .meta
            .as_ref()
            .is_some_and(|meta| meta.0.get("digest").is_none()),
        "目录没有 digest"
    );

    // 子目录同样按 page_size 分页。
    let first = client
        .peer()
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://agents/paged/references",
        ))
        .await
        .unwrap();
    let names: Vec<&str> = first
        .resources
        .iter()
        .map(|resource| resource.name.as_str())
        .collect();
    assert_eq!(names, ["a.md", "b.md"], "{names:?}");
    assert_eq!(first.next_cursor.as_deref(), Some("2"));
    let second = client
        .peer()
        .read_resource_directory(
            ReadResourceDirectoryRequestParams::new("skill://agents/paged/references")
                .with_cursor("2"),
        )
        .await
        .unwrap();
    let names: Vec<&str> = second
        .resources
        .iter()
        .map(|resource| resource.name.as_str())
        .collect();
    assert_eq!(names, ["c.md"], "{names:?}");
    assert!(second.next_cursor.is_none());

    // 非数字游标是参数错误；不是技能目录的 uri 也是参数错误。
    let bad = mcp_error(
        client
            .peer()
            .read_resource_directory(
                ReadResourceDirectoryRequestParams::new("skill://agents/paged").with_cursor("abc"),
            )
            .await
            .expect_err("非数字游标应被拒"),
    );
    assert_eq!(bad.code, ErrorCode::INVALID_PARAMS);
    let not_skill = mcp_error(
        client
            .peer()
            .read_resource_directory(ReadResourceDirectoryRequestParams::new(
                "skill://agents/paged/SKILL.md",
            ))
            .await
            .expect_err("不是技能目录的 uri 应被拒"),
    );
    assert_eq!(not_skill.code, ErrorCode::INVALID_PARAMS);

    client.cancel().await.unwrap();
    server.abort();
}

/// 取一个诊断的 JSON（找不到就 panic）。
fn diagnostic<'a>(diagnostics: &'a Value, code: &str) -> &'a Value {
    diagnostics
        .as_array()
        .unwrap_or_else(|| panic!("diagnostics 应是数组：{diagnostics}"))
        .iter()
        .find(|diagnostic| diagnostic["code"] == code)
        .unwrap_or_else(|| panic!("缺少诊断 {code}：{diagnostics}"))
}

/// 取出服务端返回的 MCP 协议错误（不是传输层错误）。
fn mcp_error(error: ServiceError) -> ErrorData {
    match error {
        ServiceError::McpError(error) => error,
        other => panic!("期望 MCP 错误，实得：{other:?}"),
    }
}

/// 用 body 局部写一次技能（保留 frontmatter），带期望摘要。
async fn write_skill_body(
    lib: &Library,
    uri: &str,
    body: &str,
    expected_digest: &str,
) -> Result<SkillRecord, ToolError> {
    lib.write_skill(WriteSkillArgs {
        uri: Some(uri.to_string()),
        name: None,
        content: None,
        body: Some(body.to_string()),
        frontmatter_patch: None,
        expected_digest: expected_digest.to_string(),
    })
    .await
}

#[tokio::test]
async fn skill_validate_报出_frontmatter_错误与名字规范的文案() {
    let tmp = TempDir::new("validate");
    let agents = tmp.0.join("agents");
    write_skill(
        &agents,
        "bad-yaml",
        "---\nname: [oops\ndescription: 坏\n---\n# 正文\n",
    );
    write_skill(&agents, "no-frontmatter", "# 只有正文\n");
    write_skill(
        &agents,
        "unclosed",
        "---\nname: unclosed\ndescription: 没有结束分隔行\n",
    );
    write_skill(
        &agents,
        "Bad_Name",
        "---\nname: Bad_Name\ndescription: 名字不合规\n---\n# 正文\n",
    );
    write_simple_skill(&agents, "clean", "clean", "干净技能");
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;

    // YAML 不合法：只记诊断，不阻断读取；名字回退到目录名。
    let got = call_value(&lib, "skill_validate", json!({"name": "bad-yaml"})).await;
    assert_eq!(got["ok"], false);
    assert_eq!(got["name"], "bad-yaml", "名字缺失时用目录名：{got}");
    let diagnostics = &got["diagnostics"];
    let invalid = diagnostic(diagnostics, "invalid_frontmatter");
    assert_eq!(invalid["severity"], "error");
    let message = invalid["message"].as_str().unwrap();
    assert!(message.contains("不是合法 YAML"), "实际：{message}");
    assert_eq!(invalid["path"], "SKILL.md");
    assert_eq!(
        diagnostic(diagnostics, "missing_name")["severity"],
        "warning"
    );

    // 没有 frontmatter：missing_frontmatter + 缺名缺描述。
    let got = call_value(&lib, "skill_validate", json!({"name": "no-frontmatter"})).await;
    assert_eq!(got["ok"], false);
    let diagnostics = &got["diagnostics"];
    let missing = diagnostic(diagnostics, "missing_frontmatter");
    assert_eq!(missing["severity"], "error");
    let message = missing["message"].as_str().unwrap();
    assert!(
        message.contains("缺少开头的 --- frontmatter 块"),
        "实际：{message}"
    );
    let no_name = diagnostic(diagnostics, "missing_name")["message"]
        .as_str()
        .unwrap();
    assert!(no_name.contains("使用目录名"), "实际：{no_name}");
    let no_desc = diagnostic(diagnostics, "missing_description")["message"]
        .as_str()
        .unwrap();
    assert!(no_desc.contains("缺少 description"), "实际：{no_desc}");

    // 没闭合的 frontmatter：unclosed_frontmatter，且整份文本当成 frontmatter。
    let got = call_value(&lib, "skill_validate", json!({"name": "unclosed"})).await;
    assert_eq!(got["ok"], false);
    let message = diagnostic(&got["diagnostics"], "unclosed_frontmatter")["message"]
        .as_str()
        .unwrap();
    assert!(message.contains("缺少结束的 ---"), "实际：{message}");

    // 名字不合规：规范化为可用名字并记 invalid_name；URI 最后一段也是规范化值。
    let got = call_value(&lib, "skill_validate", json!({"name": "bad-name"})).await;
    assert_eq!(got["ok"], false);
    assert_eq!(got["name"], "bad-name", "规范化后的名字：{got}");
    assert_eq!(got["uri"], "skill://agents/Bad_Name/bad-name/SKILL.md");
    let diagnostics = &got["diagnostics"];
    let invalid = diagnostic(diagnostics, "invalid_name");
    assert_eq!(invalid["severity"], "warning");
    let message = invalid["message"].as_str().unwrap();
    assert!(message.contains("不符合规范"), "实际：{message}");
    assert!(message.contains("\"bad-name\""), "实际：{message}");
    let mismatch = diagnostic(diagnostics, "name_mismatch")["message"]
        .as_str()
        .unwrap();
    assert!(mismatch.contains("Bad_Name"), "实际：{mismatch}");

    // 干净技能：ok 为 true，没有诊断。
    let got = call_value(&lib, "skill_validate", json!({"name": "clean"})).await;
    assert_eq!(got["ok"], true, "{got}");
    assert_eq!(got["diagnostics"].as_array().unwrap().len(), 0);
    assert_eq!(got["uri"], "skill://agents/clean/SKILL.md");

    // 不传 uri/name：汇总里列出有诊断的技能，干净技能不在其中。
    let all = call_value(&lib, "skill_validate", json!({})).await;
    assert_eq!(all["ok"], false);
    assert_eq!(all["skill_count"], 5);
    let flagged: Vec<&str> = all["skills_with_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["name"].as_str().unwrap())
        .collect();
    assert!(flagged.contains(&"bad-yaml"), "{flagged:?}");
    assert!(flagged.contains(&"no-frontmatter"), "{flagged:?}");
    assert!(flagged.contains(&"unclosed"), "{flagged:?}");
    assert!(flagged.contains(&"bad-name"), "{flagged:?}");
    assert!(!flagged.contains(&"clean"), "干净技能不该出现：{flagged:?}");
}

#[tokio::test]
async fn 写端点拒绝穿越路径与超长路径() {
    let tmp = TempDir::new("badpath");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "target", "target", "目标技能");
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 50)).await;
    let loaded = call_value(&lib, "skill_load", json!({"name": "target"})).await;
    let uri = loaded["uri"].as_str().unwrap().to_string();
    let digest = loaded["digest"].as_str().unwrap().to_string();

    // 带 .. / . / 绝对路径 / 空段的支持文件路径一律 invalid_path。
    for bad in [
        "../escape.md",
        "references/../../escape.md",
        "./a.md",
        "a/./b.md",
        "references//x.md",
        "/tmp/escape.md",
    ] {
        let error = call_error(
            &lib,
            "skill_write_file",
            json!({"uri": uri, "path": bad, "content": "x"}),
        )
        .await;
        assert_eq!(error.code, "invalid_path", "{bad:?}");
    }
    assert!(!tmp.0.join("escape.md").exists(), "不能写到技能目录外");
    assert_eq!(
        fs::read_to_string(agents.join("target/SKILL.md")).unwrap(),
        simple_skill_md("target", "目标技能", "# target\n")
    );

    // 读端点同样拒绝穿越。
    let error = call_error(
        &lib,
        "skill_read",
        json!({"uri": uri, "path": "references/../../escape.md"}),
    )
    .await;
    assert_eq!(error.code, "invalid_path");

    // uri 里塞 .. 解析不到技能，不会当成相对路径跑出根目录。
    let error = call_error(
        &lib,
        "skill_write",
        json!({
            "uri": "skill://agents/../target/SKILL.md",
            "body": "x",
            "expected_digest": digest.clone()
        }),
    )
    .await;
    assert_eq!(error.code, "not_found", "{}", error.message);

    // 超长路径段（> NAME_MAX）：磁盘拒绝，工具返回 io_error，不落盘也不留临时文件。
    let long_name = format!("{}.md", "x".repeat(300));
    let error = call_error(
        &lib,
        "skill_write_file",
        json!({"uri": uri, "path": long_name, "content": "x"}),
    )
    .await;
    assert_eq!(error.code, "io_error", "{}", error.message);
    assert!(!agents.join("target").join(&long_name).exists());
    let leftovers: Vec<String> = fs::read_dir(agents.join("target"))
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // 超长名字也不能拿来建技能（名字规范限制 64 字符）。
    let error = call_error(
        &lib,
        "skill_create",
        json!({"name": "y".repeat(100), "description": "x"}),
    )
    .await;
    assert_eq!(error.code, "invalid_name", "{}", error.message);
}

#[tokio::test]
async fn 并发写同一技能时_expected_digest_只放一个成功且读不到半截文件() {
    let tmp = TempDir::new("optlock");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "race", "race", "并发技能");
    let lib = Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 50)).await);
    let loaded = call_value(&lib, "skill_load", json!({"name": "race"})).await;
    let uri = loaded["uri"].as_str().unwrap().to_string();
    let digest = loaded["digest"].as_str().unwrap().to_string();

    // 两个并发写都用同一个 expected_digest：只能有一个成功。
    let (first, second) = tokio::join!(
        write_skill_body(&lib, &uri, "# 一\n", &digest),
        write_skill_body(&lib, &uri, "# 二\n", &digest)
    );
    let (winner, loser) = match (first, second) {
        (Ok(record), Err(error)) => (record, error),
        (Err(error), Ok(record)) => (record, error),
        (first, second) => panic!("并发的两次写只能成功一次：{first:?} / {second:?}"),
    };
    assert_eq!(loser.code, "digest_mismatch");
    let details = loser.details.expect("digest_mismatch 要带 expected/actual");
    assert_eq!(
        details["actual"], winner.digest,
        "失败方看到的是胜者写下的摘要"
    );
    let disk = fs::read_to_string(agents.join("race/SKILL.md")).unwrap();
    assert_eq!(
        rmcp::model::sha256_digest(disk.as_bytes()),
        winner.digest,
        "磁盘上是胜者的完整内容"
    );

    // 并发读写：原子写让读永远看到某个完整版本，不会读到半截文件。
    let (skill, _files) = lib.load_skill(None, Some("race")).await.unwrap();
    let (written, read) = tokio::join!(
        write_skill_body(&lib, &uri, "# 三\n", &winner.digest),
        async {
            let mut seen = Vec::new();
            for _ in 0..8 {
                let data = lib
                    .read_skill_file(&skill, "SKILL.md")
                    .await
                    .expect("并发读不应失败");
                assert_eq!(
                    data.digest,
                    rmcp::model::sha256_digest(&data.bytes),
                    "读到的内容自身要一致"
                );
                seen.push(data.digest);
            }
            seen
        }
    );
    let record = written.expect("带最新摘要的写应成功");
    for digest in read {
        assert!(
            digest == winner.digest || digest == record.digest,
            "读到的必须是某个完整版本：{digest}"
        );
    }
}

#[tokio::test]
async fn 两个_library_实例共用同库时无跨进程写互斥但索引会收敛() {
    // README「已知限制」声明：同一 SQLite 库被多个进程共用时只依赖 SQLite 与
    // 文件系统原子性，没有跨进程互斥。这里固化这条退化行为。
    let tmp = TempDir::new("twolib");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "shared", "shared", "共享技能");
    let mut cfg = config(vec![root("agents", &agents, true, false)], 50);
    cfg.db = tmp.0.join("index.db");
    let first = Library::open(cfg.clone()).await.unwrap();
    first.scan_all().await.unwrap();
    let second = Library::open(cfg).await.unwrap();
    second.scan_all().await.unwrap();
    let uri = "skill://agents/shared/SKILL.md".to_string();
    let digest =
        rmcp::model::sha256_digest(fs::read(agents.join("shared/SKILL.md")).unwrap().as_slice());
    // 两个实例的乐观锁互不知情：并发写的结果取决于交错，但不变式成立——
    // 不会出现半截文件，失败只能是摘要冲突或数据库忙。
    let (a, b) = tokio::join!(
        write_skill_body(&first, &uri, "# A\n", &digest),
        write_skill_body(&second, &uri, "# B\n", &digest),
    );
    for result in [&a, &b] {
        if let Err(error) = result {
            assert!(
                matches!(error.code.as_str(), "digest_mismatch" | "db_error"),
                "只应是摘要冲突或数据库忙：{error}"
            );
        }
    }
    assert!(a.is_ok() || b.is_ok(), "至少一次写入应成功：{a:?} / {b:?}");
    let disk = fs::read_to_string(agents.join("shared/SKILL.md")).unwrap();
    assert!(
        disk.ends_with("# A\n") || disk.ends_with("# B\n"),
        "磁盘上是某一方的完整内容：{disk:?}"
    );
    let disk_digest = rmcp::model::sha256_digest(disk.as_bytes());
    for (label, lib) in [("first", &first), ("second", &second)] {
        lib.ensure_fresh().await.unwrap();
        let loaded = call_value(lib, "skill_load", json!({"name": "shared"})).await;
        assert_eq!(
            loaded["digest"], disk_digest,
            "{label} 实例刷新后要收敛到磁盘上的当前版本"
        );
    }

    // 拿陈旧摘要的写入被磁盘上的真实摘要拦住（摘要以磁盘为准，不看索引新鲜度）。
    let stale = write_skill_body(&second, &uri, "# C\n", &digest).await;
    let error = stale.expect_err("陈旧摘要应被拒");
    assert_eq!(error.code, "digest_mismatch");
    assert_eq!(
        error.details.expect("带 expected/actual")["actual"],
        disk_digest
    );
    assert_eq!(
        fs::read_to_string(agents.join("shared/SKILL.md")).unwrap(),
        disk,
        "被拒的写入不能改磁盘"
    );
}
