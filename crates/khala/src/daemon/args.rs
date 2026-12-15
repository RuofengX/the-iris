//! MCP 工具参数解析小工具。

use rig_core::completion::Usage;
use serde_json::{Map, Value};

use super::error::OpError;

/// 可选字符串字段。
pub(crate) fn opt_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(OpError::BadArgs(format!("{key} 必须是字符串"))),
    }
}

/// 必填字符串字段。
pub(crate) fn arg_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, OpError> {
    opt_str(args, key)?.ok_or_else(|| OpError::BadArgs(format!("缺少字符串字段 {key}")))
}

/// 可选非负整数字段。
pub(crate) fn opt_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| OpError::BadArgs(format!("{key} 必须是非负整数"))),
    }
}

/// 必填非负整数字段。
pub(crate) fn arg_u64(args: &Map<String, Value>, key: &str) -> Result<u64, OpError> {
    opt_u64(args, key)?.ok_or_else(|| OpError::BadArgs(format!("缺少非负整数字段 {key}")))
}

/// 可选浮点字段。
pub(crate) fn opt_f64(args: &Map<String, Value>, key: &str) -> Result<Option<f64>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or_else(|| OpError::BadArgs(format!("{key} 必须是数字"))),
    }
}

/// 可选有符号整数字段。
pub(crate) fn opt_i64(args: &Map<String, Value>, key: &str) -> Result<Option<i64>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| OpError::BadArgs(format!("{key} 必须是整数"))),
    }
}

/// 可选字符串数组字段。
pub(crate) fn opt_string_list(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| OpError::BadArgs(format!("{key} 必须是字符串数组")))
            })
            .collect(),
        Some(_) => Err(OpError::BadArgs(format!("{key} 必须是字符串数组"))),
    }
}

/// 可选 JSON 数组字段。
pub(crate) fn opt_value_list(args: &Map<String, Value>, key: &str) -> Result<Vec<Value>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => Ok(values.clone()),
        Some(_) => Err(OpError::BadArgs(format!("{key} 必须是数组"))),
    }
}

/// 解析可选用量字段。
pub(crate) fn parse_usage(value: Option<&Value>) -> Result<Usage, OpError> {
    match value {
        None | Some(Value::Null) => Ok(Usage::default()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| OpError::BadArgs(format!("usage 不合法：{error}"))),
    }
}
