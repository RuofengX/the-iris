//! 内存 mock 后端：单测不依赖 Podman 与网络。
//!
//! 容器生命周期与 exec 都是内存模拟；文件操作仍使用真实宿主临时目录，
//! 以便直接验证路径校验、符号链接逃逸与读写行为。

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::ExecInspectResponse;
use futures::StreamExt;
use futures::channel::mpsc;
use tokio::io::AsyncWrite;
use tokio::sync::Semaphore;

use super::{
    BackendError, ContainerBackend, ContainerInfo, ContainerSpec, ExecHandle, ImageAction,
    archive_exists, decide_image_action,
};
use crate::tenant::{LABEL_MANAGED, LABEL_SPEC, LABEL_TENANT, MANAGED_VALUE};

/// 脚本匹配计划：用于模拟命令输出与行为。
#[derive(Debug, Clone, Default)]
pub struct MockPlan {
    /// stdout 内容。
    pub stdout: Vec<u8>,
    /// stderr 内容。
    pub stderr: Vec<u8>,
    /// 退出码。
    pub exit_code: i64,
    /// 是否保持运行直到测试推输出/结束或 kill。
    pub hang: bool,
    /// start_exec 是否卡住，用于模拟取消落在启动 exec 期间的竞态。
    pub start_hang: bool,
}

impl MockPlan {
    /// 立即成功并输出指定 stdout。
    pub fn stdout(text: &str, exit_code: i64) -> Self {
        Self {
            stdout: text.as_bytes().to_vec(),
            exit_code,
            ..Self::default()
        }
    }

    /// 同时有 stdout 与 stderr。
    pub fn outputs(stdout: &str, stderr: &str, exit_code: i64) -> Self {
        Self {
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            exit_code,
            hang: false,
            start_hang: false,
        }
    }

    /// 一直运行，直到测试调用 finish 或 kill。
    pub fn hang() -> Self {
        Self {
            hang: true,
            ..Self::default()
        }
    }

    /// 启动 exec 时卡住，用于测试取消 start_exec。
    pub fn start_hang() -> Self {
        Self {
            start_hang: true,
            ..Self::default()
        }
    }
}

struct MockExec {
    container: String,
    dir: Option<String>,
    running: bool,
    exit_code: Option<i64>,
    sender: Option<mpsc::UnboundedSender<LogOutput>>,
    stdin: Arc<Mutex<Vec<u8>>>,
}

#[derive(Default)]
struct MockState {
    containers: HashMap<String, ContainerInfo>,
    next_container: u64,
    creates: usize,
    pulls: usize,
    /// 归档导入调用记录 `(镜像名, 归档路径)`。
    imports: Vec<(String, String)>,
    fail_next_import: bool,
    stops: Vec<String>,
    removes: Vec<String>,
    fail_next_stop: HashSet<String>,
    fail_next_remove: HashSet<String>,
    image_missing: HashSet<String>,
    execs: HashMap<String, MockExec>,
    exec_order: Vec<String>,
    next_exec: u64,
    start_attempts: usize,
    kill_calls: Vec<(String, String)>,
    plans: Vec<(String, MockPlan)>,
    /// 下一次 `inspect_container` 的闸门：(已进入信号, 放行信号)。
    inspect_gate: Option<(Arc<Semaphore>, Arc<Semaphore>)>,
}

/// 内存 mock 后端。
#[derive(Clone, Default)]
pub struct MockBackend {
    state: Arc<Mutex<MockState>>,
}

impl MockBackend {
    /// 新建 mock 后端。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// 实际创建容器的次数。
    pub fn creates(&self) -> usize {
        self.lock().creates
    }

    /// 拉取镜像的次数。
    pub fn pulls(&self) -> usize {
        self.lock().pulls
    }

    /// 从归档导入镜像的调用记录 `(镜像名, 归档路径)`（失败的也记）。
    pub fn imports(&self) -> Vec<(String, String)> {
        self.lock().imports.clone()
    }

    /// 下一次归档导入失败（只失败一次）。
    pub fn fail_import(&self) {
        self.lock().fail_next_import = true;
    }

    /// 停止调用记录。
    pub fn stops(&self) -> Vec<String> {
        self.lock().stops.clone()
    }

