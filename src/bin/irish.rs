//! irish：终端里的编码助手，行为贴近 shell。
//!
//! 用法：
//! - `irish` 进交互界面。
//! - `irish 查看下磁盘用量` 直接跑一遍，回答边生成边打印。
//! - 默认不给模型系统外壳。要执行命令就加 `--allow-shell`。
//!
//! 配置在 `~/.config/iris/config.toml`，缺了会按默认值生成。
//! 对话文件写在 `~/.agents/chats/` 下，一条消息一行 JSON。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rig_core::DynModel;
use rig_core::completion::Message;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::streaming::{Item, PartKind, StreamEvent};
use rig_core::tool::DynamicTool;
use the_iris::config::{Config, expand_home};
use the_iris::prompt::build_prompt;
use the_iris::store::FileStore;
use the_iris::tool::{McpServer, Toolbox};
use the_iris::{Context, Inference};

/// 终端颜色。shell 程序用转义序列即可，不必引界面库。
const CYAN: &str = "\x1b[36m";
const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";

/// 命令行参数。
struct Args {
    allow_shell: bool,
    prompt: String,
}

/// 会话：模型、工具、提示词。交互与一次性执行共用。
struct Session {
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    system_prompt: String,
    temperature: Option<f64>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args();

    let config_path = config_path();
    let (config, created) = Config::load_or_create(&config_path)?;
    if created {
        eprintln!("已生成配置：{}", config_path.display());
    }

    let tools = build_tools(&config, args.allow_shell).await;
    let session = Session::build(&config, tools)?;

    let chats = config.chats_dir();
    std::fs::create_dir_all(&chats)?;
    let context = open_chat(&chats, &session.system_prompt).await?;

    if args.prompt.trim().is_empty() {
        interactive(context, session).await
    } else {
        one_shot(args.prompt, context, session).await
    }
}

/// 读命令行。`--` 之后的全部当作提示词。
fn parse_args() -> Args {
    let mut allow_shell = false;
    let mut words: Vec<String> = Vec::new();
    let mut literal = false;

    for argument in std::env::args().skip(1) {
        if literal {
            words.push(argument);
            continue;
        }
        match argument.as_str() {
            "--" => literal = true,
            "--allow-shell" => allow_shell = true,
            "-h" | "--help" => {
                println!(
                    "irish - 终端里的编码助手\n\n\
                     用法：\n  irish [--allow-shell] [提示词...]\n\n\
                     选项：\n  \
                     --allow-shell  给模型系统外壳工具。默认不给。\n  \
                     -h, --help     显示这段帮助。\n  \
                     -V, --version  显示版本。\n\n\
                     不带提示词就进交互界面。"
                );
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("irish {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => words.push(other.to_string()),
        }
    }

    Args {
        allow_shell,
        prompt: words.join(" "),
    }
}

/// 按配置组装工具。MCP 连不上只警告，不影响启动。
async fn build_tools(config: &Config, allow_shell: bool) -> Vec<DynamicTool> {
    let mut toolbox = Toolbox::new();
    if allow_shell {
        toolbox = toolbox.shell();
    }

    for server in &config.mcp.servers {
        let name = server.name.clone();
        let prefix = server.prefix_tools;
        match McpServer::connect(server.clone()).await {
            Ok(connection) => match connection.tools(prefix).await {
                Ok(tools) => {
                    let count = tools.len();
                    toolbox = toolbox.extend(tools);
                    eprintln!("MCP {name}：接入 {count} 个工具");
                }
                Err(error) => eprintln!("警告：MCP {name} 取工具失败：{error}"),
            },
            Err(error) => eprintln!("警告：MCP {name} 连不上：{error}"),
        }
    }

    let tools = toolbox.into_tools();
    if tools.is_empty() {
        eprintln!("提示：这次没有可用工具。加 --allow-shell 可启用系统外壳。");
    }
    tools
}

impl Session {
    fn build(config: &Config, tools: Vec<DynamicTool>) -> Result<Self, Box<dyn std::error::Error>> {
        if config.provider.model.trim().is_empty() {
            return Err(format!(
                "配置里没有模型名。请编辑 {} 的 provider.model。",
                config_path().display()
            )
            .into());
        }

        let key = config
            .api_key()
            .ok_or_else(|| format!("缺少密钥。请设置环境变量 {}。", config.provider.api_key_env))?;

        let mut openai = OpenAIConfig::new(key);
        if let Some(base_url) = config.provider.base_url.as_deref() {
            openai = openai.with_base_url(base_url.to_string());
        }
        let provider = openai.client();
        let model: DynModel<Completion> =
            provider.completion(config.provider.model.clone()).erase();

        // 手写的提示词优先，留空就按这次真正的工具生成。
        let system_prompt = config
            .system_prompt()
            .map(str::to_string)
            .unwrap_or_else(|| build_prompt(&tools));

        Ok(Self {
            model,
            tools,
            system_prompt,
            temperature: config.agent.temperature,
        })
    }

    fn inference(&self, context: Context<FileStore>) -> Inference<FileStore> {
        let mut inference =
            Inference::new(self.model.clone(), context).with_tools(self.tools.clone());
        if let Some(temperature) = self.temperature {
            inference = inference.with_temperature(temperature);
        }
        inference
    }
}

/// 配置路径。遵循 XDG，缺省 `~/.config/iris/config.toml`。
fn config_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("iris").join("config.toml");
    }
    expand_home("~/.config/iris/config.toml")
}

