//! 局域网发现：`mdns-sd` 广播与浏览 `_iris._tcp.local.`，以及手动地址解析（PRD 4）。
//!
//! mDNS 只用于展示与地址提示，`pid` 与 `open_pair` TXT 字段都是未认证提示；
//! 真正身份以配对时确认过的完整公钥与证书指纹为准。

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};

use super::PeerManager;
use super::store::{CandidateRecord, now_secs};

/// 服务类型。
pub const SERVICE_TYPE: &str = "_iris._tcp.local.";

/// mDNS 浏览到的附近设备。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPeer {
    /// 设备名（mDNS 实例名）。
    pub name: String,
    /// `peer_id`（来自 TXT `pid`，未认证提示）。
    pub peer_id: String,
    /// 地址候选（`host:port`）。
    pub addrs: Vec<String>,
    /// 对端声明的 `open_pair` 开关（未认证提示）。
    pub open_pair: bool,
    /// 主机名（`<name>.local`）。
    pub host: String,
    /// 最后更新时间。
    pub updated_at: i64,
}

/// mDNS 守护句柄：关停时一并清理广播。
pub struct MdnsHandle {
    /// `mdns-sd` 守护进程。
    pub daemon: ServiceDaemon,
    /// 已注册的完整实例名。
    pub fullname: String,
    /// 浏览任务句柄。
    pub browse_task: tokio::task::JoinHandle<()>,
}

impl Drop for MdnsHandle {
    fn drop(&mut self) {
        self.browse_task.abort();
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        let _ = self.daemon.shutdown();
    }
}

/// mDNS 后台初始化超时：超时后降级为手动 IP 配对，不阻塞 `PeerManager::open`。
const MDNS_START_TIMEOUT: Duration = Duration::from_secs(3);

/// `IRIS_PEER_MDNS` 环境变量判断：`0`/`false`（忽略大小写与首尾空白）显式关闭，
/// 未设置或其它值默认允许（仍受 `allow_mdns` 与超时兜底约束）。
pub(crate) fn mdns_env_allows(value: Option<&str>) -> bool {
    !value
        .map(str::trim)
        .is_some_and(|text| text.eq_ignore_ascii_case("0") || text.eq_ignore_ascii_case("false"))
}

/// 异步触发 mDNS 广播与浏览（立即返回，绝不阻塞调用方）。
///
/// `ServiceDaemon::new()` 会同步等守护线程绑 UDP 5353 并加组播组，内网防火墙或
/// 多网卡环境下可能永不返回；因此放到 `spawn_blocking` 并在外层套 3 秒超时。
/// 超时后 `spawn_blocking` 的结果句柄最终在阻塞线程里 drop（自动注销并关闭
/// 守护进程），不会阻塞主线程或 tokio 异步工作线程。
pub(crate) fn start_mdns(manager: &PeerManager) {
    if !mdns_env_allows(std::env::var("IRIS_PEER_MDNS").ok().as_deref()) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        eprintln!("peer：当前无 tokio 运行时，跳过 mDNS 启动，仅保留手动 IP 配对");
        return;
    };
    let weak = Arc::downgrade(&manager.inner);
    let manager_for_blocking = manager.clone();
    runtime.spawn(async move {
        let build_task =
            tokio::task::spawn_blocking(move || build_mdns_handle(&manager_for_blocking));
        match tokio::time::timeout(MDNS_START_TIMEOUT, build_task).await {
            Ok(Ok(Some(handle))) => {
                let mut pending = Some(handle);
                if let Some(inner) = weak.upgrade()
                    && let Ok(mut slot) = inner.mdns.lock()
                    && slot.is_none()
                    && let Some(handle) = pending.take()
                {
                    *slot = Some(handle);
                }
                if let Some(handle) = pending {
                    // 未挂载（manager 已释放或已有句柄）时在阻塞线程里清理。
                    let _ = tokio::task::spawn_blocking(move || drop(handle)).await;
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                eprintln!("peer：mDNS 初始化任务异常结束（{error}），降级为仅手动 IP 配对");
            }
            Err(_) => {
                eprintln!(
                    "peer：mDNS 初始化超过 {MDNS_START_TIMEOUT:?} 未完成，降级为仅手动 IP 配对"
                );
            }
        }
    });
}

