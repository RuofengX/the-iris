//! 系统提示词：按这次真正交给模型的工具生成。
//!
//! 提示词不写死工具清单。工具增减之后，模型看到的描述自动跟着变。

use rig_core::tool::DynamicTool;

/// 组装提示词。
pub fn build_prompt(tools: &[DynamicTool]) -> String {
    let mut text =
        String::from("你是一个运行在 iris 里的编码助手，负责查看文件、执行命令、修改代码。\n");

    if tools.is_empty() {
        text.push_str(
            "\n这次没有可用工具。你只能依据已有信息回答；需要执行命令或读文件时，直接说明缺什么。\n",
        );
    } else {
        text.push_str("\n可用工具：\n");
        for tool in tools {
            let definition = tool.definition();
            text.push_str(&format!(
                "- {}: {}\n",
                definition.name,
                summary(&definition.description)
            ));
        }
    }

    text.push_str(
        "\n规则：\n\
         - 回答保持简短。\n\
         - 涉及文件时写清路径。\n\
         - 需要看目录、磁盘、进程时先调用工具，不要猜。\n\
         - 一次工具调用只做一件事，读清结果再决定下一步。\n",
    );

    if tools.iter().any(|tool| tool.name().as_str() == "shell") {
        text.push_str(
            "- shell 的 mode 默认是 background，action=run 启动后立刻返回；需要等结果时才用 foreground（带超时），\
             之后用 output、send、kill 操作会话。\n",
        );
    }

    text
}

/// 描述只取第一行，过长的截断，避免提示词被占满。
fn summary(description: &str) -> String {
    let first = description.lines().next().unwrap_or_default().trim();
    let mut text: String = first.chars().take(200).collect();
    if text.chars().count() < first.chars().count() {
        text.push('…');
    }
    if text.is_empty() {
        "（无描述）".to_string()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use iris_core::tool::ShellTool;

    fn adder() -> DynamicTool {
        DynamicTool::new(
            rig_core::completion::message::ToolName::new("adder").unwrap(),
            "把两个数加起来\n第二行不该出现",
            json!({"type": "object"}),
            |_arguments: serde_json::Value| {
                Box::pin(async move { Ok(rig_core::tool::ToolOutput::text("ok")) })
            },
        )
    }

    #[test]
    fn 没有工具时说明清楚() {
        let text = build_prompt(&[]);
        assert!(text.contains("没有可用工具"));
        assert!(!text.contains("可用工具："));
    }

    #[test]
    fn 列出的工具与实际一致() {
        let shell = ShellTool::new();
        let tools = vec![shell.tool(), adder()];
        let text = build_prompt(&tools);

        assert!(text.contains("- shell:"));
        assert!(text.contains("- adder: 把两个数加起来"));
        assert!(!text.contains("第二行不该出现"));
        assert!(text.contains("background"));
    }

    #[test]
    fn 没有外壳时不提外壳规则() {
        let text = build_prompt(&[adder()]);
        assert!(!text.contains("foreground"));
        assert!(!text.contains("shell 的 mode"));
    }
}
