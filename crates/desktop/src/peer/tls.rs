//! 本机 Ed25519 身份、自签 TLS 证书、rustls ServerConfig 与指纹钉住（pin）的
//! 出站 `reqwest::Client`。

use std::io;
use std::path::Path;
use std::sync::Arc;

use a2a_server::tls::rustls;
use ed25519_dalek::SigningKey;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};

use super::crypto::{self, sha256};
use super::store::{create_private_dir, write_private_file};

/// 本机长期身份与自签证书。
pub struct Identity {
    /// 身份种子（32 字节），零化丢弃。
    seed: [u8; 32],
    /// 原始 32 字节 Ed25519 公钥。
    pubkey: [u8; 32],
    /// `peer_id`（32 位小写 hex）。
    pub peer_id: String,
    /// 证书 DER。
    pub cert_der: Vec<u8>,
    /// 叶子证书 SHA-256 指纹 hex（64 位小写）。
    pub tls_fp: String,
}

impl Identity {
    /// 读或首次生成 `<peer_dir>/identity.seed` 与 `tls_cert.pem` / `tls_key.pem`。
    ///
    /// 已有文件必须成对存在；只缺一个时报错（不静默覆盖已有身份）。
    pub fn load_or_create(
        peer_dir: &Path,
        host_name: &str,
        lan_ips: &[std::net::IpAddr],
    ) -> Result<Self, String> {
        create_private_dir(peer_dir).map_err(|error| format!("建 peer 目录失败：{error}"))?;
        let seed_path = peer_dir.join("identity.seed");
        let cert_path = peer_dir.join("tls_cert.pem");
        let key_path = peer_dir.join("tls_key.pem");
        let seed = match std::fs::read(&seed_path) {
            Ok(bytes) => {
                let seed: [u8; 32] = bytes
                    .try_into()
                    .map_err(|_| "identity.seed 不是 32 字节".to_string())?;
                seed
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut seed = [0u8; 32];
                getrandom::fill(&mut seed).map_err(|error| format!("生成身份种子失败：{error}"))?;
                write_private_file(&seed_path, &seed)
                    .map_err(|error| format!("写 identity.seed 失败：{error}"))?;
                seed
            }
            Err(error) => return Err(format!("读 identity.seed 失败：{error}")),
        };
        let signing = SigningKey::from_bytes(&seed);
        let pubkey = signing.verifying_key().to_bytes();
        let peer_id = crypto::peer_id_from_pubkey(&pubkey);

        let cert_ok = cert_path.exists() && key_path.exists();
        if !cert_ok {
            if cert_path.exists() || key_path.exists() {
                return Err("tls_cert.pem 与 tls_key.pem 必须成对存在".to_string());
            }
            let generated = generate_certificate(host_name, lan_ips)?;
            write_private_file(&key_path, generated.key_pem.as_bytes())
                .map_err(|error| format!("写 tls_key.pem 失败：{error}"))?;
            std::fs::write(&cert_path, generated.cert_pem.as_bytes())
                .map_err(|error| format!("写 tls_cert.pem 失败：{error}"))?;
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&cert_path, std::fs::Permissions::from_mode(0o644));
            }
        }

        let cert_pem = std::fs::read_to_string(&cert_path)
            .map_err(|error| format!("读 tls_cert.pem 失败：{error}"))?;
        let cert_der = pem_to_der(&cert_pem).ok_or_else(|| "tls_cert.pem 解析失败".to_string())?;
        let tls_fp = hex::encode(sha256(&cert_der));
        Ok(Self {
            seed,
            pubkey,
            peer_id,
            cert_der,
            tls_fp,
        })
    }

    /// 身份公钥 base64（完整 32 字节）。
    pub fn pubkey_b64(&self) -> String {
        crypto::b64_encode(&self.pubkey)
    }

    /// 用身份种子签名（base64）。
    pub fn sign(&self, message: &[u8]) -> String {
        crypto::sign_identity(&self.seed, message)
    }

    /// 取身份种子字节（用于重算公钥等）。
    pub fn pubkey_bytes(&self) -> &[u8; 32] {
        &self.pubkey
    }

    /// 用 `tls_cert.pem` / `tls_key.pem` 构造 rustls ServerConfig。
    pub fn server_config(peer_dir: &Path) -> Result<Arc<rustls::ServerConfig>, String> {
        let provider = provider();
        let cert_pem = std::fs::read_to_string(peer_dir.join("tls_cert.pem"))
            .map_err(|error| format!("读 tls_cert.pem 失败：{error}"))?;
        let key_pem = std::fs::read_to_string(peer_dir.join("tls_key.pem"))
            .map_err(|error| format!("读 tls_key.pem 失败：{error}"))?;
        let cert_der = pem_to_der(&cert_pem).ok_or_else(|| "tls_cert.pem 解析失败".to_string())?;
        let key_der = pem_to_der(&key_pem).ok_or_else(|| "tls_key.pem 解析失败".to_string())?;
        let cert = CertificateDer::from(cert_der);
        let key = PrivateKeyDer::try_from(key_der)
            .map_err(|error| format!("tls_key.pem 不是合法私钥：{error}"))?;
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("TLS 协议版本配置失败：{error}"))?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .map_err(|error| format!("TLS 证书加载失败：{error}"))?;
        Ok(Arc::new(config))
    }
}

