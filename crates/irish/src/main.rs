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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iris_core::config::{Config, expand_home};
use iris_core::store::SessionStore;
use iris_core::tool::{McpServer, Toolbox};
use iris_core::{Context, Inference};
use irish::prompt::build_prompt;
use rig_core::DynModel;
use rig_core::completion::Message;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::streaming::{Item, StreamEvent};
use rig_core::tool::DynamicTool;

/// 命令行参数。
#[derive(clap::Parser)]
#[command(
    name = "irish",
    version,
    about = "终端里的编码助手，行为贴近 shell",
    after_help = "不带提示词就进交互界面。"
)]
struct Args {
    /// 给模型系统外壳工具。默认不给。
    #[arg(long)]
    allow_shell: bool,

    /// 跑一次就打印，不进交互界面。必须同时给提示词。
    #[arg(long, short = 'p')]
    print: bool,

    /// 提示词。进交互界面时作为第一句提问。
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    prompt: Vec<String>,
}

impl Args {
    /// 提示词的整句形式。
    fn prompt(&self) -> String {
        self.prompt.join(" ")
    }
}

/// 会话：模型、工具、提示词。交互与一次性执行共用。
struct Session {
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    system_prompt: String,
    temperature: Option<f64>,
    /// 模型的上下文窗口，单位 token。
    window: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = <Args as clap::Parser>::parse();

    let config_path = config_path();
    let (config, created) = Config::load_or_create(&config_path)?;
    if created {
        eprintln!("已生成配置：{}", config_path.display());
    }

    let tools = build_tools(&config, args.allow_shell).await;
    let session = Session::build(&config, tools)?;

    let chats = config.chats_dir();
    std::fs::create_dir_all(&chats)?;
    let (store, session_name, context) = open_chat(&chats, &session.system_prompt).await?;

    if args.print {
        let prompt = args.prompt();
        if prompt.trim().is_empty() {
            return Err("--print 需要提示词。例如 irish --print 看下磁盘".into());
        }
        one_shot(prompt, context, session, store, session_name).await
    } else {
        let window = session.window;
        let initial = Some(args.prompt()).filter(|text| !text.trim().is_empty());
        let retry = irish::tui::Retry {
            attempts: config.agent.retries,
            backoff: Duration::from_secs(config.agent.backoff_secs),
        };
        irish::tui::run(
            context,
            &config.provider.model,
            window,
            retry,
            initial,
            store,
            session_name,
            |context| session.inference(context),
        )
        .await
    }
}

/// 读命令行。`--` 之后的全部当作提示词。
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

        // 窗口只用于界面显示 token 进度；模型目录里没有记录时不显示窗口。
        let window = model
            .spec()
            .and_then(|spec| spec.context_window)
            .map(u64::from)
            .unwrap_or(0);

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
            window,
        })
    }

    fn inference(&self, context: Context) -> Inference {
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

/// 新开一个对话会话，并写入系统提示词。
///
/// 对话存在 chats_dir 下的 `irish.db`（SQLite 会话存储），每次启动新会话名，
/// 与以前每次新建一个聊天文件的行为一致。
async fn open_chat(
    chats: &Path,
    system_prompt: &str,
) -> Result<(SessionStore, String, Context), Box<dyn std::error::Error>> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let name = format!("chat-{stamp}");
    let store = SessionStore::open(chats.join("irish.db")).await?;
    let mut context = store.load(&name).await?;
    if context.is_empty() {
        context
            .push(Message::system(system_prompt.to_string()))
            .await;
        store.save(&name, &context).await?;
    }
    Ok((store, name, context))
}

/// 一次性执行：边收边打印，结束后保存会话。
async fn one_shot(
    prompt: String,
    context: Context,
    session: Session,
    store: SessionStore,
    session_name: String,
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
    store.save(&session_name, inference.context()).await?;

    if wrote {
        println!();
    } else {
        eprintln!("这次推理没有给出回答：{:?}", run.end);
    }
    Ok(())
}