/// 新开一个对话文件，并写入系统提示词。
async fn open_chat(
    chats: &Path,
    system_prompt: &str,
) -> Result<Context<FileStore>, Box<dyn std::error::Error>> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let path = chats.join(format!("chat-{stamp}.jsonl"));

    let mut context = Context::<FileStore>::open(&path).await?;
    if context.is_empty() {
        context
            .push(Message::system(system_prompt.to_string()))
            .await;
    }
    Ok(context)
}

/// 交互模式：像 shell 一样一行一问，回答直接打进终端。
///
/// 不做全屏界面，也不自己管光标。输入交给终端自己回显与编辑，
/// 输出顺序就是打印顺序，翻页与复制都用终端原生能力。
async fn interactive(
    mut context: Context<FileStore>,
    session: Session,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stdout = std::io::stdout();
    let tools = session.tools.len();

    loop {
        write!(stdout, "{CYAN}❯{RESET} ")?;
        stdout.flush()?;

        let line = tokio::select! {
            line = read_line() => line,
            _ = tokio::signal::ctrl_c() => {
                println!();
                continue;
            }
        };
        let Some(line) = line else {
            break;
        };

        let prompt = line.trim().to_string();
        if prompt.is_empty() {
            continue;
        }
        if matches!(prompt.as_str(), "exit" | "quit") {
            break;
        }

        context.push(Message::user(prompt)).await;
        let mut inference = session.inference(context);

        write!(stdout, "{DIM}⠋ 思考中{RESET}")?;
        stdout.flush()?;
        let mut streaming = false;

        let result = tokio::select! {
            result = inference.run_streaming(|item| {
                if let Item::Event(StreamEvent::Text { text, .. }) = item {
                    if !streaming {
                        // 擦掉等待提示，回答就直接接在后面。
                        print!("\r\x1b[K");
                        streaming = true;
                    }
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                } else if let Item::Event(StreamEvent::Start {
                    kind: PartKind::ToolCall,
                    name: Some(name),
                    ..
                }) = item
                {
                    if streaming {
                        println!();
                        streaming = false;
                    }
                    println!("{CYAN}⏺{RESET} {name}");
                }
            }) => Some(result),
            _ = tokio::signal::ctrl_c() => {
                println!("{DIM}已中断{RESET}");
                None
            }
        };

        if streaming || result.is_some() {
            println!();
        }
        match result {
            Some(Ok(_)) => {}
            Some(Err(error)) => println!("{error}"),
            None => {}
        }

        context = inference.into_context();
        let _ = tools;
    }

    Ok(())
}

/// 读一行。终端处于常规模式，行编辑由终端负责。
async fn read_line() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(line),
            Err(_) => None,
        }
    })
    .await
    .ok()
    .flatten()
}

/// 一次性执行：边收边打印。
async fn one_shot(
    prompt: String,
    context: Context<FileStore>,
    session: Session,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut inference = session.inference(context);
    inference.context_mut().push(Message::user(prompt)).await;

    let mut wrote = false;
    let run = inference
        .run_streaming(|item| {
            if let Item::Event(StreamEvent::Text { text, .. }) = item {
                print!("{text}");
                let _ = std::io::stdout().flush();
                wrote = true;
            }
        })
        .await?;

    if wrote {
        println!();
    } else {
        eprintln!("这次推理没有给出回答：{:?}", run.end);
    }
    Ok(())
}
