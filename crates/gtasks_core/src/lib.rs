//! # gtasks_core
//!
//! Ergonomic, offline-first async Rust SDK for the **Google Tasks API v1**.
//!
//! Built as the shared synchronization engine for native terminal (`ratatui`) and desktop (`gtk4`)
//! Google Tasks clients, `gtasks_core` provides OAuth 2.0 PKCE authentication, OS keyring secret
//! persistence, a SQLite WAL offline cache, delta synchronization, bounded exponential backoff,
//! and natural-language due-date parsing.
//!
//! ## Modules
//!
//! - [`api`]: Async Google Tasks REST v1 client (`GoogleTasksClient`), typed patch builders (`TaskPatch`), and mockable [`TasksApi`] trait.
//! - [`auth`]: OAuth 2.0 PKCE flow with loopback callback validation and OS keyring credential storage.
//! - [`db`]: Thread-safe SQLite WAL persistence (`Database`) and mockable [`TaskRepository`] trait.
//! - [`sync`]: Background actor ([`SyncManager`]) orchestrating active/idle polling and focus triggers.
//! - [`util`]: Natural language due-date extraction ([`parse_nlp_task`]) and deterministic subtask ordering ([`order_tasks_hierarchically`]).
//!
//! ## Quickstart
//!
//! ```rust,no_run
//! use gtasks_core::{obtain_authenticated_client, sync_remote_to_db, Database};
//! use std::error::Error;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
//!     // 1. Authenticate (OS keyring lookup -> OAuth 2.0 PKCE browser fallback)
//!     let client = obtain_authenticated_client().await?;
//!
//!     // 2. Open local SQLite WAL cache
//!     let mut db = Database::new("tasks.db")?;
//!
//!     // 3. Synchronize remote Google Tasks into SQLite
//!     sync_remote_to_db(&client, &mut db).await?;
//!
//!     // 4. Query cached lists offline
//!     for list in db.get_task_lists()? {
//!         println!("{} ({})", list.title, list.id);
//!     }
//!
//!     Ok(())
//! }
//! ```

pub mod api;
pub mod auth;
pub mod db;
pub mod error;
pub mod sync;
pub mod util;

pub use api::{
    GoogleTasksClient, TaskGet, TaskId, TaskList, TaskListId, TaskLocal, TaskPatch, TaskStatus,
    TasksApi,
};
pub use auth::{authenticate_with_handler, OAuthConfig};
pub use db::{Database, TaskRepository};
pub use error::{GTasksError, Result};
pub use sync::{SyncCommand, SyncEvent, SyncManager};
pub use util::{order_tasks_hierarchically, parse_nlp_task};

use futures::stream::{self, StreamExt};

const MAX_CONCURRENT_LIST_FETCHES: usize = 4;

/// Resolves authentication by checking the OS keyring first and refreshing,
/// evicting revoked tokens and falling back to OAuth 2.0 PKCE browser login if needed.
pub async fn obtain_authenticated_client() -> crate::error::Result<GoogleTasksClient> {
    let saved_refresh = tokio::task::spawn_blocking(auth::keyring::get_refresh_token).await?;

    let token_response = match saved_refresh {
        Ok(refresh_token) => {
            tracing::info!("Found saved refresh token in OS keyring; refreshing access token...");
            match auth::refresh_access_token(&refresh_token).await {
                Ok(token) => token,
                Err(err) => {
                    tracing::warn!(
                        "Refresh token rejected or expired ({}); clearing stale token and starting browser OAuth...",
                        err
                    );
                    if let Err(del_err) =
                        tokio::task::spawn_blocking(auth::keyring::delete_refresh_token).await?
                    {
                        tracing::debug!("Could not delete stale keyring token: {}", del_err);
                    }
                    authenticate_and_store().await?
                }
            }
        }
        Err(_) => {
            tracing::info!("No refresh token found; starting browser OAuth PKCE flow...");
            authenticate_and_store().await?
        }
    };

    tracing::info!(
        "Authentication successful (token expires in {}s)",
        token_response.expires_in
    );

    Ok(GoogleTasksClient::new(token_response.access_token))
}

