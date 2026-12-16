//! MCP 工具参数解析小工具。

use rig_core::completion::Usage;
use serde_json::{Map, Value};

use super::error::OpError;

/// 解析可选用量对象（字段形状已由参数结构体校验为对象）。
pub(crate) fn parse_usage(value: Option<&Map<String, Value>>) -> Result<Usage, OpError> {
    match value {
        None => Ok(Usage::default()),
        Some(map) => serde_json::from_value(Value::Object(map.clone()))
            .map_err(|error| OpError::BadArgs(format!("usage 不合法：{error}"))),
    }
}