    /// 删除调用记录。
    pub fn removes(&self) -> Vec<String> {
        self.lock().removes.clone()
    }

    /// 下一次对指定容器的停止调用失败（只失败一次）。
    pub fn fail_next_stop(&self, name: &str) {
        self.lock().fail_next_stop.insert(name.to_string());
    }

    /// 下一次对指定容器的删除调用失败（只失败一次）。
    pub fn fail_next_remove(&self, name: &str) {
        self.lock().fail_next_remove.insert(name.to_string());
    }

    /// start_exec 开始过的次数（包含卡住中的调用）。
    pub fn start_attempts(&self) -> usize {
        self.lock().start_attempts
    }

    /// 当前容器名列表。
    pub fn container_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.lock().containers.keys().cloned().collect();
        names.sort();
        names
    }

    /// 按名字查容器。
    pub fn container(&self, name: &str) -> Option<ContainerInfo> {
        self.lock().containers.get(name).cloned()
    }

    /// 手工插入一个容器（用于对账测试），返回容器 id。
    pub fn insert_container(
        &self,
        name: &str,
        labels: HashMap<String, String>,
        running: bool,
    ) -> String {
        let mut state = self.lock();
        state.next_container += 1;
        let id = format!("mock-pre-{}", state.next_container);
        state.containers.insert(
            name.to_string(),
            ContainerInfo {
                name: name.to_string(),
                id: id.clone(),
                running,
                labels,
            },
        );
        id
    }

    /// 标记镜像缺失（模拟本地没有镜像）。
    pub fn set_image_missing(&self, image: &str) {
        self.lock().image_missing.insert(image.to_string());
    }

    /// 添加脚本行为规则：脚本包含 `needle` 时使用 `plan`（后添加优先）。
    pub fn add_plan(&self, needle: &str, plan: MockPlan) {
        self.lock().plans.push((needle.to_string(), plan));
    }

    /// 让下一次 `inspect_container` 卡住，直到测试放行；用于制造与空闲回收的
    /// 确定性竞态。返回（已进入信号, 放行信号）。
    pub fn hang_next_inspect(&self) -> (Arc<Semaphore>, Arc<Semaphore>) {
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        self.lock().inspect_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    /// 最近一次启动的 exec id。
    pub fn last_exec_id(&self) -> Option<String> {
        self.lock().exec_order.last().cloned()
    }

    /// 某次 exec 已写入的标准输入字节。
    pub fn stdin_bytes(&self, exec_id: &str) -> Vec<u8> {
        self.lock()
            .execs
            .get(exec_id)
            .map(|exec| {
                exec.stdin
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
            })
            .unwrap_or_default()
    }

    /// kill 调用记录 `(容器, pid 文件)`。
    pub fn kill_calls(&self) -> Vec<(String, String)> {
        self.lock().kill_calls.clone()
    }

    /// 运行中的 exec 数。
    pub fn running_execs(&self) -> usize {
        self.lock()
            .execs
            .values()
            .filter(|exec| exec.running)
            .count()
    }

    /// 向运行中的 exec 推一块输出。
    pub fn push_output(&self, exec_id: &str, chunk: LogOutput) -> bool {
        let state = self.lock();
        match state
            .execs
            .get(exec_id)
            .and_then(|exec| exec.sender.as_ref())
        {
            Some(sender) => sender.unbounded_send(chunk).is_ok(),
            None => false,
        }
    }

    /// 结束一个运行中的 exec，设置退出码并关闭输出流。
    pub fn finish_exec(&self, exec_id: &str, exit_code: i64) {
        let mut state = self.lock();
        if let Some(exec) = state.execs.get_mut(exec_id) {
            exec.running = false;
            exec.exit_code = Some(exit_code);
            exec.sender = None;
        }
    }

    /// 按租户与规格指纹构造标签（对账测试用）。
    pub fn labels_for(tenant: &str, fingerprint: &str) -> HashMap<String, String> {
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGED.to_string(), MANAGED_VALUE.to_string());
        labels.insert(LABEL_TENANT.to_string(), tenant.to_string());
        labels.insert(LABEL_SPEC.to_string(), fingerprint.to_string());
        labels
    }
}

