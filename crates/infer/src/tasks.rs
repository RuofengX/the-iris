//! 任务记录持久化：官方 `a2a-server-lf` 的 `TaskStore` 的 SQLite 实现。
//!
//! 每个卡片实例（`agent_id` + `card_instance`）对应一个 [`SqliteTaskStore`] 视图，
//! 视图只读写自己名下的行：不同卡片互相看不到任务，卡片被覆盖或删除后新实例也
//! 看不到旧实例的任务记录。整条 `a2a::Task` 用 `serde_json` 存成一列，不把协议
//! 字段拆成列；另存 `principal`（任务所属主体）与 `depth`（服务端算出的调用深度），
//! 用于重启后恢复 `Shared.task_owners` / `Shared.lineage` 与 `authorize_task` 的
//! 归属判定，以及 `version` 与 `terminal_seq`（进入终态的顺序，用于终态回收）。
//!
//! 语义对齐上游 `InMemoryTaskStore`：
//! - `create` 重复 id 报内部错误；
//! - `update` 允许同终态幂等重写，但不允许终态改成别的状态；
//! - `begin_cancel` 在同一个 SQLite 事务里检查并置为 `CANCELED`，终态返回
//!   `TASK_NOT_CANCELABLE`，不存在返回 `TASK_NOT_FOUND`；
//! - `list` 按 `context_id` / `status` / `status_timestamp_after` 过滤、按 id 排序、
//!   按 `page_size` / `page_token` 分页并截断 `history_length`；`include_artifacts`
//!   与 `tenant` 与上游 `InMemoryTaskStore` 一样不在这里处理（前者由
//!   `DefaultRequestHandler` 在响应前裁掉，后者上游没有租户级隔离）。
//! - `terminal_task_limit` 在每次有任务进入终态时按进入先后回收最早的终态记录，
//!   非终态任务不回收。
//!
//! 新建库文件收紧到 0600、新建父目录 0700（与 `SessionStore` / `cards.rs` 一致）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use a2a::{A2AError, ListTasksRequest, ListTasksResponse, Task, TaskState};
use a2a_server::TaskStore;
use a2a_server::pagination::resolve_page_size;
use a2a_server::task_store::TaskVersion;
use rusqlite::{Connection, OptionalExtension, params};

use crate::executor::Shared;

/// 任务库表结构。
///
/// 主键包含卡片视图（`agent_id` + `card_instance`）：同一张卡片的不同实例（卡片
/// 被覆盖或删除后重建）也天然隔离。`task` 是整条 `a2a::Task` 的 JSON。
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    card_instance TEXT NOT NULL,
    task TEXT NOT NULL,
    principal TEXT,
    depth INTEGER NOT NULL DEFAULT 0,
    version INTEGER NOT NULL,
    terminal_seq INTEGER,
    PRIMARY KEY (agent_id, card_instance, id)
);
CREATE INDEX IF NOT EXISTS tasks_card_view
    ON tasks (agent_id, card_instance, terminal_seq);
";

/// 打开 SQLite 库：父目录不存在时创建（Unix 按 0700），新建的库文件在 Unix 上
/// 收紧到 0600（均受 umask 再收紧）；已存在的目录与文件不改。卡片库与任务库共用
/// 这一处。非 Unix（Windows）不设 POSIX 权限位：用户目录的 ACL 已经把数据隔到
/// 当前用户。
pub(crate) fn open_private(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|error| format!("创建数据库目录失败: {error}"))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建数据库目录失败: {error}"))?;
    }
    #[cfg(unix)]
    let existed = path.exists();
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("收紧数据库文件权限失败: {error}"))?;
    }
    Ok(conn)
}

/// 任务库：所有卡片视图共享的 SQLite 连接。
pub(crate) struct TaskDatabase {
    conn: Mutex<Connection>,
}

/// 一个卡片实例的存储视图（查询条件）。
#[derive(Clone, Copy)]
struct View<'a> {
    agent_id: &'a str,
    card_instance: &'a str,
}

/// 更新事务里读出的任务行：任务 JSON、版本、主体、深度、进入终态的顺序。
type TaskRow = (String, i64, Option<String>, i64, Option<i64>);

impl TaskDatabase {
    /// 打开（或创建）任务库并建表。
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let conn = open_private(path)?;
        conn.execute_batch(SCHEMA)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, A2AError> {
        self.conn
            .lock()
            .map_err(|_| A2AError::internal("任务库锁中毒"))
    }

