use rig_core::completion::Message;
use the_iris::Context;

fn main() {
    let mut context = Context::new();
    context.push(Message::system("用中文简短回答。"));
    context.push(Message::user("你好"));

    println!("{}", context.text());

    let again = Context::parse(context.text()).expect("自己写出的文本应当能解析");
    println!("消息条数: {}", again.len());
}
