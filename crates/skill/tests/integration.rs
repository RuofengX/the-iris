//! 技能库集成测试：多根扫描、工具面、写入流程、MCP 传输。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use base64::Engine as _;
use rmcp::ClientHandler;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, GetSkillRequestParams,
    Implementation, PaginatedRequestParams, ReadResourceDirectoryRequestParams,
    ReadResourceRequestParams, ResourceContents, SkillResources,
};
use rmcp::service::{NotificationContext, RunningService, ServiceExt};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{RoleClient, RoleServer};
use serde_json::{Value, json};
use skill::Library;
use skill::config::{Config, Root};
use skill::daemon::SkillHandler;
use skill::model::ToolError;
use skill::tools::{self, ToolSurface};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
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

fn config(roots: Vec<Root>, max_read_bytes: u64, page_size: usize) -> Config {
    Config {
        socket: PathBuf::from("/tmp/the-iris-skill-unused.sock"),
        socket_mode: "0660".to_string(),
        socket_dir: String::new(),
        socket_group: String::new(),
        db: PathBuf::from("/tmp/the-iris-skill-unused.db"),
        include_nested: false,
        cache_ttl_ms: 5_000,
        page_size,
        max_read_bytes,
        max_response_bytes: 8 * 1024 * 1024,
        max_scan_depth: 8,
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

async fn call_value(lib: &Library, tool: &str, args: Value) -> Value {
    let map = args.as_object().cloned().unwrap_or_default();
    match tools::call(lib, tool, &map).await {
        Ok(output) => output.value,
        Err(error) => panic!("工具 {tool} 失败：{error}；details={:?}", error.details),
    }
}

async fn call_error(lib: &Library, tool: &str, args: Value) -> ToolError {
    let map = args.as_object().cloned().unwrap_or_default();
    match tools::call(lib, tool, &map).await {
        Ok(output) => panic!("工具 {tool} 应失败却成功：{}", output.value),
        Err(error) => error,
    }
}

async fn connect_mcp(
    lib: Arc<Library>,
) -> (
    RunningService<RoleClient, ClientConfig>,
    tokio::task::JoinHandle<()>,
) {
    connect_mcp_handler(SkillHandler::new(lib)).await
}

async fn connect_mcp_handler(
    handler: SkillHandler,
) -> (
    RunningService<RoleClient, ClientConfig>,
    tokio::task::JoinHandle<()>,
) {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let transport = AsyncRwTransport::<RoleServer, _, _>::new(server_read, server_write);
    let server = tokio::spawn(async move {
        let running = handler.serve(transport).await.expect("服务端握手失败");
        let _ = running.waiting().await;
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    let transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    let client = client.serve(transport).await.expect("客户端握手失败");
    (client, server)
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
        4 * 1024,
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
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 4096, 50)).await;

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
        4096,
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
async fn skill_read_文本_二进制_安全与大小限制() {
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

    let lib = make_library(config(vec![root("agents", &agents, true, false)], 128, 50)).await;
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
    let too_large = call_error(&lib, "skill_read", json!({"uri": uri, "path": "big.bin"})).await;
    assert_eq!(too_large.code, "too_large");
    assert_eq!(too_large.details.as_ref().unwrap()["limit"], 128);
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
        4096,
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
async fn 写入大小限制() {
    let tmp = TempDir::new("writelimit");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "small", "small", "小技能");
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 256, 50)).await;

    let big_body = "x".repeat(400);
    let error = call_error(
        &lib,
        "skill_create",
        json!({"name": "too-big", "description": "大", "body": big_body}),
    )
    .await;
    assert_eq!(error.code, "too_large");
    assert!(!agents.join("too-big").exists());

    let loaded = call_value(&lib, "skill_load", json!({"name": "small"})).await;
    let digest = loaded["digest"].as_str().unwrap();
    let error = call_error(
        &lib,
        "skill_write",
        json!({"uri": loaded["uri"], "body": big_body, "expected_digest": digest}),
    )
    .await;
    assert_eq!(error.code, "too_large");

    let error = call_error(
        &lib,
        "skill_write_file",
        json!({"uri": loaded["uri"], "path": "big.bin", "content": big_body}),
    )
    .await;
    assert_eq!(error.code, "too_large");
    assert!(!agents.join("small/big.bin").exists());
}

#[tokio::test]
async fn 外部修改通过_mtime_刷新索引() {
    let tmp = TempDir::new("refresh");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "fresh", "fresh", "旧描述");
    let lib = make_library(config(vec![root("agents", &agents, true, false)], 4096, 50)).await;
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

#[tokio::test]
async fn mcp_duplex_技能扩展与工具面() {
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
    let lib =
        Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 4096, 50)).await);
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
    let cfg = config(vec![root("agents", &agents, true, false)], 4096, 50);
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
async fn mcp_duplex_分页() {
    let tmp = TempDir::new("page");
    let agents = tmp.0.join("agents");
    write_simple_skill(&agents, "one", "one", "一");
    write_simple_skill(&agents, "two", "two", "二");
    let lib =
        Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 4096, 1)).await);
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
    let mut cfg = config(vec![root("agents", &agents, true, false)], 4096, 50);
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
    let lib =
        Arc::new(make_library(config(vec![root("agents", &agents, true, false)], 4096, 50)).await);
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let transport = AsyncRwTransport::<RoleServer, _, _>::new(server_read, server_write);
    let handler = SkillHandler::new(lib);
    let server = tokio::spawn(async move {
        let running = handler.serve(transport).await.expect("服务端握手失败");
        let _ = running.waiting().await;
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    let transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
    let notified = Arc::new(AtomicBool::new(false));
    let client_handler = NotifyClient {
        config: ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        ),
        notified: notified.clone(),
    };
    let client = client_handler
        .serve(transport)
        .await
        .expect("客户端握手失败");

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
