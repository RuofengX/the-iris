use iris_core::Context;
use rig_core::completion::Message;

#[tokio::main]
async fn main() {
    let mut context = Context::new();
    context.push(Message::system("用中文简短回答。")).await;
    context.push(Message::user("你好")).await;

    let text = context.text();
    println!("{text}");

    let again = Context::parse(text).expect("自己写出的文本应当能解析");
    println!("消息条数: {}", again.len());
}
