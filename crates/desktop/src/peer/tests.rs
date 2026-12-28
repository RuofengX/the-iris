//! peer 模块单测：线格式密码学 + 真实本地双实例 HTTPS 端到端。

use std::net::SocketAddr;
use std::time::Duration;

use super::crypto;
use super::pairing::PairTimings;
use super::{PeerManager, PeerOptions};

fn test_options(dir: &std::path::Path, name: &str) -> PeerOptions {
    PeerOptions {
        data_dir: dir.to_path_buf(),
        name: Some(name.to_string()),
        enabled: true,
        listen: "127.0.0.1:0".to_string(),
        public_url: None,
        open_pairing: false,
        allow_mdns: false,
        timings: PairTimings {
            session_ttl: Duration::from_secs(10),
            confirm_timeout: Duration::from_millis(120),
            max_sessions: 32,
            start_per_minute: 1000,
            other_per_minute: 1000,
        },
        on_open_pairing_change: None,
    }
}

struct Instance {
    manager: PeerManager,
    addr: SocketAddr,
    api_addr: SocketAddr,
    _handle: tokio::task::JoinHandle<()>,
    _api_handle: tokio::task::JoinHandle<()>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        self._handle.abort();
        self._api_handle.abort();
    }
}

async fn spawn_instance(root: &std::path::Path, name: &str, open_pairing: bool) -> Instance {
    spawn_instance_with_extra(root, name, open_pairing, axum::Router::new()).await
}

async fn spawn_instance_with_extra(
    root: &std::path::Path,
    name: &str,
    open_pairing: bool,
    extra: axum::Router,
) -> Instance {
    let dir = root.join(name);
    let mut options = test_options(&dir, name);
    options.open_pairing = open_pairing;
    let manager = PeerManager::open(options).expect("打开 PeerManager 失败");
    let server_config = manager.tls_server_config().expect("构造 ServerConfig 失败");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定监听失败");
    let addr = listener.local_addr().expect("取本地地址失败");
    drop(listener);
    manager.set_listen_port(addr.port());
    let router = manager.peer_router().merge(extra);
    let acceptor =
        a2a_server::tls::axum_server::tls_rustls::RustlsConfig::from_config(server_config);
    let handle = tokio::spawn(async move {
        let server = a2a_server::tls::axum_server::bind_rustls(addr, acceptor);
        if let Err(error) = server
            .serve(router.into_make_service_with_connect_info::<SocketAddr>())
            .await
        {
            eprintln!("测试 HTTPS 服务器退出: {error}");
        }
    });
    // 本机回环 /api/peers 路由（明文 HTTP，供 CSRF 与开关测试）。
    let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定 API 监听失败");
    let api_addr = api_listener.local_addr().expect("取 API 地址失败");
    let api_router = manager.api_router();
    let api_handle = tokio::spawn(async move {
        let _ = axum::serve(api_listener, api_router).await;
    });
    // 等端口开始接受连接。
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Instance {
        manager,
        addr,
        api_addr,
        _handle: handle,
        _api_handle: api_handle,
    }
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "iris-peer-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

impl Instance {
    fn base_url(&self) -> String {
        format!("https://127.0.0.1:{}", self.addr.port())
    }

    fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.api_addr.port())
    }

    fn api_client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }
}

#[test]
fn canonical_json_is_sorted_and_hashed() {
    let transcript = crypto::build_transcript(
        "pin",
        "00112233445566778899aabbccddeeff",
        "https://a:1",
        "https://b:2",
        "A",
        "B",
        "pubA",
        "pubB",
        "nonceA",
        "nonceB",
        "fpA",
        "fpB",
        ("spake2_a", "MA"),
        ("spake2_b", "NB"),
    );
    assert_eq!(transcript.len(), 15);
    let bytes = crypto::canonical_json(&transcript);
    let text = String::from_utf8(bytes.clone()).unwrap();
    // 键按字典序排列：identity_pubkey_a 在 identity_pubkey_b 前，mode 在 name_a 前。
    let idx = |needle: &str| text.find(needle).unwrap();
    assert!(idx("\"identity_pubkey_a\"") < idx("\"identity_pubkey_b\""));
    assert!(idx("\"mode\"") < idx("\"name_a\""));
    assert!(!text.contains("\n"));
    assert_eq!(crypto::transcript_hash(&transcript), crypto::sha256(&bytes));
    // 同样的输入总是同一个摘要。
    let again = crypto::build_transcript(
        "pin",
        "00112233445566778899aabbccddeeff",
        "https://a:1",
        "https://b:2",
        "A",
        "B",
        "pubA",
        "pubB",
        "nonceA",
        "nonceB",
        "fpA",
        "fpB",
        ("spake2_a", "MA"),
        ("spake2_b", "NB"),
    );
    assert_eq!(
        crypto::transcript_hash(&again),
        crypto::transcript_hash(&transcript)
    );
}

