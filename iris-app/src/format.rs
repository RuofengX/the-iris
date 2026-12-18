//! 界面展示用的文本格式化小工具。

use serde_json::Value;

/// 按字符数截断，超出加省略号。
pub fn truncate(text: &str, max_chars: usize) -> String {
    let mut output = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max_chars {
            output.push('…');
            return output;
        }
        output.push(ch);
    }
    output
}

/// 图状态的中文名。
pub fn graph_status_label(status: &str) -> &'static str {
    match status {
        "open" | "" => "进行中",
        "finished" => "已结束",
        _ => "未知",
    }
}

/// 节点状态的中文名。
pub fn node_status_label(status: &str) -> &'static str {
    match status {
        "pending" | "" => "待执行",
        "running" => "运行中",
        "done" => "已完成",
        "failed" => "失败",
        "cancelled" => "已取消",
        "superseded" => "已取代",
        "interrupted" => "被中断",
        _ => "未知",
    }
}

/// 方法状态的中文名。
pub fn method_status_label(status: &str) -> &'static str {
    match status {
        "draft" | "" => "草稿",
        "active" => "启用",
        "retired" => "已退役",
        "superseded" => "已被取代",
        _ => "未知",
    }
}

/// 角色中文名。
pub fn role_label(role: &str) -> &'static str {
    match role {
        "planner" => "规划者",
        "scout" => "侦察者",
        "worker" => "工作者",
        "deliverer" => "交付者",
        "system" => "系统",
        _ => "其他",
    }
}

/// 把 JSON 值格式化成可读文本（用于详情面板）。
pub fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// 图 id 只显示前 8 位（完整的图 id 是秘密凭据，不要随手展开到截图里）。
pub fn short_id(id: &str) -> String {
    if id.chars().count() > 8 {
        format!("{}…", id.chars().take(8).collect::<String>())
    } else {
        id.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 截断与状态标签() {
        assert_eq!(truncate("abcdef", 3), "abc…");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(node_status_label("done"), "已完成");
        assert_eq!(graph_status_label("finished"), "已结束");
        assert_eq!(short_id("0123456789abcdef"), "01234567…");
    }
}