    /// 按 task id 查最新一条任务记录（跨卡片视图）：返回 `(agent_id, card_instance, task)`。
    pub(crate) fn lookup(&self, task_id: &str) -> Result<Option<(String, String, Task)>, A2AError> {
        let conn = self.lock()?;
        let row: Option<(String, String, String)> = conn
            .query_row(
                "SELECT agent_id, card_instance, task FROM tasks WHERE id = ?1 \
                 ORDER BY terminal_seq IS NULL DESC, terminal_seq DESC LIMIT 1",
                params![task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_error)?;
        match row {
            Some((agent_id, card_instance, text)) => {
                let task: Task = serde_json::from_str(&text).map_err(deserialize_error)?;
                Ok(Some((agent_id, card_instance, task)))
            }
            None => Ok(None),
        }
    }

    fn create(
        &self,
        view: &View<'_>,
        task: Task,
        owner: Option<String>,
        depth: u32,
        terminal_task_limit: Option<usize>,
    ) -> Result<TaskVersion, A2AError> {
        let text = serde_json::to_string(&task).map_err(serialize_error)?;
        let terminal = task.status.state.is_terminal();
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_error)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM tasks WHERE agent_id = ?1 AND card_instance = ?2 AND id = ?3",
                params![view.agent_id, view.card_instance, task.id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        if exists.is_some() {
            return Err(A2AError::internal("task already exists"));
        }
        let terminal_seq = if terminal {
            Some(next_terminal_seq(&tx, view)?)
        } else {
            None
        };
        tx.execute(
            "INSERT INTO tasks (id, agent_id, card_instance, task, principal, depth, version, terminal_seq) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
            params![
                task.id,
                view.agent_id,
                view.card_instance,
                text,
                owner,
                depth as i64,
                terminal_seq,
            ],
        )
        .map_err(db_error)?;
        purge_terminal(&tx, view, terminal_task_limit).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(1)
    }

    fn update(
        &self,
        view: &View<'_>,
        task: Task,
        owner: Option<String>,
        depth: Option<u32>,
        terminal_task_limit: Option<usize>,
    ) -> Result<TaskVersion, A2AError> {
        let text = serde_json::to_string(&task).map_err(serialize_error)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_error)?;
        let row: Option<TaskRow> = tx
            .query_row(
                "SELECT task, version, principal, depth, terminal_seq FROM tasks \
                 WHERE agent_id = ?1 AND card_instance = ?2 AND id = ?3",
                params![view.agent_id, view.card_instance, task.id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?;
        let Some((old_text, version, old_principal, old_depth, old_terminal_seq)) = row else {
            return Err(A2AError::task_not_found(&task.id));
        };
        let old: Task = serde_json::from_str(&old_text).map_err(deserialize_error)?;
        // 终态任务不能再换成别的状态；重复写同一个终态允许（幂等重发）。
        if old.status.state.is_terminal() && old.status.state != task.status.state {
            return Err(A2AError::invalid_request(format!(
                "task {} is in terminal state {:?} and cannot transition to {:?}",
                task.id, old.status.state, task.status.state
            )));
        }
        let retired = !old.status.state.is_terminal() && task.status.state.is_terminal();
        let terminal_seq = if retired {
            Some(next_terminal_seq(&tx, view)?)
        } else {
            old_terminal_seq
        };
        let principal = owner.or(old_principal);
        let depth = depth.unwrap_or(old_depth.max(0) as u32);
        let new_version = version + 1;
        tx.execute(
            "UPDATE tasks SET task = ?1, principal = ?2, depth = ?3, version = ?4, terminal_seq = ?5 \
             WHERE agent_id = ?6 AND card_instance = ?7 AND id = ?8",
            params![
                text,
                principal,
                depth as i64,
                new_version,
                terminal_seq,
                view.agent_id,
                view.card_instance,
                task.id,
            ],
        )
        .map_err(db_error)?;
        if retired {
            purge_terminal(&tx, view, terminal_task_limit).map_err(db_error)?;
        }
        tx.commit().map_err(db_error)?;
        Ok(new_version as TaskVersion)
    }

    fn begin_cancel(
        &self,
        view: &View<'_>,
        task_id: &str,
        owner: Option<String>,
        depth: Option<u32>,
        terminal_task_limit: Option<usize>,
    ) -> Result<Task, A2AError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_error)?;
        let row: Option<(String, i64, Option<String>, i64)> = tx
            .query_row(
                "SELECT task, version, principal, depth FROM tasks \
                 WHERE agent_id = ?1 AND card_instance = ?2 AND id = ?3",
                params![view.agent_id, view.card_instance, task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(db_error)?;
        let Some((old_text, version, old_principal, old_depth)) = row else {
            return Err(A2AError::task_not_found(task_id));
        };
        let mut task: Task = serde_json::from_str(&old_text).map_err(deserialize_error)?;
        if task.status.state.is_terminal() {
            return Err(A2AError::task_not_cancelable(task_id));
        }
        // 当前时间用 SQLite 的 UTC now 生成再解析成协议类型：`a2a-lf` 没有把
        // chrono 暴露出来，这样不必为此新增日期时间依赖。
        let now: String = tx
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |row| {
                row.get(0)
            })
            .map_err(db_error)?;
        let timestamp = now
            .parse()
            .map_err(|_| A2AError::internal("生成任务时间戳失败"))?;
        task.status.state = TaskState::Canceled;
        task.status.timestamp = Some(timestamp);
        let text = serde_json::to_string(&task).map_err(serialize_error)?;
        let principal = owner.or(old_principal);
        let depth = depth.unwrap_or(old_depth.max(0) as u32);
        let new_version = version + 1;
        let terminal_seq = next_terminal_seq(&tx, view)?;
        tx.execute(
            "UPDATE tasks SET task = ?1, principal = ?2, depth = ?3, version = ?4, terminal_seq = ?5 \
             WHERE agent_id = ?6 AND card_instance = ?7 AND id = ?8",
            params![
                text,
                principal,
                depth as i64,
                new_version,
                terminal_seq,
                view.agent_id,
                view.card_instance,
                task_id,
            ],
        )
        .map_err(db_error)?;
        purge_terminal(&tx, view, terminal_task_limit).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(task)
    }

    fn get(&self, view: &View<'_>, task_id: &str) -> Result<Option<Task>, A2AError> {
        let conn = self.lock()?;
        let text: Option<String> = conn
            .query_row(
                "SELECT task FROM tasks WHERE agent_id = ?1 AND card_instance = ?2 AND id = ?3",
                params![view.agent_id, view.card_instance, task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        match text {
            Some(text) => Ok(Some(
                serde_json::from_str(&text).map_err(deserialize_error)?,
            )),
            None => Ok(None),
        }
    }

    fn list(&self, view: &View<'_>, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        let conn = self.lock()?;
        let mut statement = conn
            .prepare("SELECT task FROM tasks WHERE agent_id = ?1 AND card_instance = ?2")
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![view.agent_id, view.card_instance], |row| {
                row.get::<_, String>(0)
            })
            .map_err(db_error)?;
        let mut tasks: Vec<Task> = Vec::new();
        for row in rows {
            let text = row.map_err(db_error)?;
            let task: Task = serde_json::from_str(&text).map_err(deserialize_error)?;
            if !matches_list_filter(&task, req) {
                continue;
            }
            tasks.push(task);
        }
        drop(statement);
        tasks.sort_by(|a, b| a.id.cmp(&b.id));

        // 分页与上游 `InMemoryTaskStore` 同一套偏移语义。
        let page_size = resolve_page_size(req.page_size);
        let start = match req.page_token.as_deref() {
            Some(token) => token
                .parse::<usize>()
                .map_err(|_| A2AError::invalid_params("invalid page token"))?,
            None => 0,
        };
        let total_size = tasks.len();
        let start = start.min(total_size);
        let end = start.saturating_add(page_size).min(total_size);
        let mut page: Vec<Task> = tasks[start..end].to_vec();
        for task in &mut page {
            apply_history_length(task, req.history_length);
        }
        let next_page_token = if end < total_size {
            end.to_string()
        } else {
            String::new()
        };
        Ok(ListTasksResponse {
            tasks: page,
            next_page_token,
            page_size: page_size as i32,
            total_size: total_size as i32,
        })
    }

    /// 该卡片视图现有的终态任务 id（按进入终态先后，最早在前）。
    fn terminal_ids(&self, view: &View<'_>) -> Result<Vec<String>, A2AError> {
        let conn = self.lock()?;
        let mut statement = conn
            .prepare(
                "SELECT id FROM tasks WHERE agent_id = ?1 AND card_instance = ?2 \
                 AND terminal_seq IS NOT NULL ORDER BY terminal_seq ASC",
            )
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![view.agent_id, view.card_instance], |row| {
                row.get::<_, String>(0)
            })
            .map_err(db_error)?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(db_error)?);
        }
        Ok(ids)
    }

    /// 启动时把终态记录按上限裁剪（配置上限调小时保持一致）。
    fn trim_terminal(&self, view: &View<'_>, limit: usize) -> Result<(), A2AError> {
        let conn = self.lock()?;
        purge_terminal(&conn, view, Some(limit)).map_err(db_error)
    }

    /// 清掉不属于当前任何卡片实例的孤立任务记录（卡片被删或覆盖后，旧实例的
    /// 记录在下次启动装载时清理；运行期不删，在跑的旧任务仍能写自己的记录）。
    pub(crate) fn purge_orphans(&self, live: &HashMap<String, String>) -> Result<(), A2AError> {
        let pairs: Vec<(String, String)> = {
            let conn = self.lock()?;
            let mut statement = conn
                .prepare("SELECT DISTINCT agent_id, card_instance FROM tasks")
                .map_err(db_error)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(db_error)?;
            let mut pairs = Vec::new();
            for row in rows {
                pairs.push(row.map_err(db_error)?);
            }
            pairs
        };
        let conn = self.lock()?;
        for (agent_id, card_instance) in pairs {
            if live
                .get(&agent_id)
                .is_some_and(|current| current == &card_instance)
            {
                continue;
            }
            conn.execute(
                "DELETE FROM tasks WHERE agent_id = ?1 AND card_instance = ?2",
                params![agent_id, card_instance],
            )
            .map_err(db_error)?;
        }
        Ok(())
    }

    /// 启动时把当前卡片实例名下仍处于非终态（如 working）的任务统一标记为失败：
    /// 这些任务属于已崩溃/退出的旧进程，不可能再收到结果，若不清掉会永久显示 working。
    /// 保留 principal/depth 供后续 `restore_shared` 恢复归属鉴权，并纳入终态数量上限回收。
    /// 返回本次收尾的任务数。
    pub(crate) fn fail_interrupted(
        &self,
        live: &HashMap<String, String>,
        terminal_task_limit: Option<usize>,
    ) -> Result<usize, A2AError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_error)?;
        let rows: Vec<(String, String, String, String)> = {
            let mut statement = tx
                .prepare(
                    "SELECT id, agent_id, card_instance, task FROM tasks                      WHERE terminal_seq IS NULL",
                )
                .map_err(db_error)?;
            let mapped = statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .map_err(db_error)?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item.map_err(db_error)?);
            }
            out
        };

        let mut touched_pairs: Vec<(String, String)> = Vec::new();
        let mut failed_count = 0usize;
        for (id, agent_id, card_instance, raw_task) in rows {
            if !live
                .get(&agent_id)
                .is_some_and(|current| current == &card_instance)
            {
                continue;
            }
            let mut task: Task = serde_json::from_str(&raw_task).map_err(deserialize_error)?;
            if task.status.state.is_terminal() {
                continue;
            }
            task.status.state = TaskState::Failed;
            task.status.message = Some(a2a::Message::new(
                a2a::Role::Agent,
                vec![a2a::Part::text("进程重启，任务中断")],
            ));
            let text = serde_json::to_string(&task).map_err(serialize_error)?;
            let view = View {
                agent_id: &agent_id,
                card_instance: &card_instance,
            };
            let seq = next_terminal_seq(&tx, &view)?;
            tx.execute(
                "UPDATE tasks SET task = ?1, version = version + 1, terminal_seq = ?2                  WHERE agent_id = ?3 AND card_instance = ?4 AND id = ?5 AND terminal_seq IS NULL",
                params![text, seq, agent_id, card_instance, id],
            )
            .map_err(db_error)?;
            if !touched_pairs.contains(&(agent_id.clone(), card_instance.clone())) {
                touched_pairs.push((agent_id, card_instance));
            }
            failed_count += 1;
        }
        for (agent_id, card_instance) in &touched_pairs {
            let view = View {
                agent_id: agent_id.as_str(),
                card_instance: card_instance.as_str(),
            };
            purge_terminal(&tx, &view, terminal_task_limit).map_err(db_error)?;
        }
        tx.commit().map_err(db_error)?;
        Ok(failed_count)
    }

    /// 把库里当前卡片实例名下的任务归属与谱系恢复到 `Shared`。
    pub(crate) fn restore_shared(
        &self,
        live: &HashMap<String, String>,
        shared: &Shared,
    ) -> Result<(), A2AError> {
        let rows: Vec<(String, String, i64, String, String)> = {
            let conn = self.lock()?;
            let mut statement = conn
                .prepare(
                    "SELECT id, principal, depth, agent_id, card_instance FROM tasks \
                     WHERE principal IS NOT NULL",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .map_err(db_error)?;
            let mut rows_out = Vec::new();
            for row in rows {
                rows_out.push(row.map_err(db_error)?);
            }
            rows_out
        };
        for (task_id, owner, depth, agent_id, card_instance) in rows {
            if live
                .get(&agent_id)
                .is_some_and(|current| current == &card_instance)
            {
                shared.restore_task(&task_id, &owner, depth.max(0) as u32);
            }
        }
        Ok(())
    }
}