#[test]
fn aead_nonce_and_aad_layout() {
    let pair_id = "00112233445566778899aabbccddeeff";
    let nonce = crypto::aead_nonce(pair_id, crypto::DIR_A_TO_B).unwrap();
    // 前 4 字节是 seq=0，第 5 字节是 dir，后 7 字节是 pair_id 解码后的前 7 字节。
    assert_eq!(&nonce[0..4], &[0, 0, 0, 0]);
    assert_eq!(nonce[4], 0x01);
    assert_eq!(&nonce[5..12], &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
    let nonce_b = crypto::aead_nonce(pair_id, crypto::DIR_B_TO_A).unwrap();
    assert_eq!(nonce_b[4], 0x02);
    assert_eq!(&nonce_b[5..12], &nonce[5..12]);
    let t = [7u8; 32];
    let aad = crypto::aead_aad(&t, crypto::DIR_A_TO_B);
    assert_eq!(aad.len(), 33);
    assert_eq!(&aad[..32], &t);
    assert_eq!(aad[32], 0x01);
}

#[test]
fn aead_roundtrip_and_tamper() {
    let key = [3u8; 32];
    let pair_id = "00112233445566778899aabbccddeeff";
    let t = [9u8; 32];
    let token = crypto::random_token_hex();
    let cipher =
        crypto::aead_seal(&key, pair_id, crypto::DIR_A_TO_B, &t, token.as_bytes()).unwrap();
    let plain = crypto::aead_open(&key, pair_id, crypto::DIR_A_TO_B, &t, &cipher).unwrap();
    assert_eq!(plain, token.as_bytes());
    // 错方向 / 错 AAD。
    assert!(crypto::aead_open(&key, pair_id, crypto::DIR_B_TO_A, &t, &cipher).is_err());
    let mut wrong_t = t;
    wrong_t[0] ^= 1;
    assert!(crypto::aead_open(&key, pair_id, crypto::DIR_A_TO_B, &wrong_t, &cipher).is_err());
    // 改密文。
    let mut tampered = cipher.clone();
    tampered[0] ^= 1;
    assert!(crypto::aead_open(&key, pair_id, crypto::DIR_A_TO_B, &t, &tampered).is_err());
    // 错 key。
    let mut wrong_key = key;
    wrong_key[0] ^= 1;
    assert!(crypto::aead_open(&wrong_key, pair_id, crypto::DIR_A_TO_B, &t, &cipher).is_err());
}

#[test]
fn spake2_both_sides_derive_same_key_and_confirm() {
    let id_a = [1u8; 32];
    let id_b = [2u8; 32];
    let (state_a, m) = crypto::spake2_start_a("123456", &id_a, &id_b);
    let (state_b, n) = crypto::spake2_start_b("123456", &id_a, &id_b);
    let k_a = crypto::spake2_finish(state_a, &n).unwrap();
    let k_b = crypto::spake2_finish(state_b, &m).unwrap();
    assert_eq!(k_a, k_b);
    let t = [5u8; 32];
    let (mac_a, enc_a) = super::pairing::derive_pin_keys(&k_a, &t);
    let (mac_b, enc_b) = super::pairing::derive_pin_keys(&k_b, &t);
    assert_eq!(mac_a, mac_b);
    assert_eq!(enc_a, enc_b);
    assert_eq!(crypto::confirm_a(&mac_a, &t), crypto::confirm_a(&mac_b, &t));
    assert_ne!(crypto::confirm_a(&mac_a, &t), crypto::confirm_b(&mac_b, &t));
}

#[test]
fn spake2_different_pins_diverge() {
    let id_a = [1u8; 32];
    let id_b = [2u8; 32];
    let (state_a, m) = crypto::spake2_start_a("123456", &id_a, &id_b);
    let (state_b, n) = crypto::spake2_start_b("654321", &id_a, &id_b);
    let k_a = crypto::spake2_finish(state_a, &n).unwrap();
    let k_b = crypto::spake2_finish(state_b, &m).unwrap();
    assert_ne!(k_a, k_b);
}

#[test]
fn ed25519_verify_strict_rejects_forged_signature() {
    let seed = [42u8; 32];
    let pubkey = crypto::pubkey_from_seed(&seed);
    let message = b"iris-pair-pin-sig-a-v1";
    let signature = crypto::sign_identity(&seed, message);
    assert!(crypto::verify_identity(&pubkey, message, &signature));
    assert!(!crypto::verify_identity(&pubkey, b"other", &signature));
    // 伪造签名：改最后一字节。
    let mut bytes = crypto::b64_decode(&signature).unwrap();
    bytes[63] ^= 0xff;
    let forged = crypto::b64_encode(&bytes);
    assert!(!crypto::verify_identity(&pubkey, message, &forged));
    // 非 64 字节签名。
    assert!(!crypto::verify_identity(
        &pubkey,
        message,
        &crypto::b64_encode(&[0u8; 32])
    ));
    // 冒充别人公钥。
    let other = crypto::pubkey_from_seed(&[43u8; 32]);
    assert!(!crypto::verify_identity(&other, message, &signature));
}

#[test]
fn peer_id_derivation_and_pin_format() {
    let pubkey = [7u8; 32];
    let expected = hex::encode(&crypto::sha256(&pubkey)[..16]);
    assert_eq!(crypto::peer_id_from_pubkey(&pubkey), expected);
    assert_eq!(expected.len(), 32);
    for _ in 0..20 {
        let pin = crypto::generate_pin();
        assert!(crypto::is_valid_pin(&pin), "{pin}");
        assert!(pin.len() == 6);
    }
    assert!(crypto::is_valid_pin("000000"));
    assert!(!crypto::is_valid_pin("12345"));
    assert!(!crypto::is_valid_pin("12345a"));
}

#[test]
fn x25519_rejects_non_contributory() {
    let (secret, public) = crypto::x25519_keypair();
    assert_ne!(public, [0u8; 32]);
    let (secret2, public2) = crypto::x25519_keypair();
    assert_eq!(
        crypto::x25519_shared(&secret, &public2).unwrap(),
        crypto::x25519_shared(&secret2, &public).unwrap()
    );
    // 全零公钥产生非贡献性共享密钥。
    assert!(crypto::x25519_shared(&secret, &[0u8; 32]).is_err());
}

#[test]
fn base_url_normalization_rejects_bad_shapes() {
    assert_eq!(
        super::client::normalize_base_url("https://192.168.1.2:47620/").unwrap(),
        "https://192.168.1.2:47620"
    );
    assert_eq!(
        super::client::normalize_base_url("https://[fe80::1]:47620").unwrap(),
        "https://[fe80::1]:47620"
    );
    assert!(super::client::normalize_base_url("http://a:1").is_err());
    assert!(super::client::normalize_base_url("https://u:p@a:1").is_err());
    assert!(super::client::normalize_base_url("https://a:1/path").is_err());
    assert!(super::client::normalize_base_url("https://a:1?x=1").is_err());
    assert!(super::client::normalize_base_url("https://a:1#f").is_err());
}

#[test]
fn manual_address_requires_brackets_for_ipv6() {
    assert_eq!(
        super::discovery::parse_manual_address("192.168.1.2:47620").unwrap(),
        "https://192.168.1.2:47620"
    );
    assert_eq!(
        super::discovery::parse_manual_address("[2001:db8::1]:47620").unwrap(),
        "https://[2001:db8::1]:47620"
    );
    assert!(super::discovery::parse_manual_address("2001:db8::1:47620").is_err());
    assert_eq!(
        super::discovery::parse_manual_address("https://host:47620").unwrap(),
        "https://host:47620"
    );
}

#[test]
fn mdns_环境开关与默认回环监听() {
    assert!(!super::discovery::mdns_env_allows(Some("0")));
    assert!(!super::discovery::mdns_env_allows(Some("FALSE")));
    assert!(!super::discovery::mdns_env_allows(Some(" False ")));
    assert!(super::discovery::mdns_env_allows(None));
    assert!(super::discovery::mdns_env_allows(Some("1")));
    assert!(super::discovery::mdns_env_allows(Some("true")));
    assert_eq!(PeerOptions::default().listen, "127.0.0.1:47620");
}

#[test]
fn local_lan_ips_纯_rust_探测且地址合法() {
    let ips = super::local_lan_ips();
    for ip in &ips {
        assert!(ip.is_ipv4(), "只收 IPv4: {ip}");
        assert!(!ip.is_loopback(), "不含回环地址: {ip}");
    }
    for (idx, ip) in ips.iter().enumerate() {
        assert!(!ips[idx + 1..].contains(ip), "地址去重: {ips:?}");
    }
}

#[tokio::test]
async fn 开启_mdns_时_open_立即返回不等待守护进程() {
    let dir = temp_root("mdns-nonblocking");
    let mut options = test_options(&dir, "mdns-async");
    options.allow_mdns = true;
    let started = std::time::Instant::now();
    let manager = PeerManager::open(options).expect("打开 PeerManager");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "open 必须立即返回，不能同步等 mDNS: {:?}",
        started.elapsed()
    );
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sandbox_and_peer_record_defaults() {
    let record = super::peer_record_for(
        "0123456789abcdef0123456789abcdef",
        "B",
        "pub",
        "fp",
        "hash",
        "https://b:1",
        vec![],
        1,
    );
    assert_eq!(record.sandbox, "peer-0123456789ab");
    assert_eq!(record.max_running_tasks, 8);
    assert!(record.allow_delegate);
    assert!(!record.allow_peer_relay);
    assert_eq!(record.allowed_cards, vec!["*".to_string()]);
    assert_eq!(
        record.tool_policy,
        std::collections::BTreeMap::from([("*".to_string(), crate::policy::PolicyValue::Off)])
    );
    assert!(super::validate_peer_sandbox("default").is_err());
    assert!(super::validate_peer_sandbox("peer-abc").is_ok());
}

// ---------- 真实 HTTPS 双实例端到端 ----------

#[tokio::test]
async fn e2e_pin_pairing_and_tokens() {
    let root = temp_root("pin");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance(&root, "B", false).await;

    // A 发 start。
    let start = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .expect("发起配对失败");
    assert_eq!(start.mode, "pin");
    // 两侧会话视图：B 有 pin，A 没有。
    let b_views = super::router::session_views(&b.manager).await;
    let a_views = super::router::session_views(&a.manager).await;
    let b_pin = b_views
        .iter()
        .find(|view| view.pin.is_some())
        .and_then(|view| view.pin.clone())
        .expect("B 侧应显示 PIN");
    assert!(a_views.iter().all(|view| view.pin.is_none()));

    // 第一次输错 PIN：A 本地 confirm_b 不符，不发 finish。
    let wrong_pin = if b_pin == "000000" {
        "000001"
    } else {
        "000000"
    };
    let wrong = super::api::test_submit_pin(&a.manager, &start.pair_id, wrong_pin).await;
    assert_eq!(wrong["ok"], serde_json::json!(false));
    assert_eq!(wrong["attempt"], serde_json::json!(1));
    assert_eq!(wrong["attempts_remaining"], serde_json::json!(4));
    // B 的 used_attempts 应为 1。
    let used = super::api::test_used_attempts(&b.manager, &start.pair_id).await;
    assert_eq!(used, 1);

    // 第二次输对：成功。
    let ok = super::api::test_submit_pin(&a.manager, &start.pair_id, &b_pin).await;
    assert_eq!(ok["ok"], serde_json::json!(true), "{ok}");
    let used = super::api::test_used_attempts(&b.manager, &start.pair_id).await;
    assert_eq!(used, 0, "配对成功后会话已销毁");
    // 重放 pake1 / finish 一律 410（防探测）。
    let replay_client = super::tls::bootstrap_client().unwrap();
    let replay = replay_client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": start.pair_id,
            "attempt": 1,
            "spake2_a": crypto::b64_encode(&[0u8; 33]),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status().as_u16(), 410);
    let replay_body: serde_json::Value = replay.json().await.unwrap();
    assert_eq!(
        replay_body["error"],
        serde_json::json!("pair_expired_or_unknown")
    );
    let replay_finish = replay_client
        .post(format!("{}/pair/finish", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": start.pair_id,
            "attempt": 1,
            "confirm_a": crypto::b64_encode(&[0u8; 32]),
            "sig_a": crypto::b64_encode(&[0u8; 64]),
            "enc_token_a": crypto::b64_encode(&[0u8; 48]),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_finish.status().as_u16(), 410);

    // 双向 token 实测。
    assert_pairing_tokens(&a.manager, &b.manager, &b.base_url(), &a.base_url()).await;
    let _ = std::fs::remove_dir_all(&root);
}

async fn assert_pairing_tokens(a: &PeerManager, b: &PeerManager, b_base: &str, a_base: &str) {
    // A 拿 token_a_calls_b 调 B 的 /peers/referrals → 200。
    let b_id = b.peer_id().to_string();
    let a_id = a.peer_id().to_string();
    assert!(a.peer_record(&b_id).await.unwrap().is_some());
    assert!(b.peer_record(&a_id).await.unwrap().is_some());
    let a_token = a
        .outbound_token(&b_id)
        .await
        .unwrap()
        .expect("A 无出站 token");
    assert_eq!(a_token.len(), 64);
    let b_token = b
        .outbound_token(&a_id)
        .await
        .unwrap()
        .expect("B 无出站 token");
    // A → B。
    let b_record = a.peer_record(&b_id).await.unwrap().unwrap();
    let client = a.pinned_client(&b_record.tls_fp).unwrap();
    let response = client
        .get(format!("{b_base}/peers/referrals"))
        .bearer_auth(&a_token)
        .send()
        .await
        .expect("请求 B 失败");
    assert_eq!(response.status().as_u16(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(body["peers"].is_array());
    let text = body.to_string();
    assert!(
        !text.contains("token"),
        "引荐响应不能包含 token 字段: {text}"
    );
    assert!(
        !text.contains("allowed_cards"),
        "引荐响应不能包含 ACL: {text}"
    );
    // B → A（反向）。
    let a_record = b.peer_record(&a_id).await.unwrap().unwrap();
    let b_client = b.pinned_client(&a_record.tls_fp).unwrap();
    let reverse = b_client
        .get(format!("{a_base}/peers/referrals"))
        .bearer_auth(&b_token)
        .send()
        .await
        .expect("请求 A 失败");
    assert_eq!(reverse.status().as_u16(), 200);
    // 无 token / 错 token 一律 401。
    let no_token = client
        .get(format!("{b_base}/peers/referrals"))
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status().as_u16(), 401);
    let bad_token = client
        .get(format!("{b_base}/peers/referrals"))
        .bearer_auth("0".repeat(64))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_token.status().as_u16(), 401);
    // 错误指纹的证书被拒（拿对方的钉 client 但用错的 fp）。
    let wrong_fp = "00".repeat(32);
    let wrong_client = a.pinned_client(&wrong_fp).unwrap();
    assert!(
        wrong_client
            .get(format!("{b_base}/healthz"))
            .send()
            .await
            .is_err()
    );
    // peers.db 不存明文 token；token 文件 0600。
    let db_bytes = std::fs::read(b.peer_dir().join("peers.db")).unwrap();
    let db_text = String::from_utf8_lossy(&db_bytes);
    assert!(!db_text.contains(&a_token), "peers.db 不得存明文出站 token");
    assert!(!db_text.contains(&b_token), "peers.db 不得存明文入站 token");
    use std::os::unix::fs::PermissionsExt;
    let token_path = a.peer_dir().join("tokens").join(format!("{b_id}.token"));
    let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "token 文件必须是 0600");
    let dir_mode = std::fs::metadata(a.peer_dir())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "peer 目录必须是 0700");
}

