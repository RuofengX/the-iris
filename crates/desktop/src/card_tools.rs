//! 卡片管理工具（`card_*`）：走本机回环 infer HTTP `/infer/cards...`。
//!
//! 全部返回给模型的卡片 JSON 都经过 `infer::redact_card_spec`（把所有 MCP
//! `authorization` 与敏感请求头替换成 `***`），防止模型拿到内部 token 去直连
//! `/infer` 或 `/api/mcp`。`card_delete` 删 `iris` 在工具内直接报错拒绝。

use std::sync::Arc;

use serde_json::{Value, json};

use crate::state::HostState;

/// `card_*` 工具入口。
pub async fn call_card(
    state: &Arc<HostState>,
    name: &str,
    input: &Value,
) -> Result<String, String> {
    let client = reqwest::Client::new();
    let base = format!("{}/infer/cards", state.base_url);
    let token = state.infer_token.clone();
    match name {
        "card_list" => {
            let response = client
                .get(&base)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|error| format!("连 infer 失败：{error}"))?;
            let text = response.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let items = parsed.as_array().cloned().unwrap_or_default();
            let include_mcp = input
                .get("include_mcp")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut cards = Vec::new();
            for item in items {
                let Ok(spec) = serde_json::from_value::<infer::config::InferAgent>(item) else {
                    continue;
                };
                let mut redacted = infer::redact_card_spec(&spec);
                if !include_mcp {
                    redacted.mcp = Vec::new();
                }
                cards.push(redacted);
            }
            Ok(serde_json::to_string(&json!({"cards": cards})).unwrap_or_default())
        }
        "card_get" => {
            let id = input.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if id.is_empty() {
                return Err("id 不能为空".to_string());
            }
            let response = client
                .get(format!("{base}/{id}"))
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|error| format!("连 infer 失败：{error}"))?;
            if !response.status().is_success() {
                return Err(format!("卡片不存在：{id}"));
            }
            let value: Value = response
                .json()
                .await
                .map_err(|error| format!("解析卡片失败：{error}"))?;
            redact_value(&value)
        }
        "card_create" => {
            let mut spec = input.clone();
            // `default` 恒为 false：显式传 true 报错。
            if spec.get("default").and_then(Value::as_bool) == Some(true) {
                return Err("不能创建 default=true 的卡片（只有默认卡 iris 是默认）".to_string());
            }
            if let Some(object) = spec.as_object_mut() {
                object.insert("default".to_string(), Value::Bool(false));
            }
            let response = client
                .post(&base)
                .bearer_auth(&token)
                .json(&spec)
                .send()
                .await
                .map_err(|error| format!("连 infer 失败：{error}"))?;
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!("建卡失败：{text}"));
            }
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            redact_value(&value)
        }
        "card_update" => {
            let id = input.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if id.is_empty() {
                return Err("id 不能为空".to_string());
            }
            let patch = input.get("patch").cloned().unwrap_or(json!({}));
            let mut body = json!({"patch": patch});
            if let Some(revision) = input.get("revision").and_then(Value::as_u64) {
                body["expected_revision"] = json!(revision);
            }
            let response = client
                .patch(format!("{base}/{id}"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .map_err(|error| format!("连 infer 失败：{error}"))?;
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!("改卡失败：{text}"));
            }
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            redact_value(&value)
        }
        "card_delete" => {
            let id = input.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if id.is_empty() {
                return Err("id 不能为空".to_string());
            }
            if id == "iris" {
                return Err("默认卡 iris 不可删除".to_string());
            }
            let response = client
                .delete(format!("{base}/{id}"))
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|error| format!("连 infer 失败：{error}"))?;
            if !response.status().is_success() {
                let text = response.text().await.unwrap_or_default();
                return Err(format!("删卡失败：{text}"));
            }
            Ok(json!({"deleted": id}).to_string())
        }
        other => Err(format!("未知的卡片工具：{other}")),
    }
}

/// 把卡片 JSON 里的 MCP 敏感值抹掉（失败时退为通用扫描）。
fn redact_value(value: &Value) -> Result<String, String> {
    if let Ok(spec) = serde_json::from_value::<infer::config::InferAgent>(value.clone()) {
        let redacted = infer::redact_card_spec(&spec);
        return serde_json::to_string(&redacted).map_err(|error| error.to_string());
    }
    let mut cloned = value.clone();
    redact_headers(&mut cloned);
    serde_json::to_string(&cloned).map_err(|error| error.to_string())
}

/// 递归把 `authorization` 字段值换成 `***`。
fn redact_headers(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, slot) in map.iter_mut() {
                if key.eq_ignore_ascii_case("authorization") {
                    *slot = Value::String("***".to_string());
                } else {
                    redact_headers(slot);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_headers(item);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::redact_value;
    use serde_json::json;

    #[test]
    fn redacted_card_json_never_leaks_authorization() {
        let value = json!({
            "id": "iris",
            "name": "Iris",
            "mcp": [{
                "name": "host",
                "url": "http://127.0.0.1:1/api/mcp",
                "authorization": "Bearer super-secret-scope-token",
                "headers": {"X-Api-Key": "also-secret"},
            }],
        });
        let text = redact_value(&value).expect("脱敏序列化");
        assert!(
            !text.contains("super-secret-scope-token"),
            "不能输出 token 明文：{text}"
        );
        assert!(text.contains("***"), "应替换为 ***：{text}");
    }

    /// 测试用 boxes 服务：拿 `/bin/true` 当引擎命令，不连真实引擎。
    async fn stub_boxes_service(dir: &std::path::Path) -> std::sync::Arc<boxes::service::Service> {
        let backend = boxes::backend::cli::CliBackend::connect(
            vec!["/bin/true".to_string()],
            5,
            boxes::backend::EngineChoice::Podman,
        )
        .await
        .expect("stub cli backend");
        let backend: std::sync::Arc<dyn boxes::backend::ContainerBackend> =
            std::sync::Arc::new(backend);
        let config = boxes::config::Config {
            workspace_root: dir.join("boxes-ws").display().to_string(),
            ..Default::default()
        };
        std::sync::Arc::new(boxes::service::Service::new(config, backend).expect("boxes service"))
    }

    #[tokio::test]
    async fn card_delete_rejects_default_card_iris() {
        // 不需要真的连 infer：删 iris 在工具内就拒绝。
        let dir = std::env::temp_dir().join(format!("iris-card-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let service = stub_boxes_service(&dir).await;
        let state = iris_app_state(&dir, service);
        let err = crate::card_tools::call_card(&state, "card_delete", &json!({"id": "iris"}))
            .await
            .expect_err("删 iris 必须报错");
        assert!(err.contains("iris"), "错误文本要提到 iris：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn iris_app_state(
        dir: &std::path::Path,
        boxes_service: std::sync::Arc<boxes::service::Service>,
    ) -> std::sync::Arc<crate::state::HostState> {
        crate::state::HostState::new(
            dir.to_path_buf(),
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
        )
    }
}