struct MockInput {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl AsyncWrite for MockInput {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl ContainerBackend for MockBackend {
    async fn ensure_container(&self, spec: &ContainerSpec) -> Result<ContainerInfo, BackendError> {
        let (replace_existing, image_missing) = {
            let mut state = self.lock();
            let mut replace_existing = false;
            if let Some(existing) = state.containers.get(&spec.name).cloned() {
                let managed =
                    existing.labels.get(LABEL_MANAGED).map(String::as_str) == Some(MANAGED_VALUE);
                if !managed {
                    return Err(BackendError::Runtime(format!(
                        "容器名 {} 已被非 boxes 容器占用，拒绝接管或删除",
                        spec.name
                    )));
                }
                let same_tenant = existing.labels.get(LABEL_TENANT).map(String::as_str)
                    == Some(spec.tenant.as_str());
                let same_spec = existing.labels.get(LABEL_SPEC).map(String::as_str)
                    == Some(spec.fingerprint.as_str());
                if same_tenant && same_spec {
                    if existing.running {
                        return Ok(existing);
                    }
                    let mut updated = existing;
                    updated.running = true;
                    state.containers.insert(spec.name.clone(), updated.clone());
                    return Ok(updated);
                }
                replace_existing = true;
            }
            let image_missing = state.image_missing.contains(&spec.image);
            (replace_existing, image_missing)
        };
        if image_missing {
            // 与生产后端同一套顺序：本地缺失 → 归档存在则导入 → allow_pull 才拉取。
            let archive_present = archive_exists(spec.image_archive.as_deref()).await;
            match decide_image_action(false, archive_present, spec.allow_pull) {
                ImageAction::Present => {}
                ImageAction::ImportArchive => {
                    let archive = spec.image_archive.as_deref().ok_or_else(|| {
                        BackendError::ImageMissing {
                            image: spec.image.clone(),
                        }
                    })?;
                    self.import_image(&spec.image, archive).await?;
                }
                ImageAction::Pull => {
                    let mut state = self.lock();
                    state.pulls += 1;
                    state.image_missing.remove(&spec.image);
                }
                ImageAction::Missing => {
                    return Err(BackendError::ImageMissing {
                        image: spec.image.clone(),
                    });
                }
            }
        }
        let mut state = self.lock();
        if replace_existing {
            state.containers.remove(&spec.name);
            state.removes.push(spec.name.clone());
        }
        state.creates += 1;
        state.next_container += 1;
        let info = ContainerInfo {
            name: spec.name.clone(),
            id: format!("mock-{}", state.next_container),
            running: true,
            labels: spec.labels.clone(),
        };
        state.containers.insert(spec.name.clone(), info.clone());
        Ok(info)
    }

    async fn import_image(&self, image: &str, archive: &Path) -> Result<(), BackendError> {
        let mut state = self.lock();
        let archive_text = archive.display().to_string();
        state
            .imports
            .push((image.to_string(), archive_text.clone()));
        if state.fail_next_import {
            state.fail_next_import = false;
            return Err(BackendError::ImageImport {
                image: image.to_string(),
                archive: archive_text,
                message: "模拟导入失败".to_string(),
            });
        }
        state.image_missing.remove(image);
        Ok(())
    }

    async fn inspect_container(&self, name: &str) -> Result<Option<ContainerInfo>, BackendError> {
        let gate = self.lock().inspect_gate.take();
        if let Some((entered, release)) = gate {
            entered.add_permits(1);
            let _ = release.acquire().await;
        }
        Ok(self.lock().containers.get(name).cloned())
    }

    async fn list_managed_containers(&self) -> Result<Vec<ContainerInfo>, BackendError> {
        Ok(self
            .lock()
            .containers
            .values()
            .filter(|info| {
                info.labels.get(LABEL_MANAGED).map(String::as_str) == Some(MANAGED_VALUE)
            })
            .cloned()
            .collect())
    }

    async fn stop_container(&self, name: &str) -> Result<(), BackendError> {
        let mut state = self.lock();
        if state.fail_next_stop.remove(name) {
            return Err(BackendError::Runtime(format!("模拟停止失败: {name}")));
        }
        if let Some(container) = state.containers.get_mut(name) {
            container.running = false;
        }
        state.stops.push(name.to_string());
        Ok(())
    }

