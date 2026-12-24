//! 配对协议的线格式密码学原语（PRD 5.3 / 5.4）。
//!
//! 所有编码约定集中在这里，两端字节级一致：规范 JSON（`BTreeMap` + `serde_json::to_vec`）、
//! STANDARD base64 带填充、小写 hex、ChaCha20-Poly1305 固定 nonce 与 AAD 布局、
//! HKDF-SHA256 / HMAC-SHA256、Ed25519 `verify_strict`、SPAKE2 与 X25519 封装。

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use zeroize::Zeroize;

/// 规范 JSON 的键值表类型。
pub type Transcript = BTreeMap<String, serde_json::Value>;

/// 密码学编解码失败（不携带细节，避免 oracle）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CryptoError;

impl std::fmt::Display for CryptoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("密码学编解码或校验失败")
    }
}

impl std::error::Error for CryptoError {}

/// PIN 模式 K_mac 的 HKDF info。
pub const INFO_PAIR_MAC: &[u8] = b"iris-pair-mac-v1";
/// PIN 模式 K_enc 的 HKDF info。
pub const INFO_PAIR_ENC: &[u8] = b"iris-pair-enc-v1";
/// open 模式 K_enc 的 HKDF info。
pub const INFO_OPEN_ENC: &[u8] = b"iris-open-pair-enc-v1";
/// A 侧 PIN 确认码的 HMAC 标签。
pub const LABEL_CONFIRM_A: &[u8] = b"initiator-confirm";
/// B 侧 PIN 确认码的 HMAC 标签。
pub const LABEL_CONFIRM_B: &[u8] = b"responder-confirm";
/// A 侧 PIN 签名消息前缀。
pub const SIG_PIN_A: &[u8] = b"iris-pair-pin-sig-a-v1";
/// B 侧 PIN 签名消息前缀。
pub const SIG_PIN_B: &[u8] = b"iris-pair-pin-sig-b-v1";
/// A 侧 open 签名消息前缀。
pub const SIG_OPEN_A: &[u8] = b"iris-pair-open-sig-a-v1";
/// B 侧 open 签名消息前缀。
pub const SIG_OPEN_B: &[u8] = b"iris-pair-open-sig-b-v1";

/// `enc_token_a`（A→B 请求）的 AEAD 方向字节。
pub const DIR_A_TO_B: u8 = 0x01;
/// `enc_token_b`（B→A 响应）的 AEAD 方向字节。
pub const DIR_B_TO_A: u8 = 0x02;

/// SHA-256 原始 32 字节摘要。
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// 规范 JSON 序列化：`BTreeMap` 键字典序，无多余空白。
pub fn canonical_json(map: &Transcript) -> Vec<u8> {
    serde_json::to_vec(map).expect("规范 JSON 序列化不会失败")
}

/// transcript 的 15 键对象（PIN 与 open 共用字段名，只换两个键）。
#[allow(clippy::too_many_arguments)]
pub fn build_transcript(
    mode: &str,
    pair_id: &str,
    public_base_a: &str,
    public_base_b: &str,
    name_a: &str,
    name_b: &str,
    identity_pubkey_a: &str,
    identity_pubkey_b: &str,
    nonce_a: &str,
    nonce_b: &str,
    tls_fp_a: &str,
    tls_fp_b: &str,
    last_key_a: (&str, &str),
    last_key_b: (&str, &str),
) -> Transcript {
    let mut map = Transcript::new();
    map.insert("v".into(), serde_json::Value::from(1));
    map.insert("mode".into(), serde_json::Value::from(mode));
    map.insert("pair_id".into(), serde_json::Value::from(pair_id));
    map.insert(
        "public_base_a".into(),
        serde_json::Value::from(public_base_a),
    );
    map.insert(
        "public_base_b".into(),
        serde_json::Value::from(public_base_b),
    );
    map.insert("name_a".into(), serde_json::Value::from(name_a));
    map.insert("name_b".into(), serde_json::Value::from(name_b));
    map.insert(
        "identity_pubkey_a".into(),
        serde_json::Value::from(identity_pubkey_a),
    );
    map.insert(
        "identity_pubkey_b".into(),
        serde_json::Value::from(identity_pubkey_b),
    );
    map.insert("nonce_a".into(), serde_json::Value::from(nonce_a));
    map.insert("nonce_b".into(), serde_json::Value::from(nonce_b));
    map.insert("tls_fp_a".into(), serde_json::Value::from(tls_fp_a));
    map.insert("tls_fp_b".into(), serde_json::Value::from(tls_fp_b));
    map.insert(last_key_a.0.into(), serde_json::Value::from(last_key_a.1));
    map.insert(last_key_b.0.into(), serde_json::Value::from(last_key_b.1));
    map
}

/// transcript 的 SHA-256 原始摘要 `T`。
pub fn transcript_hash(map: &Transcript) -> [u8; 32] {
    sha256(&canonical_json(map))
}

