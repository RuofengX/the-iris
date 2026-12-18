//! MCP 工具调用的共享小工具：连端点、取文本、把错误信封变成人读文本。

use serde_json::Value;

use crate::connection::Endpoint;

/// 把 `CallToolResult` 里的全部文本块拼起来（khala/boxes 的成功结果都是 JSON 文本）。
pub fn tool_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            rmcp::model::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把工具错误文本折成短消息：khala 是 `{"error","message"}` 信封，其余原样。
///
/// 同时用于用户可见的错误与界面提示，因此不把整个 JSON 块直接扔给用户。
pub fn format_tool_error(text: &str) -> String {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(message) = value.get("message").and_then(Value::as_str)
    {
        let code = value.get("error").and_then(Value::as_str).unwrap_or("");
        return if code.is_empty() {
            message.to_string()
        } else {
            format!("{message}（{code}）")
        };
    }
    trimmed.to_string()
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut output = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max_chars {
            output.push('…');
            break;
        }
        output.push(ch);
    }
    output
}

/// 按端点配置连一个 MCP 服务器（复用 `core::McpServer` 的握手/超时/传输）。
pub async fn connect_named(name: &str, endpoint: &Endpoint) -> Result<core::McpServer, String> {
    let config = core::McpConfig {
        name: name.to_string(),
        url: Some(endpoint.url.clone()),
        authorization: endpoint.authorization(),
        timeout_secs: None,
        ..core::McpConfig::default()
    };
    core::McpServer::connect(config)
        .await
        .map_err(|error| format!("连接 {name} 端点 {} 失败：{error}", endpoint.url))
}

/// 调用一个 MCP 工具并返回原始文本；工具报告错误时返回 `Err`（已格式化）。
pub async fn call_raw(
    server: &core::McpServer,
    tool: &str,
    arguments: Value,
) -> Result<String, String> {
    let result = server
        .call_tool(tool, arguments)
        .await
        .map_err(|error| format!("调用 MCP 工具 {tool} 失败：{error}"))?;
    let text = tool_text(&result);
    if result.is_error == Some(true) {
        Err(format_tool_error(&text))
    } else {
        Ok(text)
    }
}

/// 调用一个以 JSON 文本返回结果的 MCP 工具。
pub async fn call_json(
    server: &core::McpServer,
    tool: &str,
    arguments: Value,
) -> Result<Value, String> {
    let text = call_raw(server, tool, arguments).await?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(trimmed).map_err(|error| {
        format!(
            "工具 {tool} 返回的不是合法 JSON：{error}；原文：{}",
            truncate(trimmed, 300)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 错误信封变成短消息() {
        assert_eq!(
            format_tool_error(r#"{"error":"rev_conflict","message":"版本冲突"}"#),
            "版本冲突（rev_conflict）"
        );
        assert_eq!(format_tool_error("普通错误"), "普通错误");
        assert_eq!(format_tool_error(r#"{"message":"只有说明"}"#), "只有说明");
    }
}
