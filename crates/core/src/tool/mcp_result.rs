//! MCP 服务端的工具结果文本。
//!
//! 本项目各 MCP 服务（khala、skill）都用「工具结果里的结构化 JSON 文本」报错：
//! `CallToolResult::error` 里放一份 JSON，`error` 字段是稳定的错误码，客户端按
//! 错误码分支，人读 `message`。三件与具体服务无关的事收到这里，避免每个服务
//! 各写一份：
//!
//! - [`format_value`]：把 JSON 排成工具结果文本（缩进优先，失败退回紧凑写法）；
//! - [`deserialize_detail`]：从 rmcp 的参数反序列化错误里取出原始说明；
//! - [`normalize_deserialize_error`]：把 rmcp 的参数反序列化错误换回服务自己的
//!   错误码与 JSON 形状（各服务的错误码不同，由调用方给转换函数）。

use rmcp::model::{CallToolResponse, ContentBlock};
use serde_json::Value;

/// 把一个 JSON 值格式化成工具结果文本：优先缩进排版，失败时退回紧凑写法。
pub fn format_value(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// rmcp 的参数反序列化失败时附在工具结果里的说明；不是这类失败返回 `None`。
///
/// `#[tool]` 宏在参数反序列化失败时返回 `CallToolResult::error`，文本固定以
/// `failed to deserialize parameters: ` 开头；去掉前缀就是参数错误的说明。
pub fn deserialize_detail(response: &CallToolResponse) -> Option<String> {
    let CallToolResponse::Complete(result) = response else {
        return None;
    };
    if result.is_error != Some(true) {
        return None;
    }
    let text = result.content.first().and_then(ContentBlock::as_text)?;
    text.text
        .strip_prefix("failed to deserialize parameters: ")
        .map(str::to_string)
}

/// 把 rmcp 的参数反序列化错误换回服务自己的工具错误。
///
/// `make_error` 收到反序列化说明，返回包好该服务错误码与 JSON 形状的响应；
/// 响应不是参数反序列化失败时原样返回，不碰成功结果与其他错误。
pub fn normalize_deserialize_error(
    response: CallToolResponse,
    make_error: impl FnOnce(String) -> CallToolResponse,
) -> CallToolResponse {
    match deserialize_detail(&response) {
        Some(detail) => make_error(detail),
        None => response,
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::CallToolResult;
    use serde_json::json;

    use super::*;

    fn text_result(is_error: bool, text: &str) -> CallToolResponse {
        let content = vec![ContentBlock::text(text)];
        let result = if is_error {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        CallToolResponse::Complete(result)
    }

    fn first_text(response: &CallToolResponse) -> String {
        let CallToolResponse::Complete(result) = response else {
            panic!("期望 Complete 响应");
        };
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn 格式化内容按缩进排版() {
        let text = format_value(&json!({ "error": "bad_args", "message": "缺 goal" }));
        assert!(text.contains("\n"), "应当缩进排版: {text}");
        assert!(text.contains("\"error\": \"bad_args\""), "实际: {text}");
    }

    #[test]
    fn 只从参数反序列化错误里取说明() {
        let deserialize = text_result(
            true,
            "failed to deserialize parameters: missing field `goal`",
        );
        assert_eq!(
            deserialize_detail(&deserialize).as_deref(),
            Some("missing field `goal`")
        );

        // 其他工具错误与成功结果都不是参数反序列化错误。
        assert_eq!(deserialize_detail(&text_result(true, "boom")), None);
        assert_eq!(
            deserialize_detail(&text_result(false, "failed to deserialize parameters: x")),
            None
        );
    }

    #[test]
    fn 归一化只改写参数反序列化错误() {
        let replaced = normalize_deserialize_error(
            text_result(
                true,
                "failed to deserialize parameters: missing field `goal`",
            ),
            |detail| text_result(true, &format!("bad_args: {detail}")),
        );
        assert_eq!(first_text(&replaced), "bad_args: missing field `goal`");

        // 成功结果与其他错误保持原样。
        let ok = text_result(false, "{\n  \"ok\": true\n}");
        assert_eq!(
            first_text(&normalize_deserialize_error(ok, |_| unreachable!())),
            "{\n  \"ok\": true\n}"
        );
        let other = text_result(true, "boom");
        assert_eq!(
            first_text(&normalize_deserialize_error(other, |_| unreachable!())),
            "boom"
        );
    }
}