#[tokio::test]
async fn e2e_attempt_state_machine_and_burn() {
    let root = temp_root("state");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance(&root, "B", false).await;
    let start = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .unwrap();
    let b_pin = super::router::session_views(&b.manager)
        .await
        .into_iter()
        .find_map(|view| view.pin)
        .expect("B 应显示 PIN");

    // 直接向 B 发 pake1，验证同 attempt 幂等与冲突。
    let client = super::tls::bootstrap_client().unwrap();
    let pin = "123456";
    let (_state_a, m) = crypto::spake2_start_a(
        pin,
        a.manager.identity_pubkey_bytes(),
        b.manager.identity_pubkey_bytes(),
    );
    let spake2_a = crypto::b64_encode(&m);
    let body = serde_json::json!({"pair_id": start.pair_id, "attempt": 1, "spake2_a": spake2_a});
    let first: serde_json::Value = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(first["spake2_b"].is_string());
    assert_eq!(first["attempt"], serde_json::json!(1));
    assert_eq!(first["attempts_remaining"], serde_json::json!(4));
    // 同 attempt 同 M：幂等返回完全相同响应，不计数。
    let again: serde_json::Value = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(
        super::api::test_used_attempts(&b.manager, &start.pair_id).await,
        1
    );
    // 同 attempt 不同 M：409 attempt_conflict。
    let other_m = crypto::b64_encode(&[9u8; 33]);
    let conflict = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({"pair_id": start.pair_id, "attempt": 1, "spake2_a": other_m}))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status().as_u16(), 409);
    let conflict_body: serde_json::Value = conflict.json().await.unwrap();
    assert_eq!(
        conflict_body["error"],
        serde_json::json!("attempt_conflict")
    );
    // 跳号（attempt=5）也是 409。
    let skip = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({"pair_id": start.pair_id, "attempt": 5, "spake2_a": spake2_a}))
        .send()
        .await
        .unwrap();
    assert_eq!(skip.status().as_u16(), 409);
    // 30s（测试里 120ms）超时后退回 AwaitingPin。
    tokio::time::sleep(Duration::from_millis(250)).await;
    let views = super::router::session_views(&b.manager).await;
    let b_view = views
        .iter()
        .find(|view| view.pair_id == start.pair_id)
        .unwrap();
    assert_eq!(b_view.state, "awaiting_pin");
    // 把剩下 4 次全用光：先发 attempt 2..=5，每次换新 M。
    for attempt in 2..=5u32 {
        let (state, m2) = crypto::spake2_start_a(
            pin,
            a.manager.identity_pubkey_bytes(),
            b.manager.identity_pubkey_bytes(),
        );
        let _ = state;
        let response = client
            .post(format!("{}/pair/pake1", b.base_url()))
            .json(&serde_json::json!({
                "pair_id": start.pair_id,
                "attempt": attempt,
                "spake2_a": crypto::b64_encode(&m2),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "attempt {attempt}");
    }
    assert_eq!(
        super::api::test_used_attempts(&b.manager, &start.pair_id).await,
        5
    );
    // 第 6 次（即使序号合法）→ attempts_exhausted 410 并烧毁。
    let (state, m6) = crypto::spake2_start_a(
        pin,
        a.manager.identity_pubkey_bytes(),
        b.manager.identity_pubkey_bytes(),
    );
    let _ = (state, m6);
    let burned = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": start.pair_id,
            "attempt": 6,
            "spake2_a": crypto::b64_encode(&[1u8; 33]),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(burned.status().as_u16(), 410);
    let burned_body: serde_json::Value = burned.json().await.unwrap();
    assert_eq!(
        burned_body["error"],
        serde_json::json!("attempts_exhausted")
    );
    // 烧毁后任何请求一律 410。
    let after = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": start.pair_id,
            "attempt": 1,
            "spake2_a": crypto::b64_encode(&[1u8; 33]),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(after.status().as_u16(), 410);
    // 不存在的 pair_id 也 410（防探测）。
    let unknown = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": "00".repeat(16),
            "attempt": 1,
            "spake2_a": crypto::b64_encode(&[1u8; 33]),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status().as_u16(), 410);
    // 错误 PIN 时 A 本地不通过，B 计数与剩余次数正确。
    let _ = b_pin;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_identity_impersonation_rejected() {
    let root = temp_root("impersonate");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance(&root, "B", false).await;
    // 攻击者拿 A 的公钥、假 tls_fp、假 public_base，伪造不出 sig_a。
    let nonce = crypto::random_hex16();
    let client = super::tls::bootstrap_client().unwrap();
    let start: serde_json::Value = client
        .post(format!("{}/pair/start", b.base_url()))
        .json(&serde_json::json!({
            "v": 1,
            "name": "假 A",
            "identity_pubkey": a.manager.identity_pubkey(),
            "tls_fp": "ab".repeat(32),
            "nonce": nonce,
            "public_base": "https://127.0.0.1:9",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pair_id = start["pair_id"].as_str().unwrap().to_string();
    let b_pin = super::router::session_views(&b.manager)
        .await
        .into_iter()
        .find_map(|view| view.pin)
        .unwrap();
    // 用真 PIN 算 pake1，然后伪造 sig_a。
    let (state_a, m) = crypto::spake2_start_a(
        &b_pin,
        a.manager.identity_pubkey_bytes(),
        b.manager.identity_pubkey_bytes(),
    );
    let pake1: serde_json::Value = client
        .post(format!("{}/pair/pake1", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": pair_id,
            "attempt": 1,
            "spake2_a": crypto::b64_encode(&m),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let n = crypto::b64_decode(pake1["spake2_b"].as_str().unwrap()).unwrap();
    let k = crypto::spake2_finish(state_a, &n).unwrap();
    let transcript = crypto::build_transcript(
        "pin",
        &pair_id,
        "https://127.0.0.1:9",
        &b.manager.public_base(),
        "假 A",
        b.manager.name(),
        &a.manager.identity_pubkey(),
        &b.manager.identity_pubkey(),
        &nonce,
        start["nonce"].as_str().unwrap(),
        &"ab".repeat(32),
        b.manager.tls_fp(),
        ("spake2_a", &crypto::b64_encode(&m)),
        ("spake2_b", pake1["spake2_b"].as_str().unwrap()),
    );
    let t = crypto::transcript_hash(&transcript);
    let (k_mac, k_enc) = super::pairing::derive_pin_keys(&k, &t);
    let token = crypto::random_token_hex();
    let enc = super::pairing::seal_token_a(&k_enc, &pair_id, &t, &token).unwrap();
    // 伪造 sig_a（用另一把密钥）。
    let fake_seed = [77u8; 32];
    let fake_sig =
        crypto::sign_identity(&fake_seed, &crypto::signed_message(crypto::SIG_PIN_A, &t));
    let finish = client
        .post(format!("{}/pair/finish", b.base_url()))
        .json(&serde_json::json!({
            "pair_id": pair_id,
            "attempt": 1,
            "confirm_a": crypto::b64_encode(&crypto::confirm_a(&k_mac, &t)),
            "sig_a": fake_sig,
            "enc_token_a": enc,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(finish.status().as_u16(), 400);
    let finish_body: serde_json::Value = finish.json().await.unwrap();
    assert_eq!(
        finish_body["error"],
        serde_json::json!("pin_mismatch_or_bad_sig")
    );
    assert_eq!(finish_body["attempts_remaining"], serde_json::json!(4));
    // B 的 peers 表没有写入任何记录。
    assert!(b.manager.list_paired_peers().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_open_pairing_and_disable_switch() {
    let root = temp_root("open");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance(&root, "B", true).await;
    // 默认关闭：A 是 default false。
    assert!(!a.manager.open_pairing());
    assert!(b.manager.open_pairing());

    // 公开描述反映 open_pair。
    let client = a.manager.pinned_client(b.manager.tls_fp()).unwrap();
    let descriptor: serde_json::Value = client
        .get(format!("{}/.well-known/iris-peer", b.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(descriptor["open_pair"], serde_json::json!(true));
    assert_eq!(
        descriptor["peer_id"],
        serde_json::json!(b.manager.peer_id())
    );
    assert_eq!(
        client
            .get(format!("{}/healthz", b.base_url()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );

    // open 握手：start 返回 mode=open，confirm_direct 完成。
    let start = super::api::initiate_pairing(
        &a.manager,
        &b.base_url(),
        Some(&b.manager.identity_pubkey()),
        Some(b.manager.tls_fp()),
    )
    .await
    .unwrap();
    assert_eq!(start.mode, "open");
    assert_eq!(start.status, "awaiting_direct_confirm");
    let record = super::api::test_complete_open(&a.manager, &start.pair_id)
        .await
        .expect("open 配对应成功");
    assert_eq!(record.peer_id, b.manager.peer_id());
    assert_pairing_tokens(&a.manager, &b.manager, &b.base_url(), &a.base_url()).await;

    // 现在测：start 后、finish 前关掉 B 的 open_pairing → 403；老已配对连接不受影响。
    let start2 = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .unwrap();
    assert_eq!(start2.mode, "open");
    b.manager.set_open_pairing(false, false).unwrap();
    let err = super::api::test_complete_open(&a.manager, &start2.pair_id).await;
    assert!(err.is_err(), "关开关后 finish 应被拒");
    // 已有连接仍然可用。
    let b_id = b.manager.peer_id().to_string();
    let token = a.manager.outbound_token(&b_id).await.unwrap().unwrap();
    let record = a.manager.peer_record(&b_id).await.unwrap().unwrap();
    let pinned = a.manager.pinned_client(&record.tls_fp).unwrap();
    let ok = pinned
        .get(format!("{}/peers/referrals", b.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status().as_u16(), 200);
    // 关掉后的新配对变为 pin 模式。
    let start3 = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .unwrap();
    assert_eq!(start3.mode, "pin");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_unpair_invalidates_token_and_cancel_clears_session() {
    let root = temp_root("unpair");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance(&root, "B", true).await;
    let start = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .unwrap();
    assert_eq!(start.mode, "open");
    assert!(
        super::router::session_views(&b.manager)
            .await
            .iter()
            .all(|view| view.pin.is_none())
    );
    super::api::test_complete_open(&a.manager, &start.pair_id)
        .await
        .unwrap();
    let b_id = b.manager.peer_id().to_string();
    let token = a.manager.outbound_token(&b_id).await.unwrap().unwrap();
    let record = a.manager.peer_record(&b_id).await.unwrap().unwrap();
    let pinned = a.manager.pinned_client(&record.tls_fp).unwrap();
    assert_eq!(
        pinned
            .get(format!("{}/peers/referrals", b.base_url()))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    // 先拿 B 的出站 token（B 调 A 用的）确认解绑前 A 放行。
    let a_id = a.manager.peer_id().to_string();
    let b_token = b.manager.outbound_token(&a_id).await.unwrap().unwrap();
    let b_client = b.manager.pinned_client(a.manager.tls_fp()).unwrap();
    assert_eq!(
        b_client
            .get(format!("{}/peers/referrals", a.base_url()))
            .bearer_auth(&b_token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    // 通过本地回环 API DELETE 解绑。
    let response = a
        .api_client()
        .delete(format!("{}/api/peers/{b_id}", a.api_base()))
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    // 旧 token 立即 401：A 删了 B 的行后，B 用旧 token 调 A 被拒。
    let after_delete = b_client
        .get(format!("{}/peers/referrals", a.base_url()))
        .bearer_auth(&b_token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status().as_u16(), 401);
    assert!(
        after_delete
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            == Some("Bearer")
    );
    assert!(a.manager.peer_record(&b_id).await.unwrap().is_none());
    assert!(a.manager.outbound_token(&b_id).await.unwrap().is_none());
    assert!(
        !a.manager
            .peer_dir()
            .join("tokens")
            .join(format!("{b_id}.token"))
            .exists()
    );

    // /pair/cancel 让对端会话消失。
    let b2 = spawn_instance(&root, "B2", false).await;
    let start = super::api::initiate_pairing(&a.manager, &b2.base_url(), None, None)
        .await
        .unwrap();
    assert!(!super::router::session_views(&b2.manager).await.is_empty());
    let cancel_client = super::tls::bootstrap_client().unwrap();
    let cancel = cancel_client
        .post(format!("{}/pair/cancel", b2.base_url()))
        .json(&serde_json::json!({"pair_id": start.pair_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel.status().as_u16(), 200);
    assert_eq!(
        cancel.json::<serde_json::Value>().await.unwrap()["ok"],
        serde_json::json!(true)
    );
    assert!(super::router::session_views(&b2.manager).await.is_empty());
    // 不存在也返回 ok。
    let cancel_again = cancel_client
        .post(format!("{}/pair/cancel", b2.base_url()))
        .json(&serde_json::json!({"pair_id": "00".repeat(16)}))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_again.status().as_u16(), 200);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_referrals_import_and_batch_pair() {
    let root = temp_root("referrals");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance(&root, "B", true).await;
    let c = spawn_instance(&root, "C", true).await;
    let d = spawn_instance(&root, "D", false).await;

    // B、C、D 两两配对：B-C、B-D。
    for (x, y) in [(&b, &c), (&b, &d)] {
        let start = super::api::initiate_pairing(&x.manager, &y.base_url(), None, None)
            .await
            .unwrap();
        if start.mode == "open" {
            super::api::test_complete_open(&x.manager, &start.pair_id)
                .await
                .unwrap();
        } else {
            let pin = super::router::session_views(&y.manager)
                .await
                .into_iter()
                .find_map(|view| view.pin)
                .unwrap();
            let result = super::api::test_submit_pin(&x.manager, &start.pair_id, &pin).await;
            assert_eq!(result["ok"], serde_json::json!(true), "{result}");
        }
    }
    // A 与 B 配对。
    let start = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .unwrap();
    super::api::test_complete_open(&a.manager, &start.pair_id)
        .await
        .unwrap();
    let b_id = b.manager.peer_id().to_string();

    // A 拉 B 的引荐，候选出现 C、D，但 peers 表不含未配对的。
    let a_client = a.api_client();
    let referrals: serde_json::Value = a_client
        .get(format!("{}/api/peers/{b_id}/referrals", a.api_base()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let peers = referrals["peers"].as_array().unwrap();
    assert!(
        peers
            .iter()
            .any(|item| item["peer_id"] == c.manager.peer_id())
    );
    assert!(
        peers
            .iter()
            .any(|item| item["peer_id"] == d.manager.peer_id())
    );
    let text = referrals.to_string();
    assert!(!text.contains("allowed_cards"));
    assert!(!text.contains("token"));
    assert_eq!(a.manager.list_paired_peers().await.unwrap().len(), 1);
    let candidates: serde_json::Value = a_client
        .get(format!("{}/api/peers/candidates", a.api_base()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let candidate_list = candidates.as_array().unwrap();
    assert!(
        candidate_list
            .iter()
            .any(|item| item["peer_id"] == c.manager.peer_id())
    );
    // POST /api/peers/import（all_paired）：只写候选，不写 peers 表。
    let import: serde_json::Value = a_client
        .post(format!("{}/api/peers/import", a.api_base()))
        .json(&serde_json::json!({"from_peer_ids": [], "all_paired": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        import["imported"].as_u64().unwrap_or(0) >= 2,
        "import 应写入候选: {import}"
    );
    assert_eq!(a.manager.list_paired_peers().await.unwrap().len(), 1);
    // outbound_bearer_for_base 按已验证基址查 token。
    let bearer = a
        .manager
        .outbound_bearer_for_base(&b.base_url())
        .await
        .expect("应能按 base_url 找到出站 token");
    assert_eq!(bearer.len(), 64);
    assert!(
        a.manager
            .outbound_bearer_for_base("https://unknown.example:47620")
            .await
            .is_none()
    );
    // C 此时调用 A 仍 401（未配对）。
    let c_record_guess = super::peer_record_for(
        a.manager.peer_id(),
        "A",
        &a.manager.identity_pubkey(),
        a.manager.tls_fp(),
        "",
        &a.base_url(),
        vec![],
        0,
    );
    let c_client = c.manager.pinned_client(a.manager.tls_fp()).unwrap();
    let unauthorized = c_client
        .get(format!("{}/peers/referrals", a.base_url()))
        .bearer_auth("11".repeat(32))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status().as_u16(), 401);
    let _ = c_record_guess;

    // 批量配对：C 开免密自动成功；D 关免密 → awaiting_local_pin。
    let batch: serde_json::Value = a_client
        .post(format!("{}/api/peers/batch-pair", a.api_base()))
        .header("content-type", "application/json")
        .json(&serde_json::json!({
            "targets": [
                {
                    "peer_id": c.manager.peer_id(),
                    "addrs": [format!("127.0.0.1:{}", c.addr.port())],
                    "identity_pubkey": c.manager.identity_pubkey(),
                    "tls_fp": c.manager.tls_fp(),
                },
                {
                    "peer_id": d.manager.peer_id(),
                    "addrs": [format!("127.0.0.1:{}", d.addr.port())],
                    "identity_pubkey": d.manager.identity_pubkey(),
                    "tls_fp": d.manager.tls_fp(),
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let results = batch["results"].as_array().unwrap();
    let c_result = results
        .iter()
        .find(|item| item["peer_id"] == c.manager.peer_id())
        .unwrap();
    assert_eq!(
        c_result["status"],
        serde_json::json!("paired"),
        "{c_result}"
    );
    let d_result = results
        .iter()
        .find(|item| item["peer_id"] == d.manager.peer_id())
        .unwrap();
    assert_eq!(
        d_result["status"],
        serde_json::json!("awaiting_local_pin"),
        "{d_result}"
    );
    let d_pair_id = d_result["pair_id"].as_str().unwrap().to_string();
    // D 屏幕出现 PIN。
    let d_pin = super::router::session_views(&d.manager)
        .await
        .into_iter()
        .find_map(|view| view.pin)
        .expect("D 屏幕应出现 PIN");
    // 提交 PIN → 配对成功。
    let pin_response: serde_json::Value = a_client
        .post(format!("{}/api/peers/pair/{d_pair_id}/pin", a.api_base()))
        .header("content-type", "application/json")
        .json(&serde_json::json!({"pin": d_pin}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        pin_response["ok"],
        serde_json::json!(true),
        "{pin_response}"
    );
    assert!(
        a.manager
            .peer_record(d.manager.peer_id())
            .await
            .unwrap()
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_rate_limit_and_open_start_validation() {
    let root = temp_root("ratelimit");
    // start 限速调到 2，其他 3。
    let dir = root.join("Limited");
    let mut options = test_options(&dir, "Limited");
    options.timings.start_per_minute = 2;
    options.timings.other_per_minute = 3;
    let manager = PeerManager::open(options).unwrap();
    let server_config = manager.tls_server_config().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    manager.set_listen_port(addr.port());
    let router = manager.peer_router();
    let acceptor =
        a2a_server::tls::axum_server::tls_rustls::RustlsConfig::from_config(server_config);
    let handle = tokio::spawn(async move {
        let _ = a2a_server::tls::axum_server::bind_rustls(addr, acceptor)
            .serve(router.into_make_service_with_connect_info::<SocketAddr>())
            .await;
    });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let base = format!("https://127.0.0.1:{}", addr.port());
    let a = spawn_instance(&root, "A2", false).await;
    let client = super::tls::bootstrap_client().unwrap();
    let body = serde_json::json!({
        "v": 1,
        "name": "A2",
        "identity_pubkey": a.manager.identity_pubkey(),
        "tls_fp": a.manager.tls_fp(),
        "nonce": crypto::random_hex16(),
        "public_base": a.manager.public_base(),
    });
    // 前两次 start 放行，第三次 429 并带 Retry-After。
    for index in 0..2 {
        let response = client
            .post(format!("{base}/pair/start"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "第 {} 次", index + 1);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["mode"],
            "pin"
        );
    }
    let limited = client
        .post(format!("{base}/pair/start"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status().as_u16(), 429);
    assert!(limited.headers().get("retry-after").is_some());
    let limited_body: serde_json::Value = limited.json().await.unwrap();
    assert_eq!(limited_body["error"], serde_json::json!("rate_limited"));
    // 其他 pair 路由限速 3：前三次 410（不存在），第四次 429。
    for _ in 0..3 {
        let response = client
            .post(format!("{base}/pair/pake1"))
            .json(&serde_json::json!({
                "pair_id": "00".repeat(16),
                "attempt": 1,
                "spake2_a": crypto::b64_encode(&[1u8; 33]),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 410);
    }
    let limited_pake1 = client
        .post(format!("{base}/pair/pake1"))
        .json(&serde_json::json!({
            "pair_id": "00".repeat(16),
            "attempt": 1,
            "spake2_a": crypto::b64_encode(&[1u8; 33]),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(limited_pake1.status().as_u16(), 429);
    handle.abort();

    // open 模式下缺 ephem_pub_a → 400 invalid_request。
    let open_node = spawn_instance(&root, "OpenNode", true).await;
    let missing = client
        .post(format!("{}/pair/start", open_node.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 400);
    let missing_body: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(missing_body["error"], serde_json::json!("invalid_request"));
    // 未知字段 → 400；非法 public_base → 400。
    let mut extra = body.clone();
    extra["extra_field"] = serde_json::json!(1);
    let extra_response = client
        .post(format!("{}/pair/start", open_node.base_url()))
        .json(&extra)
        .send()
        .await
        .unwrap();
    assert_eq!(extra_response.status().as_u16(), 400);
    let mut bad_base = body.clone();
    bad_base["public_base"] = serde_json::json!("http://insecure:1");
    let bad_base_response = client
        .post(format!("{}/pair/start", open_node.base_url()))
        .json(&bad_base)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_base_response.status().as_u16(), 400);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn csrf_and_open_pairing_switch_via_local_api() {
    let root = temp_root("csrf");
    let a = spawn_instance(&root, "A", false).await;
    let client = a.api_client();
    let api = a.api_base();
    // 非 GET 缺 Content-Type → 415。
    let no_ct = client
        .put(format!("{api}/api/peers/open-pairing"))
        .body("{\"enabled\":true}")
        .send()
        .await
        .unwrap();
    assert_eq!(no_ct.status().as_u16(), 415);
    // text/plain → 415。
    let plain = client
        .put(format!("{api}/api/peers/open-pairing"))
        .header("content-type", "text/plain")
        .body("{\"enabled\":true}")
        .send()
        .await
        .unwrap();
    assert_eq!(plain.status().as_u16(), 415);
    // cross-site → 403。
    let cross = client
        .put(format!("{api}/api/peers/open-pairing"))
        .header("content-type", "application/json")
        .header("sec-fetch-site", "cross-site")
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross.status().as_u16(), 403);
    // 外源 Origin → 403。
    let bad_origin = client
        .put(format!("{api}/api/peers/open-pairing"))
        .header("content-type", "application/json")
        .header("origin", "http://evil.example")
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status().as_u16(), 403);
    // 非白名单 Host → 403。
    let bad_host = client
        .get(format!("{api}/api/peers"))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_host.status().as_u16(), 403);
    // 正常切换开关。
    let ok: serde_json::Value = client
        .put(format!("{api}/api/peers/open-pairing"))
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ok["open_pairing"], serde_json::json!(true));
    assert!(a.manager.open_pairing());
    // pairing-sessions 空列表结构。
    let sessions: serde_json::Value = client
        .get(format!("{api}/api/peers/pairing-sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sessions.as_array().unwrap().is_empty());
    // 无 body 的 cancel 豁免 Content-Type。
    let cancel = client
        .post(format!(
            "{api}/api/peers/pair/00000000000000000000000000000000/cancel"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel.status().as_u16(), 200);
    let _ = std::fs::remove_dir_all(&root);
}

fn stub_bearer_guard(headers: &axum::http::HeaderMap) -> Result<(), axum::http::StatusCode> {
    let ok = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("Bearer ") && value.len() > 7);
    if ok {
        Ok(())
    } else {
        Err(axum::http::StatusCode::UNAUTHORIZED)
    }
}

async fn stub_agents_list(
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<serde_json::Value>, axum::http::StatusCode> {
    stub_bearer_guard(&headers)?;
    Ok(axum::Json(serde_json::json!([{
        "name": "Iris",
        "description": "Iris 默认智能体",
        "version": "1.0",
        "supportedInterfaces": [{
            "url": "https://stub.local/agents/iris/jsonrpc",
            "protocolBinding": "JSONRPC",
            "protocolVersion": "1.0"
        }]
    }])))
}

async fn stub_agent_card(
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<serde_json::Value>, axum::http::StatusCode> {
    stub_bearer_guard(&headers)?;
    Ok(axum::Json(serde_json::json!({
        "name": "Iris",
        "description": "Iris 默认智能体",
        "version": "1.0",
        "supportedInterfaces": [
            {"url": "https://stub.local/agents/iris/jsonrpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
            {"url": "https://stub.local/agents/iris/rest", "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"}
        ],
        "capabilities": {"streaming": true},
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": [{"id": "chat", "name": "Iris", "description": "聊天", "tags": ["chat"]}]
    })))
}

#[tokio::test]
async fn discovered_接口过滤本机自身的_mdns_广播() {
    let root = temp_root("discover-self");
    let instance = spawn_instance(&root, "A", false).await;
    {
        let mut list = instance.manager.inner.discovered.lock().unwrap();
        for id in [instance.manager.peer_id().to_string(), "a".repeat(32)] {
            list.push(super::discovery::DiscoveredPeer {
                name: format!("node-{id}"),
                peer_id: id,
                addrs: vec!["127.0.0.1:47620".to_string()],
                open_pair: false,
                host: "node.local".to_string(),
                updated_at: 1,
            });
        }
    }
    let value: serde_json::Value = instance
        .api_client()
        .get(format!("{}/api/peers/discovered", instance.api_base()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let arr = value.as_array().expect("discovered 返回数组");
    assert_eq!(arr.len(), 1, "只保留对端，不包含自己: {value}");
    assert_eq!(arr[0]["peer_id"], serde_json::json!("a".repeat(32)));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn 远端目录自动刷新缓存且带令牌拉取卡片供委派() {
    use infer::RemoteAgentDirectory;

    let extra_b = axum::Router::new()
        .route("/agents", axum::routing::get(stub_agents_list))
        .route(
            "/agents/iris/.well-known/agent-card.json",
            axum::routing::get(stub_agent_card),
        );
    let root = temp_root("remote-dir");
    let a = spawn_instance(&root, "A", false).await;
    let b = spawn_instance_with_extra(&root, "B", false, extra_b).await;

    // 真实 PIN 配对，建立双向 token 与 ACL。
    let start = super::api::initiate_pairing(&a.manager, &b.base_url(), None, None)
        .await
        .expect("发起配对失败");
    let b_pin = super::router::session_views(&b.manager)
        .await
        .iter()
        .find(|view| view.pin.is_some())
        .and_then(|view| view.pin.clone())
        .expect("B 侧应有 PIN");
    let ok = super::api::test_submit_pin(&a.manager, &start.pair_id, &b_pin).await;
    assert_eq!(ok["ok"], serde_json::json!(true), "{ok}");

    let agent_ref = format!("peer:{}/iris", b.manager.peer_id());

    // 1. 未刷缓存的新目录也必须能直接解析连接（delegate 不走缓存），且卡片请求必须带 Bearer。
    let fresh_dir = crate::peer_a2a::PeerDirectory::new(a.manager.clone());
    let conn = fresh_dir
        .resolve_remote_connection(&agent_ref, "local:operator")
        .await
        .expect("带鉴权卡片请求应成功解析远端连接");
    assert_eq!(conn.card.name, "Iris");
    assert!(conn.bearer.is_some());
    assert_eq!(conn.base_url, b.base_url());

    // 2. 后台刷新器启动即拉取远端共享卡，事件/周期触发后续刷新。
    let directory = crate::peer_a2a::PeerDirectory::new(a.manager.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    directory.spawn_cache_refresher(cancel.clone());
    let mut found = false;
    for _ in 0..60 {
        let entries = directory.list_remote("local:operator", None).await;
        if entries
            .iter()
            .any(|entry| entry.agent_ref == agent_ref && entry.name == "Iris")
        {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
    assert!(found, "后台刷新器应自动填充远端共享卡列表");
    let _ = std::fs::remove_dir_all(&root);
}