    async fn remove_container(&self, name: &str) -> Result<(), BackendError> {
        let mut state = self.lock();
        if state.fail_next_remove.remove(name) {
            return Err(BackendError::Runtime(format!("模拟删除失败: {name}")));
        }
        state.containers.remove(name);
        state.removes.push(name.to_string());
        for exec in state.execs.values_mut() {
            if exec.container == name && exec.running {
                exec.running = false;
                exec.exit_code = Some(137);
                exec.sender = None;
            }
        }
        Ok(())
    }

    async fn start_exec(
        &self,
        container: &str,
        options: CreateExecOptions<String>,
    ) -> Result<ExecHandle, BackendError> {
        let cmd = options.cmd.unwrap_or_default();
        let dir;
        let script;
        let plan;
        {
            let mut state = self.lock();
            if !state.containers.contains_key(container) {
                return Err(BackendError::ContainerNotFound(container.to_string()));
            }
            let parsed = if cmd.len() >= 6 && cmd[0] == "/bin/sh" && cmd[2].contains("boxes") {
                (Some(cmd[4].clone()), cmd[5].clone())
            } else {
                let found = cmd.iter().find_map(|argument| {
                    if argument.starts_with("/tmp/boxes-") && argument.ends_with("/pid") {
                        Path::new(argument)
                            .parent()
                            .map(|parent| parent.display().to_string())
                    } else {
                        None
                    }
                });
                (found, cmd.join(" "))
            };
            dir = parsed.0;
            script = parsed.1;
            plan = state
                .plans
                .iter()
                .rev()
                .find(|(needle, _)| script.contains(needle.as_str()))
                .map(|(_, plan)| plan.clone())
                .unwrap_or_default();
            state.start_attempts += 1;
        }
        if plan.start_hang {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        let mut state = self.lock();
        if !state.containers.contains_key(container) {
            return Err(BackendError::ContainerNotFound(container.to_string()));
        }
        state.next_exec += 1;
        let exec_id = format!("exec-{}", state.next_exec);
        let (sender, receiver) = mpsc::unbounded::<LogOutput>();
        let stdin = Arc::new(Mutex::new(Vec::new()));
        let (running, exit_code, stored_sender) = if plan.hang {
            (true, None, Some(sender))
        } else {
            if !plan.stdout.is_empty() {
                let _ = sender.unbounded_send(LogOutput::StdOut {
                    message: plan.stdout.clone().into(),
                });
            }
            if !plan.stderr.is_empty() {
                let _ = sender.unbounded_send(LogOutput::StdErr {
                    message: plan.stderr.clone().into(),
                });
            }
            drop(sender);
            (false, Some(plan.exit_code), None)
        };
        state.execs.insert(
            exec_id.clone(),
            MockExec {
                container: container.to_string(),
                dir,
                running,
                exit_code,
                sender: stored_sender,
                stdin: Arc::clone(&stdin),
            },
        );
        state.exec_order.push(exec_id.clone());
        drop(state);

        let stream = receiver.map(Ok::<LogOutput, bollard::errors::Error>);
        let input: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(MockInput { buffer: stdin });
        Ok(ExecHandle {
            exec_id,
            results: StartExecResults::Attached {
                output: Box::pin(stream),
                input,
            },
        })
    }

    async fn inspect_exec(&self, exec_id: &str) -> Result<ExecInspectResponse, BackendError> {
        let state = self.lock();
        match state.execs.get(exec_id) {
            Some(exec) => Ok(ExecInspectResponse {
                running: Some(exec.running),
                exit_code: exec.exit_code,
                ..Default::default()
            }),
            None => Err(BackendError::Runtime(format!("exec {exec_id} 不存在"))),
        }
    }

    async fn kill_process_group(
        &self,
        container: &str,
        pid_file: &str,
    ) -> Result<(), BackendError> {
        let mut state = self.lock();
        state
            .kill_calls
            .push((container.to_string(), pid_file.to_string()));
        let dir = Path::new(pid_file)
            .parent()
            .map(|parent| parent.display().to_string());
        for exec in state.execs.values_mut() {
            if exec.container == container && exec.dir == dir && exec.running {
                exec.running = false;
                exec.exit_code = Some(137);
                exec.sender = None;
            }
        }
        Ok(())
    }
}