/// HKDF-SHA256 派生 32 字节密钥。
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut out = [0u8; 32];
    hkdf.expand(info, &mut out)
        .expect("32 字节 HKDF 输出长度合法");
    out
}

/// HMAC-SHA256 输出 32 字节。
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// `confirm_a`：HMAC-SHA256(K_mac, T || b"initiator-confirm")。
pub fn confirm_a(k_mac: &[u8; 32], t: &[u8; 32]) -> [u8; 32] {
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(t);
    data.extend_from_slice(LABEL_CONFIRM_A);
    hmac_sha256(k_mac, &data)
}

/// `confirm_b`：HMAC-SHA256(K_mac, T || b"responder-confirm")。
pub fn confirm_b(k_mac: &[u8; 32], t: &[u8; 32]) -> [u8; 32] {
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(t);
    data.extend_from_slice(LABEL_CONFIRM_B);
    hmac_sha256(k_mac, &data)
}

/// AEAD nonce：`seq=0`（4B BE）|| `dir`（1B）|| `pair_id` 解码后前 7 字节。
pub fn aead_nonce(pair_id: &str, dir: u8) -> Result<[u8; 12], CryptoError> {
    let raw = hex::decode(pair_id).map_err(|_| CryptoError)?;
    if raw.len() != 16 {
        return Err(CryptoError);
    }
    let mut nonce = [0u8; 12];
    nonce[4] = dir;
    nonce[5..12].copy_from_slice(&raw[..7]);
    Ok(nonce)
}

/// AEAD 附加认证数据：`T`（32B）|| `dir`（1B）。
pub fn aead_aad(t: &[u8; 32], dir: u8) -> [u8; 33] {
    let mut aad = [0u8; 33];
    aad[..32].copy_from_slice(t);
    aad[32] = dir;
    aad
}

/// ChaCha20-Poly1305 加密，输出 `ciphertext || tag`（crate 默认格式）。
pub fn aead_seal(
    key: &[u8; 32],
    pair_id: &str,
    dir: u8,
    t: &[u8; 32],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce = aead_nonce(pair_id, dir)?;
    let aad = aead_aad(t, dir);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| CryptoError)
}

/// ChaCha20-Poly1305 解密，失败返回 `Err(CryptoError)`。
pub fn aead_open(
    key: &[u8; 32],
    pair_id: &str,
    dir: u8,
    t: &[u8; 32],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce = aead_nonce(pair_id, dir)?;
    let aad = aead_aad(t, dir);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| CryptoError)
}

/// base64 编码。
pub fn b64_encode(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

/// base64 解码（STANDARD，必须带正确填充）。
pub fn b64_decode(text: &str) -> Result<Vec<u8>, CryptoError> {
    B64.decode(text).map_err(|_| CryptoError)
}

/// 解码恰好 32 字节的 base64 字段。
pub fn b64_decode_32(text: &str) -> Result<[u8; 32], CryptoError> {
    let bytes = b64_decode(text)?;
    bytes.try_into().map_err(|_| CryptoError)
}

/// 校验小写 hex 且长度符合预期。
pub fn decode_hex(text: &str, bytes_len: usize) -> Result<Vec<u8>, CryptoError> {
    if text.len() != bytes_len * 2
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(CryptoError);
    }
    hex::decode(text).map_err(|_| CryptoError)
}

/// 解码 16 字节 `pair_id` / `nonce`（32 小写 hex）。
pub fn decode_hex16(text: &str) -> Result<[u8; 16], CryptoError> {
    let bytes = decode_hex(text, 16)?;
    bytes.try_into().map_err(|_| CryptoError)
}

/// 解码 32 字节指纹（64 小写 hex）。
pub fn decode_hex32(text: &str) -> Result<[u8; 32], CryptoError> {
    let bytes = decode_hex(text, 32)?;
    bytes.try_into().map_err(|_| CryptoError)
}

/// 校验 64 位小写 hex token。
pub fn is_token_hex(text: &str) -> bool {
    decode_hex(text, 32).is_ok()
}

/// `peer_id`：`hex(SHA-256(原始 32 字节公钥)[..16])`。
pub fn peer_id_from_pubkey(pubkey: &[u8]) -> String {
    hex::encode(&sha256(pubkey)[..16])
}

/// 32 字节随机数的 base64（公钥形态）。
pub fn pubkey_b64(pubkey: &[u8; 32]) -> String {
    b64_encode(pubkey)
}

/// Ed25519 签名（base64）。
pub fn sign_identity(seed: &[u8; 32], message: &[u8]) -> String {
    let signing = SigningKey::from_bytes(seed);
    let signature: Signature = signing.sign(message);
    b64_encode(&signature.to_bytes())
}