/// 一个卡片实例的任务存储视图：只看见 `agent_id` + `card_instance` 名下的行。
pub(crate) struct SqliteTaskStore {
    db: Arc<TaskDatabase>,
    shared: Arc<Shared>,
    agent_id: String,
    card_instance: String,
    terminal_task_limit: Option<usize>,
}

impl SqliteTaskStore {
    /// 建一个卡片实例的视图；有上限时先把库里已有的终态记录按同一规则裁剪。
    pub(crate) fn new(
        db: Arc<TaskDatabase>,
        shared: Arc<Shared>,
        agent_id: String,
        card_instance: String,
        terminal_task_limit: Option<usize>,
    ) -> Result<Self, A2AError> {
        let store = Self {
            db,
            shared,
            agent_id,
            card_instance,
            terminal_task_limit,
        };
        if let Some(limit) = terminal_task_limit {
            store.db.trim_terminal(&store.view(), limit)?;
        }
        Ok(store)
    }

    fn view(&self) -> View<'_> {
        View {
            agent_id: &self.agent_id,
            card_instance: &self.card_instance,
        }
    }

    /// 该卡片视图里现有的终态任务 id（按进入终态顺序），用于恢复
    /// `SanitizingTaskStore` 的回收队列。
    pub(crate) fn terminal_task_ids(&self) -> Result<Vec<String>, A2AError> {
        self.db.terminal_ids(&self.view())
    }
}