/// 在阻塞线程里同步创建并注册 mDNS 守护进程，返回可挂载的句柄。
fn build_mdns_handle(manager: &PeerManager) -> Option<MdnsHandle> {
    let daemon = match ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(error) => {
            eprintln!("peer：mDNS 启动失败（{error}），仅保留手动地址配对");
            return None;
        }
    };
    let addrs: Vec<IpAddr> = super::local_lan_ips();
    let port = manager.listen_port();
    let host = format!("{}.local.", manager.name());
    let properties = [
        ("v", "1".to_string()),
        ("pid", manager.peer_id().to_string()),
        (
            "open_pair",
            if manager.open_pairing() { "1" } else { "0" }.to_string(),
        ),
    ];
    let info = match ServiceInfo::new(
        SERVICE_TYPE,
        manager.name(),
        &host,
        &addrs[..],
        port,
        &properties[..],
    ) {
        Ok(info) => info.enable_addr_auto(),
        Err(error) => {
            eprintln!("peer：mDNS 服务信息构造失败（{error}）");
            return None;
        }
    };
    let fullname = info.get_fullname().to_string();
    if let Err(error) = daemon.register(info) {
        eprintln!("peer：mDNS 注册失败（{error}）");
        let _ = daemon.shutdown();
        return None;
    }
    let receiver = match daemon.browse(SERVICE_TYPE) {
        Ok(receiver) => receiver,
        Err(error) => {
            eprintln!("peer：mDNS 浏览失败（{error}）");
            let _ = daemon.unregister(&fullname);
            let _ = daemon.shutdown();
            return None;
        }
    };
    let manager_clone = manager.clone();
    let (sender, mut receiver_tokio) = tokio::sync::mpsc::unbounded_channel::<ServiceEvent>();
    // mdns-sd 的 Receiver 是阻塞接收：放到阻塞线程里读，转到 tokio 通道。
    std::thread::Builder::new()
        .name("iris-peer-mdns".to_string())
        .spawn(move || {
            while let Ok(event) = receiver.recv() {
                if sender.send(event).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| format!("启动 mDNS 线程失败：{error}"))
        .ok();
    let browse_task = tokio::spawn(async move {
        while let Some(event) = receiver_tokio.recv().await {
            match event {
                ServiceEvent::ServiceResolved(info) => {
                    if let Some(discovered) = resolved_to_discovered(&info) {
                        merge_discovered(&manager_clone, discovered);
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    let instance = mdns_sd::instance_name_unescaped(&fullname).to_string();
                    if let Ok(mut list) = manager_clone.inner.discovered.lock() {
                        list.retain(|item| item.name != instance);
                    }
                    manager_clone.notify_event("discovered_changed");
                }
                _ => {}
            }
        }
    });
    Some(MdnsHandle {
        daemon,
        fullname,
        browse_task,
    })
}

/// 把一条解析到的 mDNS 服务转成候选展示（去回环、去 link-local）。
fn resolved_to_discovered(info: &mdns_sd::ResolvedService) -> Option<DiscoveredPeer> {
    if info.port == 0 {
        return None;
    }
    let mut addrs = Vec::new();
    let mut ips: Vec<IpAddr> = info
        .addresses
        .iter()
        .map(|scoped| scoped.to_ip_addr())
        .filter(|ip| !ip.is_loopback() && !is_link_local(ip))
        .collect();
    ips.sort();
    for ip in ips {
        let formatted = match ip {
            IpAddr::V4(v4) => format!("{v4}:{}", info.port),
            IpAddr::V6(v6) => format!("[{v6}]:{}", info.port),
        };
        super::store::push_addr(&mut addrs, formatted);
    }
    let host = info.host.trim_end_matches('.').to_string();
    if !host.is_empty() {
        super::store::push_addr(&mut addrs, format!("{host}:{}", info.port));
    }
    if addrs.is_empty() {
        return None;
    }
    let peer_id = info
        .get_property_val_str("pid")
        .filter(|pid| is_peer_id(pid))
        .unwrap_or_default()
        .to_string();
    let open_pair = info.get_property_val_str("open_pair") == Some("1");
    let name = mdns_sd::instance_name_unescaped(info.get_fullname()).to_string();
    Some(DiscoveredPeer {
        name,
        peer_id,
        addrs,
        open_pair,
        host,
        updated_at: now_secs(),
    })
}

fn is_link_local(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// 合并一条发现结果并写入候选缓存（去重、同名覆盖）。
pub(crate) fn merge_discovered(manager: &PeerManager, discovered: DiscoveredPeer) {
    {
        let Ok(mut list) = manager.inner.discovered.lock() else {
            return;
        };
        if let Some(existing) = list.iter_mut().find(|item| item.name == discovered.name) {
            *existing = discovered.clone();
        } else {
            list.push(discovered.clone());
        }
    }
    manager.notify_event("discovered_changed");
    if discovered.peer_id.is_empty() || discovered.peer_id == manager.peer_id() {
        return;
    }
    let manager = manager.clone();
    tokio::spawn(async move {
        let candidate = CandidateRecord {
            peer_id: discovered.peer_id.clone(),
            name: discovered.name.clone(),
            identity_pubkey: String::new(),
            tls_fp: String::new(),
            base_url: String::new(),
            addrs: discovered.addrs.clone(),
            source: "mdns".to_string(),
            conflict: false,
            updated_at: now_secs(),
        };
        let _ = manager.store().upsert_candidate(candidate).await;
    });
}

/// 开关变化时重注册 mDNS 服务，更新 `open_pair` TXT。
pub(crate) fn update_open_pair_txt(manager: &PeerManager) {
    let daemon = {
        let Ok(mut slot) = manager.inner.mdns.lock() else {
            return;
        };
        let Some(handle) = slot.take() else {
            return;
        };
        // 保留守护进程，先把旧注册摘掉；浏览任务保留。
        let daemon = handle.daemon.clone();
        let _ = daemon.unregister(&handle.fullname);
        // 把句柄放回去（新注册的 fullname 会写回）。
        *slot = Some(handle);
        daemon
    };
    let addrs: Vec<IpAddr> = super::local_lan_ips();
    let port = manager.listen_port();
    let host = format!("{}.local.", manager.name());
    let properties = [
        ("v", "1".to_string()),
        ("pid", manager.peer_id().to_string()),
        (
            "open_pair",
            if manager.open_pairing() { "1" } else { "0" }.to_string(),
        ),
    ];
    if let Ok(info) = ServiceInfo::new(
        SERVICE_TYPE,
        manager.name(),
        &host,
        &addrs[..],
        port,
        &properties[..],
    ) {
        let info = info.enable_addr_auto();
        let new_fullname = info.get_fullname().to_string();
        if daemon.register(info).is_ok()
            && let Ok(mut slot) = manager.inner.mdns.lock()
            && let Some(handle) = slot.as_mut()
        {
            handle.fullname = new_fullname;
        }
    }
}

/// 读 mDNS 发现的附近设备列表。
pub fn discovered_snapshot(manager: &PeerManager) -> Vec<DiscoveredPeer> {
    manager
        .inner
        .discovered
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default()
}

/// 是否为 32 位小写 hex 的 `peer_id`。
pub fn is_peer_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 手动输入地址解析：`IP:端口`（IPv6 必须 `[...]`）、`host:端口` 或完整 `https://host:port`。
///
/// 返回规范化纯 https origin（不含尾部 `/`）。
pub fn parse_manual_address(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("地址不能为空".to_string());
    }
    if trimmed.contains("://") {
        super::client::normalize_base_url(trimmed)
    } else {
        super::client::normalize_base_url(&format!("https://{trimmed}"))
    }
}

/// 收集本机非回环 IPv4 地址（纯 Rust UDP 路由探测，不调外部命令）。
pub fn local_addresses() -> Vec<IpAddr> {
    let mut set = BTreeSet::new();
    for ip in super::local_lan_ips() {
        set.insert(ip);
    }
    set.into_iter().collect()
}

/// 供测试检查：`MdnsHandle` 需要 `Arc` 时不强求 Clone。
#[allow(dead_code)]
pub(crate) fn _mdns_handle_marker(_: Option<Arc<MdnsHandle>>) {}