async fn authenticate_and_store() -> crate::error::Result<auth::TokenResponse> {
    let token = auth::authenticate().await?;
    if let Some(ref refresh_token) = token.refresh_token {
        let rt = refresh_token.clone();
        tokio::task::spawn_blocking(move || auth::keyring::save_refresh_token(&rt)).await??;
        tracing::info!("Saved new refresh token to OS keyring.");
    }
    Ok(token)
}

/// Generic delta synchronization from any [`TasksApi`] into any [`TaskRepository`].
///
/// Fetches task lists, fetches each list's tasks with bounded concurrency (`4`), persists
/// succeeding lists, and returns an `Err` if any list fails so callers do not advance
/// their delta watermark past missed updates.
pub async fn sync_remote_to_db_delta_with<A, R>(
    client: &A,
    db: &R,
    last_sync: Option<chrono::DateTime<chrono::Utc>>,
) -> crate::error::Result<()>
where
    A: TasksApi + Clone,
    R: TaskRepository + Clone + 'static,
{
    let lists = client.get_task_lists().await?;
    let db_clone = db.clone();
    let lists_clone = lists.clone();
    tokio::task::spawn_blocking(move || db_clone.save_task_lists(&lists_clone)).await??;

    let futs: Vec<_> = lists
        .into_iter()
        .map(|list| {
            let client_clone = client.clone();
            let list_id = list.id;
            async move {
                match client_clone
                    .get_tasks(&list_id, true, last_sync.as_ref())
                    .await
                {
                    Ok(raw_tasks) => Ok((list_id, raw_tasks)),
                    Err(err) => Err((list_id, err)),
                }
            }
        })
        .collect();

    let results = stream::iter(futs)
        .buffer_unordered(MAX_CONCURRENT_LIST_FETCHES)
        .collect::<Vec<_>>()
        .await;

    let mut failed_lists: Vec<String> = Vec::new();

    for res in results {
        match res {
            Ok((list_id, raw_tasks)) => {
                let mut tasks_to_save = Vec::new();
                for raw in raw_tasks {
                    if raw.deleted == Some(true) {
                        let db_clone = db.clone();
                        let target_id = raw.id.clone();
                        tokio::task::spawn_blocking(move || db_clone.purge_task(&target_id))
                            .await??;
                    } else {
                        tasks_to_save.push(TaskLocal::from_task_get(raw, list_id.clone()));
                    }
                }
                if !tasks_to_save.is_empty() {
                    let db_clone = db.clone();
                    tokio::task::spawn_blocking(move || db_clone.save_tasks(&tasks_to_save))
                        .await??;
                }
            }
            Err((list_id, err)) => {
                tracing::warn!("Failed to fetch tasks for list {}: {}", list_id, err);
                failed_lists.push(list_id);
            }
        }
    }

    if !failed_lists.is_empty() {
        return Err(GTasksError::Other(format!(
            "Failed to sync {} task list(s): {}",
            failed_lists.len(),
            failed_lists.join(", ")
        )));
    }

    Ok(())
}

/// Fetches task lists and tasks from Google Tasks API with bounded concurrency into SQLite.
pub async fn sync_remote_to_db_delta(
    client: &GoogleTasksClient,
    db: &mut Database,
    last_sync: Option<chrono::DateTime<chrono::Utc>>,
) -> crate::error::Result<()> {
    sync_remote_to_db_delta_with(client, db, last_sync).await
}

/// Full (non-delta) remote-to-local synchronization into SQLite.
pub async fn sync_remote_to_db(
    client: &GoogleTasksClient,
    db: &mut Database,
) -> crate::error::Result<()> {
    sync_remote_to_db_delta_with(client, db, None).await
}