#[async_trait::async_trait]
impl TaskStore for SqliteTaskStore {
    async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
        let owner = self.shared.task_owner(&task.id);
        let depth = self.shared.task_depth(&task.id).unwrap_or(0);
        self.db
            .create(&self.view(), task, owner, depth, self.terminal_task_limit)
    }

    async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
        let owner = self.shared.task_owner(&task.id);
        let depth = self.shared.task_depth(&task.id);
        self.db
            .update(&self.view(), task, owner, depth, self.terminal_task_limit)
    }

    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        let owner = self.shared.task_owner(task_id);
        let depth = self.shared.task_depth(task_id);
        self.db.begin_cancel(
            &self.view(),
            task_id,
            owner,
            depth,
            self.terminal_task_limit,
        )
    }

    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        self.db.get(&self.view(), task_id)
    }

    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        self.db.list(&self.view(), req)
    }
}

/// 列表过滤条件，与上游 `InMemoryTaskStore::list` 的谓词一致。
fn matches_list_filter(task: &Task, req: &ListTasksRequest) -> bool {
    if let Some(context_id) = &req.context_id
        && task.context_id != *context_id
    {
        return false;
    }
    if let Some(status) = &req.status
        && task.status.state != *status
    {
        return false;
    }
    if let Some(after) = &req.status_timestamp_after
        && task
            .status
            .timestamp
            .as_ref()
            .is_none_or(|timestamp| timestamp < after)
    {
        return false;
    }
    true
}

/// 截断 `task.history` 到最近 `history_length` 条。
///
/// 上游 `a2a_server::task_store::apply_history_length` 是 crate 私有函数，不能直接
/// 调用；这里按它同样的规则实现（`None` 不改、`Some(n <= 0)` 清空、否则保留最后
/// `n` 条），让直接使用本 store 时的行为与 `InMemoryTaskStore` 一致。
fn apply_history_length(task: &mut Task, history_length: Option<i32>) {
    let Some(requested) = history_length else {
        return;
    };
    let keep = if requested <= 0 {
        0
    } else {
        requested as usize
    };
    let Some(history) = task.history.as_mut() else {
        return;
    };
    if keep == 0 {
        history.clear();
        return;
    }
    if history.len() > keep {
        history.drain(..history.len() - keep);
    }
}

/// 该卡片视图下一个新的终态顺序号。
fn next_terminal_seq(conn: &Connection, view: &View<'_>) -> Result<i64, A2AError> {
    conn.query_row(
        "SELECT COALESCE(MAX(terminal_seq), 0) + 1 FROM tasks \
         WHERE agent_id = ?1 AND card_instance = ?2",
        params![view.agent_id, view.card_instance],
        |row| row.get(0),
    )
    .map_err(db_error)
}