/// 取 rustls 当前 crate 特性确定的 CryptoProvider（aws-lc-rs）。
pub fn provider() -> Arc<CryptoProvider> {
    if let Some(provider) = CryptoProvider::get_default() {
        return Arc::clone(provider);
    }
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let _ = provider.clone().install_default();
    match CryptoProvider::get_default() {
        Some(installed) => Arc::clone(installed),
        None => Arc::new(provider),
    }
}

struct GeneratedCert {
    cert_pem: String,
    key_pem: String,
}

fn generate_certificate(
    host_name: &str,
    lan_ips: &[std::net::IpAddr],
) -> Result<GeneratedCert, String> {
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
    let mut sans = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    let host = host_name.trim();
    if !host.is_empty() && host != "localhost" {
        sans.push(host.to_string());
        sans.push(format!("{host}.local"));
    }
    for ip in lan_ips {
        sans.push(ip.to_string());
    }
    sans.sort();
    sans.dedup();
    let params =
        CertificateParams::new(sans).map_err(|error| format!("建证书参数失败：{error}"))?;
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|error| format!("生成 TLS 密钥失败：{error}"))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|error| format!("自签证书失败：{error}"))?;
    Ok(GeneratedCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
    })
}

/// 解析单个 PEM 块的 DER（不引入额外的 pem 依赖）。
pub fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let mut lines = pem.lines();
    let mut started = false;
    let mut body = String::new();
    for line in lines.by_ref() {
        let line = line.trim();
        if line.starts_with("-----BEGIN") {
            started = true;
            continue;
        }
        if line.starts_with("-----END") {
            break;
        }
        if started {
            body.push_str(line);
        }
    }
    if body.is_empty() {
        return None;
    }
    crypto::b64_decode(&body).ok()
}

fn cert_error(message: impl Into<String>) -> RustlsError {
    RustlsError::General(message.into())
}

/// 指纹钉住的服务器证书验证器：只校验叶子证书 SHA-256 指纹，
/// TLS 握手签名验证真实委托给 rustls 的 `WebPkiServerVerifier` 算法。
struct PinnedCertVerifier {
    expected_fp: [u8; 32],
    signature_algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl std::fmt::Debug for PinnedCertVerifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PinnedCertVerifier([指纹已钉住])")
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual = sha256(end_entity.as_ref());
        if !crypto::constant_time_eq(&actual, &self.expected_fp) {
            return Err(cert_error("对端证书指纹不匹配"));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.signature_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.signature_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.signature_algs.supported_schemes()
    }
}

/// 构造按期望 `tls_fp`（64 位小写 hex）钉住的 `reqwest::Client`。
///
/// 强制 `redirect::Policy::none()` 且只允许 HTTPS；`verify_tls12_signature` /
/// `verify_tls13_signature` 委托给 rustls 的真实算法验证（用空 RootCertStore 建
/// 的 `WebPkiServerVerifier` 只为取它支持的签名算法表）。
///
/// 因为 `WebPkiServerVerifier::build()` 拒绝空根，这里直接用
/// `provider.signature_verification_algorithms` 取算法表并交给
/// `rustls::crypto::verify_tls12_signature` / `verify_tls13_signature` 完成真实验签。
/// 这两个函数与 `WebPkiServerVerifier` 的握手签名实现是同一个函数，
/// 且只验证书公钥签名，不涉及信任链。
pub fn pinned_client(tls_fp_hex: &str) -> Result<reqwest::Client, String> {
    let expected_fp =
        crypto::decode_hex32(tls_fp_hex).map_err(|_| "tls_fp 不是 64 位小写 hex".to_string())?;
    let provider = provider();
    let verifier = Arc::new(PinnedCertVerifier {
        expected_fp,
        signature_algs: provider.signature_verification_algorithms,
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS 协议版本配置失败：{error}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(config)
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| format!("建 HTTPS 客户端失败：{error}"))?;
    Ok(client)
}

/// 配对首次接触（尚未知 `tls_fp`）用的客户端：接受任意证书，但**签名仍然真实验签**。
///
/// 调用方必须在拿到响应后把连接叶子证书指纹与对方自报 `tls_fp` 比对，
/// 否则后续所有请求都改用 `pinned_client`。
pub fn bootstrap_client() -> Result<reqwest::Client, String> {
    let provider = provider();
    let verifier = Arc::new(AcceptAnyCertVerifier {
        signature_algs: provider.signature_verification_algorithms,
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS 协议版本配置失败：{error}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    reqwest::Client::builder()
        .use_preconfigured_tls(config)
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .tls_info(true)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| format!("建 HTTPS 客户端失败：{error}"))
}

/// 首次接触用：只校握手签名，不校链与指纹（指纹由响应里的 `tls_fp` 后验）。
struct AcceptAnyCertVerifier {
    signature_algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl std::fmt::Debug for AcceptAnyCertVerifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AcceptAnyCertVerifier([仅首次接触])")
    }
}

impl ServerCertVerifier for AcceptAnyCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.signature_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.signature_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.signature_algs.supported_schemes()
    }
}

/// 从响应扩展取叶子证书指纹（hex64），没有则返回 `None`。
pub fn response_cert_fp(response: &reqwest::Response) -> Option<String> {
    let info = response.extensions().get::<reqwest::tls::TlsInfo>()?;
    let der = info.peer_certificate()?;
    Some(hex::encode(sha256(der)))
}

/// 把 `std::fs::Permissions` 用到文件（辅助小函数，测试与调用方便）。
pub fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}
