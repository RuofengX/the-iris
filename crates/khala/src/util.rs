//! 小工具：随机秘密令牌。

use rand::RngCore;
use rand::rngs::OsRng;

/// 生成 `bytes` 字节的 OS 随机数，用小写十六进制表示。
///
/// 用于秘密图 id 与节点作用域凭据：结果不可枚举、可放进文件名与
/// `valid_id` 允许的字符集。
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 生成一个秘密图 id：16 字节随机数，32 个十六进制字符。
pub fn secret_graph_id() -> String {
    random_hex(16)
}

/// 生成一个节点尝试凭据令牌：16 字节随机数，32 个十六进制字符。
pub fn attempt_token() -> String {
    random_hex(16)
}