/// Generic push synchronization from any [`TaskRepository`] to any [`TasksApi`].
pub async fn sync_local_to_db_with<A, R>(client: &A, db: &R) -> crate::error::Result<()>
where
    A: TasksApi,
    R: TaskRepository + Clone + 'static,
{
    // 0. Sync pending local task lists created offline
    let db_clone = db.clone();
    let dirty_lists =
        tokio::task::spawn_blocking(move || db_clone.get_dirty_task_lists()).await??;
    for list in dirty_lists {
        match client.create_task_list(&list.title).await {
            Ok(created_list) => {
                tracing::info!(
                    "Created remote Google Task List '{}' with ID: {}",
                    created_list.title,
                    created_list.id
                );
                let db_clone = db.clone();
                let list_id = list.id.clone();
                let cl = created_list.clone();
                tokio::task::spawn_blocking(move || db_clone.migrate_local_list_id(&list_id, &cl))
                    .await??;
            }
            Err(err) => {
                tracing::error!("Error creating remote task list {}: {}", list.title, err);
            }
        }
    }

    // 1. Process pending soft deletions
    let db_clone = db.clone();
    let pending_deletions =
        tokio::task::spawn_blocking(move || db_clone.get_pending_deletions()).await??;
    for task in pending_deletions {
        if !task.is_local_id() && !task.is_local_list() {
            if let Err(err) = client.delete_task(&task.list_id, &task.id).await {
                tracing::error!("Error deleting remote task {}: {}", task.id, err);
                continue;
            }
        }
        let db_clone = db.clone();
        let target_id = task.id.clone();
        tokio::task::spawn_blocking(move || db_clone.purge_task(&target_id)).await??;
    }

    // 2. Process dirty creations and updates
    let db_clone = db.clone();
    let dirty_tasks = tokio::task::spawn_blocking(move || db_clone.get_dirty_task()).await??;
    if dirty_tasks.is_empty() {
        return Ok(());
    }

    for task in dirty_tasks {
        if task.is_local_list() {
            continue;
        }

        if task.is_local_id() {
            let temp_id = task.id.clone();
            let list_id = task.list_id.clone();
            let raw_task = client.create_task(&list_id, &task).await?;
            let mut synced_task = TaskLocal::from_task_get(raw_task, list_id);
            synced_task.is_dirty = false;

            let db_clone = db.clone();
            tokio::task::spawn_blocking(move || -> crate::Result<()> {
                db_clone.purge_task(&temp_id)?;
                db_clone.save_tasks(&[synced_task])?;
                Ok(())
            })
            .await??;
        } else {
            let mut patch = TaskPatch::new();
            if let Some(t) = task.title.as_deref() {
                patch = patch.title(t);
            }
            if let Some(n) = task.notes.as_deref() {
                patch = patch.notes(n);
            }
            patch = patch.completed(task.is_completed);
            if let Some(d) = task.due.as_ref() {
                patch = patch.due(d);
            }

            let raw_task = client.patch_task(&task.list_id, &task.id, &patch).await?;
            let db_clone = db.clone();
            let task_id = task.id.clone();
            let mut synced_task = TaskLocal::from_task_get(raw_task, task.list_id.clone());
            synced_task.is_dirty = false;
            tokio::task::spawn_blocking(move || -> crate::Result<()> {
                db_clone.mark_task_clean(&task_id)?;
                db_clone.save_tasks(&[synced_task])?;
                Ok(())
            })
            .await??;
        }
    }

    Ok(())
}

