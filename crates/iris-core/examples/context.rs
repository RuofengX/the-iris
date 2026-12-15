use iris_core::{Context, SessionStore};
use rig_core::completion::Message;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut context = Context::new();
    context.push(Message::system("用中文简短回答。")).await;
    context.push(Message::user("你好")).await;
    println!("消息条数: {}", context.len());

    // 落盘走 rig-memory + rig-sqlite 的会话存储。
    let path = std::env::temp_dir().join("the-iris-context-example.db");
    let _ = tokio::fs::remove_file(&path).await;
    let store = SessionStore::open(&path).await?;
    store.save("demo", &context).await?;
    let loaded = store.load("demo").await?;
    println!("读回消息条数: {}", loaded.len());
    let _ = tokio::fs::remove_file(&path).await;
    Ok(())
}