/// Ed25519 公钥（原始 32 字节）→ base64 之外的验证。用 `verify_strict` 严格验签。
pub fn verify_identity(pubkey: &[u8; 32], message: &[u8], signature_b64: &str) -> bool {
    let Ok(signature_bytes) = b64_decode(signature_b64) else {
        return false;
    };
    let Ok(signature_bytes): Result<[u8; 64], _> = signature_bytes.try_into() else {
        return false;
    };
    let Ok(verifying) = VerifyingKey::from_bytes(pubkey) else {
        return false;
    };
    let signature = Signature::from_bytes(&signature_bytes);
    verifying.verify_strict(message, &signature).is_ok()
}

/// 由种子导出公钥原始 32 字节。
pub fn pubkey_from_seed(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// 构造签名消息：前缀 || T。
pub fn signed_message(prefix: &[u8], t: &[u8; 32]) -> Vec<u8> {
    let mut message = Vec::with_capacity(prefix.len() + 32);
    message.extend_from_slice(prefix);
    message.extend_from_slice(t);
    message
}

/// 生成 6 位 PIN（`getrandom` 拒绝采样，均匀分布）。
pub fn generate_pin() -> String {
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).expect("系统随机数不可用");
        let value = u32::from_be_bytes(bytes);
        // 2^32 之内取模有极小偏差，用拒绝采样砍掉上界余数。
        let limit = u32::MAX - (u32::MAX % 1_000_000);
        if value < limit {
            return format!("{:06}", value % 1_000_000);
        }
    }
}

/// 校验 PIN 恰好 6 位 ASCII 数字。
pub fn is_valid_pin(pin: &str) -> bool {
    pin.len() == 6 && pin.bytes().all(|byte| byte.is_ascii_digit())
}

/// 16 字节随机数的 32 位小写 hex（`pair_id` / `nonce`）。
pub fn random_hex16() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("系统随机数不可用");
    hex::encode(bytes)
}

/// 32 字节随机数的 64 位小写 hex（token）。
pub fn random_token_hex() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("系统随机数不可用");
    hex::encode(bytes)
}

/// SPAKE2 A 侧第一步：返回 (状态, `M` 消息字节)。
pub fn spake2_start_a(
    pin: &str,
    id_a: &[u8; 32],
    id_b: &[u8; 32],
) -> (Spake2<Ed25519Group>, Vec<u8>) {
    Spake2::<Ed25519Group>::start_a(
        &Password::new(pin.as_bytes()),
        &Identity::new(id_a),
        &Identity::new(id_b),
    )
}

/// SPAKE2 B 侧第一步：返回 (状态, `N` 消息字节)。
pub fn spake2_start_b(
    pin: &str,
    id_a: &[u8; 32],
    id_b: &[u8; 32],
) -> (Spake2<Ed25519Group>, Vec<u8>) {
    Spake2::<Ed25519Group>::start_b(
        &Password::new(pin.as_bytes()),
        &Identity::new(id_a),
        &Identity::new(id_b),
    )
}

/// SPAKE2 第二步：算出 32 字节共享密钥 `K`。
pub fn spake2_finish(state: Spake2<Ed25519Group>, inbound: &[u8]) -> Result<[u8; 32], CryptoError> {
    let key = state.finish(inbound).map_err(|_| CryptoError)?;
    key.try_into().map_err(|_| CryptoError)
}

/// 一次性 X25519 密钥对：返回 (私钥 32B, 公钥 32B)。
pub fn x25519_keypair() -> ([u8; 32], [u8; 32]) {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).expect("系统随机数不可用");
    let static_secret = x25519_dalek::StaticSecret::from(secret);
    let public = x25519_dalek::PublicKey::from(&static_secret);
    (secret, *public.as_bytes())
}

/// X25519 ECDH：返回共享密钥并校验贡献性（非全零）。
pub fn x25519_shared(secret: &[u8; 32], peer_public: &[u8; 32]) -> Result<[u8; 32], CryptoError> {
    let static_secret = x25519_dalek::StaticSecret::from(*secret);
    let peer = x25519_dalek::PublicKey::from(*peer_public);
    let shared = static_secret.diffie_hellman(&peer);
    if !shared.was_contributory() {
        return Err(CryptoError);
    }
    Ok(*shared.as_bytes())
}

/// 常量时间比较（长度不同直接 false，长度相同用异或归约）。
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 带清零的 32 字节密钥盒（配对会话临时密钥用）。
#[derive(Clone)]
pub struct Secret32(pub [u8; 32]);

impl Secret32 {
    /// 取切片引用。
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for Secret32 {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretBytes([已隐去])")
    }
}

/// 变长临时密钥（如 X25519 私钥）的清零盒子（不实现 Debug 内容输出）。
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    /// 接管一段临时密钥字节。
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// 取切片引用。
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for Secret32 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Secret32([已隐去])")
    }
}