/// 超出 `limit` 时按进入终态的先后回收最早的记录。
fn purge_terminal(
    conn: &Connection,
    view: &View<'_>,
    limit: Option<usize>,
) -> Result<(), rusqlite::Error> {
    let Some(limit) = limit else {
        return Ok(());
    };
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE agent_id = ?1 AND card_instance = ?2 \
         AND terminal_seq IS NOT NULL",
        params![view.agent_id, view.card_instance],
        |row| row.get(0),
    )?;
    let count = usize::try_from(count.max(0)).unwrap_or(0);
    if count <= limit {
        return Ok(());
    }
    let remove = (count - limit) as i64;
    conn.execute(
        "DELETE FROM tasks WHERE rowid IN (\
             SELECT rowid FROM tasks WHERE agent_id = ?1 AND card_instance = ?2 \
             AND terminal_seq IS NOT NULL ORDER BY terminal_seq ASC LIMIT ?3)",
        params![view.agent_id, view.card_instance, remove],
    )?;
    Ok(())
}

fn db_error(error: rusqlite::Error) -> A2AError {
    A2AError::internal(format!("任务库出错: {error}"))
}

fn serialize_error(error: serde_json::Error) -> A2AError {
    A2AError::internal(format!("任务记录序列化失败: {error}"))
}