/// Pushes local offline creations, edits, and soft deletions to the Google Tasks API.
pub async fn sync_local_to_db(
    client: &GoogleTasksClient,
    db: &mut Database,
) -> crate::error::Result<()> {
    sync_local_to_db_with(client, db).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct MockState {
        lists: Vec<TaskList>,
        tasks_by_list: HashMap<String, Vec<TaskGet>>,
        failing_list_ids: HashSet<String>,
        created_lists: Vec<String>,
        created_tasks: Vec<String>,
        patched_tasks: Vec<String>,
        deleted_tasks: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct MockTasksApi {
        state: Arc<Mutex<MockState>>,
    }

    impl TasksApi for MockTasksApi {
        async fn get_task_lists(&self) -> crate::Result<Vec<TaskList>> {
            Ok(self.state.lock().unwrap().lists.clone())
        }

        async fn create_task_list(&self, title: &str) -> crate::Result<TaskList> {
            let mut guard = self.state.lock().unwrap();
            guard.created_lists.push(title.to_string());
            let list = TaskList {
                id: format!("remote_list_{}", guard.created_lists.len()),
                title: title.to_string(),
                updated: None,
            };
            guard.lists.push(list.clone());
            Ok(list)
        }

        async fn delete_task_list(&self, _list_id: &str) -> crate::Result<()> {
            Ok(())
        }

        async fn get_tasks(
            &self,
            list_id: &str,
            _show_completed: bool,
            _updated_min: Option<&chrono::DateTime<chrono::Utc>>,
        ) -> crate::Result<Vec<TaskGet>> {
            let guard = self.state.lock().unwrap();
            if guard.failing_list_ids.contains(list_id) {
                return Err(GTasksError::Other(format!("Simulated 429 on {list_id}")));
            }
            Ok(guard
                .tasks_by_list
                .get(list_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn create_task(&self, _list_id: &str, task: &TaskLocal) -> crate::Result<TaskGet> {
            let mut guard = self.state.lock().unwrap();
            guard.created_tasks.push(task.id.clone());
            Ok(TaskGet {
                id: format!("remote_{}", task.id),
                title: task.title.clone(),
                status: Some(if task.is_completed {
                    "completed".to_string()
                } else {
                    "needsAction".to_string()
                }),
                notes: task.notes.clone(),
                due: task.due.map(|d| d.to_rfc3339()),
                completed: None,
                parent: task.parent.clone(),
                updated: Some(chrono::Utc::now().to_rfc3339()),
                deleted: Some(false),
            })
        }

        async fn patch_task(
            &self,
            _list_id: &str,
            task_id: &str,
            patch: &TaskPatch,
        ) -> crate::Result<TaskGet> {
            let mut guard = self.state.lock().unwrap();
            guard.patched_tasks.push(task_id.to_string());
            Ok(TaskGet {
                id: task_id.to_string(),
                title: patch.title.clone(),
                status: patch.status.clone(),
                notes: patch.notes.clone(),
                due: patch.due.clone(),
                completed: None,
                parent: None,
                updated: Some(chrono::Utc::now().to_rfc3339()),
                deleted: Some(false),
            })
        }

        async fn delete_task(&self, _list_id: &str, task_id: &str) -> crate::Result<()> {
            self.state
                .lock()
                .unwrap()
                .deleted_tasks
                .push(task_id.to_string());
            Ok(())
        }
    }

    fn remote_task(id: &str, title: &str, deleted: bool) -> TaskGet {
        TaskGet {
            id: id.to_string(),
            title: Some(title.to_string()),
            status: Some("needsAction".to_string()),
            notes: None,
            due: None,
            completed: None,
            parent: None,
            updated: Some(chrono::Utc::now().to_rfc3339()),
            deleted: Some(deleted),
        }
    }

    #[tokio::test]
    async fn test_sync_remote_to_db_delta_persists_and_purges_deleted() {
        let db = Database::new(":memory:").unwrap();
        db.save_task_lists(&[TaskList {
            id: "l1".into(),
            title: "Work".into(),
            updated: None,
        }])
        .unwrap();
        db.save_tasks(&[TaskLocal {
            id: "t_del".into(),
            list_id: "l1".into(),
            title: Some("Old".into()),
            is_completed: false,
            notes: None,
            due: None,
            completed: None,
            parent: None,
            updated: None,
            is_dirty: false,
            is_deleted: false,
        }])
        .unwrap();

        let api = MockTasksApi::default();
        {
            let mut st = api.state.lock().unwrap();
            st.lists = vec![TaskList {
                id: "l1".into(),
                title: "Work".into(),
                updated: None,
            }];
            st.tasks_by_list.insert(
                "l1".into(),
                vec![
                    remote_task("t_keep", "Keep me", false),
                    remote_task("t_del", "Old", true),
                ],
            );
        }

        sync_remote_to_db_delta_with(&api, &db, None)
            .await
            .expect("sync should succeed");

        let tasks = db.get_tasks_for_list("l1").unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "t_keep");
    }

    #[tokio::test]
    async fn test_sync_remote_to_db_delta_returns_err_on_partial_list_failure() {
        let db = Database::new(":memory:").unwrap();
        let api = MockTasksApi::default();
        {
            let mut st = api.state.lock().unwrap();
            st.lists = vec![
                TaskList {
                    id: "l_ok".into(),
                    title: "OK".into(),
                    updated: None,
                },
                TaskList {
                    id: "l_fail".into(),
                    title: "Rate Limited".into(),
                    updated: None,
                },
            ];
            st.tasks_by_list.insert(
                "l_ok".into(),
                vec![remote_task("t_ok", "Healthy task", false)],
            );
            st.failing_list_ids.insert("l_fail".into());
        }

        let res = sync_remote_to_db_delta_with(&api, &db, None).await;
        assert!(res.is_err(), "partial list failure must error so watermark does not advance");
        let saved_ok = db.get_tasks_for_list("l_ok").unwrap();
        assert_eq!(saved_ok.len(), 1);
        assert_eq!(saved_ok[0].id, "t_ok");
    }

    #[tokio::test]
    async fn test_sync_local_to_db_migrates_lists_creates_updates_and_deletes() {
        let db = Database::new(":memory:").unwrap();
        db.save_task_lists(&[
            TaskList {
                id: "list_offline".into(),
                title: "Offline List".into(),
                updated: None,
            },
            TaskList {
                id: "l_remote".into(),
                title: "Remote List".into(),
                updated: None,
            },
        ])
        .unwrap();

        db.save_tasks(&[
            TaskLocal {
                id: "local_1".into(),
                list_id: "list_offline".into(),
                title: Some("Created offline".into()),
                is_completed: false,
                notes: None,
                due: None,
                completed: None,
                parent: None,
                updated: None,
                is_dirty: true,
                is_deleted: false,
            },
            TaskLocal {
                id: "t_edit".into(),
                list_id: "l_remote".into(),
                title: Some("Edited title".into()),
                is_completed: true,
                notes: None,
                due: None,
                completed: None,
                parent: None,
                updated: None,
                is_dirty: true,
                is_deleted: false,
            },
            TaskLocal {
                id: "t_rm".into(),
                list_id: "l_remote".into(),
                title: Some("Delete me".into()),
                is_completed: false,
                notes: None,
                due: None,
                completed: None,
                parent: None,
                updated: None,
                is_dirty: true,
                is_deleted: true,
            },
        ])
        .unwrap();

        let api = MockTasksApi::default();
        sync_local_to_db_with(&api, &db)
            .await
            .expect("local sync should succeed");

        let st = api.state.lock().unwrap().clone();
        assert_eq!(st.created_lists, vec!["Offline List"]);
        assert_eq!(st.created_tasks, vec!["local_1"]);
        assert_eq!(st.patched_tasks, vec!["t_edit"]);
        assert_eq!(st.deleted_tasks, vec!["t_rm"]);

        assert!(db.get_dirty_task().unwrap().is_empty());
        assert!(db.get_pending_deletions().unwrap().is_empty());
        assert!(db.get_dirty_task_lists().unwrap().is_empty());

        let migrated_tasks = db.get_tasks_for_list("remote_list_1").unwrap();
        assert_eq!(migrated_tasks.len(), 1);
        assert_eq!(migrated_tasks[0].id, "remote_local_1");
    }
}