fn deserialize_error(error: serde_json::Error) -> A2AError {
    A2AError::internal(format!("任务记录解析失败: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use a2a::{Artifact, ListTasksRequest, Message, Part, Role, TaskState, TaskStatus};
    use a2a_server::{InMemoryTaskStore, TaskStore};
    use serde_json::{Value, json};

    use super::*;
    use crate::executor::SanitizingTaskStore;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let index = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::path::PathBuf::from("/tmp").join(format!(
            "infer-tasks-unit-{}-{index}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    async fn shared_at(dir: &Path, limit: Option<usize>) -> Arc<Shared> {
        let store = core::SessionStore::open(dir.join("infer.db"))
            .await
            .expect("打开会话库");
        Arc::new(Shared::new(store, limit))
    }

    fn view_store(
        db: &Arc<TaskDatabase>,
        shared: &Arc<Shared>,
        agent_id: &str,
        card_instance: &str,
        limit: Option<usize>,
    ) -> SqliteTaskStore {
        SqliteTaskStore::new(
            Arc::clone(db),
            Arc::clone(shared),
            agent_id.to_string(),
            card_instance.to_string(),
            limit,
        )
        .expect("建卡片任务视图")
    }

    fn task(id: &str, context_id: &str, state: TaskState) -> Task {
        Task {
            id: id.to_string(),
            context_id: context_id.to_string(),
            status: TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        }
    }

    async fn insert_both(memory: &InMemoryTaskStore, sqlite: &SqliteTaskStore, task: Task) {
        memory.create(task.clone()).await.unwrap();
        sqlite.create(task).await.unwrap();
    }

    /// 整条 Task（metadata、artifacts、history、状态消息）落库后重启能原样读回，
    /// 归属与深度一起恢复。
    #[tokio::test]
    async fn 任务记录持久化且归属与深度能恢复() {
        let dir = temp_dir("persist");
        let path = dir.join("tasks.db");
        let shared = shared_at(&dir, Some(256)).await;
        let db = Arc::new(TaskDatabase::open(&path).expect("打开任务库"));
        let store = view_store(&db, &shared, "agent", "inst-1", Some(256));

        let mut task = Task {
            id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: TaskStatus {
                state: TaskState::Working,
                message: Some(Message::new(Role::Agent, vec![Part::text("处理中")])),
                timestamp: "2025-01-01T00:00:00Z".parse().ok(),
            },
            artifacts: Some(vec![Artifact {
                artifact_id: "response".to_string(),
                name: None,
                description: None,
                parts: vec![Part::text("答案")],
                metadata: Some(HashMap::from([("k".to_string(), json!(1))])),
                extensions: None,
            }]),
            history: Some(vec![Message::new(Role::User, vec![Part::text("你好")])]),
            metadata: Some(HashMap::from([("m".to_string(), json!("v"))])),
        };
        assert_eq!(store.create(task.clone()).await.unwrap(), 1);
        // 模拟执行器登记归属与谱系后，任务更新把两者写进库。
        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("t1".to_string(), "token:aaa".to_string());
        shared.lineage.lock().unwrap().insert("t1".to_string(), 2);
        task.status.state = TaskState::Completed;
        assert_eq!(store.update(task.clone()).await.unwrap(), 2);
        drop(store);
        drop(db);

        // 重启：重新打开任务库与新共享表，记录、归属、深度都在。
        let shared2 = shared_at(&dir, Some(256)).await;
        let db2 = Arc::new(TaskDatabase::open(&path).expect("重新打开任务库"));
        let live = HashMap::from([("agent".to_string(), "inst-1".to_string())]);
        db2.restore_shared(&live, &shared2).expect("恢复归属");
        let store2 = view_store(&db2, &shared2, "agent", "inst-1", Some(256));
        let got = store2.get("t1").await.unwrap().expect("重启后应能读到");
        assert_eq!(got, task);
        assert_eq!(shared2.task_owner("t1").as_deref(), Some("token:aaa"));
        assert_eq!(shared2.task_depth("t1"), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `list` 的过滤、排序、分页与 history 截断与上游 `InMemoryTaskStore` 逐项一致。
    #[tokio::test]
    async fn 列表过滤分页与上游内存存储一致() {
        let dir = temp_dir("parity");
        let shared = shared_at(&dir, None).await;
        let db = Arc::new(TaskDatabase::open(&dir.join("tasks.db")).expect("打开任务库"));
        let sqlite = view_store(&db, &shared, "agent", "inst", None);
        let memory = InMemoryTaskStore::new();

        let mut tasks = Vec::new();
        for (id, context, state, timestamp) in [
            ("t1", "c1", TaskState::Working, Some("2025-01-01T00:00:00Z")),
            (
                "t2",
                "c1",
                TaskState::Completed,
                Some("2024-12-31T23:59:59Z"),
            ),
            ("t3", "c2", TaskState::Working, Some("2025-01-02T00:00:00Z")),
            ("t4", "c1", TaskState::Failed, None),
            ("t5", "c3", TaskState::Working, Some("2025-01-03T00:00:00Z")),
        ] {
            let mut task = task(id, context, state);
            task.status.timestamp = timestamp.and_then(|text| text.parse().ok());
            task.history = Some(vec![
                Message::new(Role::User, vec![Part::text("1")]),
                Message::new(Role::Agent, vec![Part::text("2")]),
                Message::new(Role::User, vec![Part::text("3")]),
            ]);
            task.artifacts = Some(vec![Artifact {
                artifact_id: "response".to_string(),
                name: None,
                description: None,
                parts: vec![Part::text(id)],
                metadata: None,
                extensions: None,
            }]);
            tasks.push(task);
        }
        for task in &tasks {
            insert_both(&memory, &sqlite, task.clone()).await;
        }

        let requests: Vec<Value> = vec![
            json!({}),
            json!({"contextId": "c1"}),
            json!({"status": "TASK_STATE_WORKING"}),
            json!({"status": "TASK_STATE_WORKING", "contextId": "c1"}),
            json!({"historyLength": 1}),
            json!({"historyLength": -1}),
            json!({"historyLength": 0}),
            json!({"includeArtifacts": false}),
            json!({"tenant": "any"}),
            json!({"statusTimestampAfter": "2025-01-01T00:00:00Z"}),
            json!({"pageSize": 2}),
            json!({"pageSize": 2, "pageToken": "2"}),
            json!({"pageSize": 2, "pageToken": "999"}),
            json!({"pageSize": 1000}),
        ];
        for value in requests {
            let req: ListTasksRequest = serde_json::from_value(value.clone()).expect("构造查询");
            let left = memory.list(&req).await.expect("内存存储列表");
            let right = sqlite.list(&req).await.expect("任务库列表");
            assert_eq!(right, left, "查询不一致: {value}");
        }

        // 分页字段具体值：5 条、每页 2 条，第二页拿到下两格且带后续 token。
        let req: ListTasksRequest = serde_json::from_value(json!({"pageSize": 2})).unwrap();
        let first = sqlite.list(&req).await.unwrap();
        assert_eq!(first.page_size, 2);
        assert_eq!(first.total_size, 5);
        assert_eq!(first.tasks.len(), 2);
        assert_eq!(first.next_page_token, "2");
        assert_eq!(
            first
                .tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            ["t1", "t2"]
        );
        let second: ListTasksRequest =
            serde_json::from_value(json!({"pageSize": 2, "pageToken": first.next_page_token}))
                .unwrap();
        let page = sqlite.list(&second).await.unwrap();
        assert_eq!(page.page_size, 2);
        assert_eq!(page.total_size, 5);
        assert_eq!(page.next_page_token, "4");
        assert_eq!(page.tasks.len(), 2);

        // 非法分页 token 与上游一样报 INVALID_PARAMS。
        let bad: ListTasksRequest =
            serde_json::from_value(json!({"pageToken": "not-a-number"})).unwrap();
        let memory_error = memory.list(&bad).await.unwrap_err();
        let sqlite_error = sqlite.list(&bad).await.unwrap_err();
        assert_eq!(memory_error.code, a2a::error_code::INVALID_PARAMS);
        assert_eq!(sqlite_error.code, memory_error.code);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `begin_cancel` 与终态不可改写语义对齐上游；重复建任务被拒。
    #[tokio::test]
    async fn 取消与终态语义对齐上游() {
        let dir = temp_dir("cancel");
        let shared = shared_at(&dir, None).await;
        let db = Arc::new(TaskDatabase::open(&dir.join("tasks.db")).expect("打开任务库"));
        let store = view_store(&db, &shared, "agent", "inst", None);

        store
            .create(task("working", "c1", TaskState::Working))
            .await
            .unwrap();
        let duplicate = store
            .create(task("working", "c1", TaskState::Working))
            .await
            .unwrap_err();
        assert_eq!(duplicate.code, a2a::error_code::INTERNAL_ERROR);

        let canceled = store.begin_cancel("working").await.unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        assert!(canceled.status.timestamp.is_some(), "取消要带状态时间戳");
        let again = store.begin_cancel("working").await.unwrap_err();
        assert_eq!(again.code, a2a::error_code::TASK_NOT_CANCELABLE);
        let missing = store.begin_cancel("没有这个任务").await.unwrap_err();
        assert_eq!(missing.code, a2a::error_code::TASK_NOT_FOUND);

        store
            .create(task("completed", "c1", TaskState::Completed))
            .await
            .unwrap();
        let rejected = store
            .update(task("completed", "c1", TaskState::Working))
            .await
            .unwrap_err();
        assert_eq!(rejected.code, a2a::error_code::INVALID_REQUEST);
        // 同终态重发允许，版本递增。
        let mut same = task("completed", "c1", TaskState::Completed);
        same.status.message = Some(Message::new(Role::Agent, vec![Part::text("收尾")]));
        assert_eq!(store.update(same.clone()).await.unwrap(), 2);
        assert_eq!(store.get("completed").await.unwrap().unwrap(), same);
        let not_found = store
            .update(task("不存在", "c1", TaskState::Working))
            .await
            .unwrap_err();
        assert_eq!(not_found.code, a2a::error_code::TASK_NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 终态上限按进入终态先后回收最早的记录，非终态不回收；重启后顺序与回收
    /// 保持，上限调小时在装载时裁剪。
    #[tokio::test]
    async fn 终态上限回收在重启后保持() {
        let dir = temp_dir("retire");
        let path = dir.join("tasks.db");
        let shared = shared_at(&dir, Some(2)).await;
        let db = Arc::new(TaskDatabase::open(&path).expect("打开任务库"));
        let store = view_store(&db, &shared, "agent", "inst", Some(2));

        for id in ["t1", "t2", "t3", "t4"] {
            store
                .create(task(id, "c1", TaskState::Working))
                .await
                .unwrap();
        }
        for id in ["t1", "t2", "t3"] {
            store
                .update(task(id, "c1", TaskState::Completed))
                .await
                .unwrap();
        }
        // 三条终态超过上限 2：最早进入终态的 t1 被回收。
        assert!(store.get("t1").await.unwrap().is_none());
        assert!(store.get("t2").await.unwrap().is_some());
        assert!(store.get("t3").await.unwrap().is_some());
        // 重复写同一个终态不算第二次进入终态，不提前回收。
        store
            .update(task("t3", "c1", TaskState::Completed))
            .await
            .unwrap();
        assert!(store.get("t2").await.unwrap().is_some());
        assert_eq!(store.terminal_task_ids().unwrap(), ["t2", "t3"]);

        // 取消 t4 也进入终态：t2 被回收；非终态、未进入终态的都不受影响。
        store.begin_cancel("t4").await.unwrap();
        assert!(store.get("t2").await.unwrap().is_none());
        assert!(store.get("t3").await.unwrap().is_some());
        assert!(store.get("t4").await.unwrap().is_some());
        drop(store);
        drop(db);

        // 重启：终态队列按原顺序恢复；再进入一条终态时回收最早的 t3。
        let shared2 = shared_at(&dir, Some(2)).await;
        let db2 = Arc::new(TaskDatabase::open(&path).expect("重新打开任务库"));
        let store2 = view_store(&db2, &shared2, "agent", "inst", Some(2));
        assert_eq!(store2.terminal_task_ids().unwrap(), ["t3", "t4"]);
        store2
            .create(task("t5", "c1", TaskState::Working))
            .await
            .unwrap();
        store2
            .update(task("t5", "c1", TaskState::Completed))
            .await
            .unwrap();
        assert!(store2.get("t3").await.unwrap().is_none());
        assert!(store2.get("t4").await.unwrap().is_some());
        assert!(store2.get("t5").await.unwrap().is_some());
        drop(store2);
        drop(db2);

        // 上限调小：装载时把多出来的最早终态记录裁掉。
        let shared3 = shared_at(&dir, Some(1)).await;
        let db3 = Arc::new(TaskDatabase::open(&path).expect("再打开任务库"));
        let store3 = view_store(&db3, &shared3, "agent", "inst", Some(1));
        assert_eq!(store3.terminal_task_ids().unwrap(), ["t5"]);
        assert!(store3.get("t4").await.unwrap().is_none());
        assert!(store3.get("t5").await.unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不同卡片、不同卡片实例互不可见；孤立记录在启动装载时清理，且只恢复
    /// 当前存活卡片实例的归属。
    #[tokio::test]
    async fn 卡片视图互相隔离且孤立记录会被清理() {
        let dir = temp_dir("isolation");
        let path = dir.join("tasks.db");
        let shared = shared_at(&dir, None).await;
        let db = Arc::new(TaskDatabase::open(&path).expect("打开任务库"));
        let first = view_store(&db, &shared, "agent-a", "inst-1", None);
        let replaced = view_store(&db, &shared, "agent-a", "inst-2", None);
        let other = view_store(&db, &shared, "agent-b", "inst-1", None);

        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("t1".to_string(), "token:aaa".to_string());
        first
            .create(task("t1", "c1", TaskState::Working))
            .await
            .unwrap();
        assert!(first.get("t1").await.unwrap().is_some());
        for view in [&replaced, &other] {
            assert!(view.get("t1").await.unwrap().is_none());
            let all: ListTasksRequest = serde_json::from_value(json!({})).unwrap();
            let listed = view.list(&all).await.unwrap();
            assert!(listed.tasks.is_empty());
            let update_error = view
                .update(task("t1", "c1", TaskState::Completed))
                .await
                .unwrap_err();
            assert_eq!(update_error.code, a2a::error_code::TASK_NOT_FOUND);
            let cancel_error = view.begin_cancel("t1").await.unwrap_err();
            assert_eq!(cancel_error.code, a2a::error_code::TASK_NOT_FOUND);
        }

        // 只有 `agent-a/inst-1` 是当前存活实例：其他视图的记录与归属都不保留。
        db.purge_orphans(&HashMap::from([(
            "agent-a".to_string(),
            "inst-1".to_string(),
        )]))
        .expect("清理孤立记录");
        let shared2 = shared_at(&dir, None).await;
        db.restore_shared(
            &HashMap::from([("agent-a".to_string(), "inst-1".to_string())]),
            &shared2,
        )
        .expect("恢复归属");
        assert_eq!(shared2.task_owner("t1").as_deref(), Some("token:aaa"));
        let kept = view_store(&db, &shared2, "agent-a", "inst-1", None);
        assert!(kept.get("t1").await.unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 重启后 `SanitizingTaskStore` 恢复终态队列：再进入一条终态时，库里回收
    /// 最早记录的同时，共享表里的归属也一起清掉。
    #[tokio::test]
    async fn 包装器重启后仍随终态回收清理归属() {
        let dir = temp_dir("sanitize-retire");
        let path = dir.join("tasks.db");
        let live = HashMap::from([("agent".to_string(), "inst".to_string())]);

        let shared = shared_at(&dir, Some(2)).await;
        let db = Arc::new(TaskDatabase::open(&path).expect("打开任务库"));
        let inner = view_store(&db, &shared, "agent", "inst", Some(2));
        let tasks = SanitizingTaskStore::new(inner, Arc::clone(&shared), Some(2));
        for id in ["t1", "t2"] {
            tasks
                .create(task(id, "c1", TaskState::Working))
                .await
                .unwrap();
            shared
                .task_owners
                .lock()
                .unwrap()
                .insert(id.to_string(), "token:aaa".to_string());
            shared.lineage.lock().unwrap().insert(id.to_string(), 0u32);
            tasks
                .update(task(id, "c1", TaskState::Completed))
                .await
                .unwrap();
        }
        drop(tasks);
        drop(db);

        let shared2 = shared_at(&dir, Some(2)).await;
        let db2 = Arc::new(TaskDatabase::open(&path).expect("重新打开任务库"));
        db2.restore_shared(&live, &shared2).expect("恢复归属");
        let inner2 = SqliteTaskStore::new(
            Arc::clone(&db2),
            Arc::clone(&shared2),
            "agent".to_string(),
            "inst".to_string(),
            Some(2),
        )
        .unwrap();
        let terminal_ids = inner2.terminal_task_ids().unwrap();
        assert_eq!(terminal_ids, ["t1", "t2"]);
        let tasks2 = SanitizingTaskStore::new(inner2, Arc::clone(&shared2), Some(2))
            .with_terminal_ids(terminal_ids);

        tasks2
            .create(task("t3", "c1", TaskState::Working))
            .await
            .unwrap();
        shared2
            .task_owners
            .lock()
            .unwrap()
            .insert("t3".to_string(), "token:bbb".to_string());
        shared2
            .lineage
            .lock()
            .unwrap()
            .insert("t3".to_string(), 0u32);
        tasks2
            .update(task("t3", "c1", TaskState::Completed))
            .await
            .unwrap();

        assert!(tasks2.get("t1").await.unwrap().is_none());
        assert!(shared2.task_owner("t1").is_none(), "被回收的记录归属也要清");
        assert_eq!(shared2.task_owner("t2").as_deref(), Some("token:aaa"));
        assert_eq!(shared2.task_owner("t3").as_deref(), Some("token:bbb"));
        assert!(shared2.lineage.lock().unwrap().contains_key("t2"));
        assert!(shared2.lineage.lock().unwrap().contains_key("t3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新建任务库目录 0700、库文件 0600（与卡片库/会话库一致）。
    #[cfg(unix)]
    #[tokio::test]
    async fn 任务库目录与文件权限收紧() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("perm");
        std::fs::remove_dir_all(&dir).expect("先删掉目录");
        let path = dir.join("tasks").join("tasks.db");
        let _db = TaskDatabase::open(&path).expect("打开任务库");

        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "新建任务库目录应 0700，实际 {dir_mode:o}");
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode, 0o600,
            "新建任务库文件应 0600，实际 {file_mode:o}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 重启后未完结任务被标记失败且保留归属并幂等() {
        let dir = temp_dir("interrupt-recovery");
        let path = dir.join("tasks.db");
        let live = HashMap::from([("agent-a".to_string(), "inst-1".to_string())]);
        {
            let db = Arc::new(TaskDatabase::open(&path).unwrap());
            let shared = shared_at(&dir, Some(256)).await;
            let view = view_store(&db, &shared, "agent-a", "inst-1", Some(256));
            for (id, st) in [
                ("t-work1", TaskState::Working),
                ("t-work2", TaskState::InputRequired),
                ("t-done", TaskState::Completed),
            ] {
                shared
                    .task_owners
                    .lock()
                    .unwrap()
                    .insert(id.into(), "token:aaa".into());
                view.create(task(id, "c1", st)).await.unwrap();
            }
            view_store(&db, &shared, "agent-b", "inst-old", Some(256))
                .create(task("t-other", "c2", TaskState::Working))
                .await
                .unwrap();
        }
        {
            let db2 = Arc::new(TaskDatabase::open(&path).unwrap());
            let shared2 = shared_at(&dir, Some(256)).await;
            assert_eq!(
                (
                    db2.fail_interrupted(&live, Some(256)).unwrap(),
                    db2.fail_interrupted(&live, Some(256)).unwrap()
                ),
                (2, 0)
            );
            db2.restore_shared(&live, &shared2).unwrap();
            let kept = view_store(&db2, &shared2, "agent-a", "inst-1", Some(256));
            for id in ["t-work1", "t-work2"] {
                assert_eq!(
                    kept.get(id).await.unwrap().unwrap().status.state,
                    TaskState::Failed
                );
                assert_eq!(shared2.task_owner(id).as_deref(), Some("token:aaa"));
            }
            assert_eq!(
                kept.get("t-done").await.unwrap().unwrap().status.state,
                TaskState::Completed
            );
            assert_eq!(kept.terminal_task_ids().unwrap().len(), 3);
            let other = view_store(&db2, &shared2, "agent-b", "inst-old", Some(256));
            assert_eq!(
                other.get("t-other").await.unwrap().unwrap().status.state,
                TaskState::Working
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
