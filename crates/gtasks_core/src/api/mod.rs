use chrono::{DateTime, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};

const MAX_TRANSIENT_ATTEMPTS: u32 = 3;

/// A Google Tasks list resource.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TaskList {
    pub id: String,
    pub title: String,
    pub updated: Option<String>,
}

/// Paginated response wrapper returned by the Google Tasks `users/@me/lists` endpoint.
#[derive(Debug, Serialize, Deserialize)]
pub struct TaskListsResponse {
    pub items: Option<Vec<TaskList>>,
    #[serde(rename = "nextPageToken")]
    pub next_page_token: Option<String>,
}

/// Raw task resource returned by the Google Tasks v1 REST API.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TaskGet {
    pub id: String,
    pub title: Option<String>,
    pub status: Option<String>,
    pub notes: Option<String>,
    pub due: Option<String>,
    pub completed: Option<String>,
    pub parent: Option<String>,
    pub updated: Option<String>,
    pub deleted: Option<bool>,
}

/// Local SQLite-backed task model with offline dirty and soft-delete tracking.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TaskLocal {
    pub id: String,
    pub list_id: String,
    pub title: Option<String>,
    pub is_completed: bool,
    pub notes: Option<String>,
    pub due: Option<DateTime<Utc>>,
    pub completed: Option<DateTime<Utc>>,
    pub parent: Option<String>,
    pub updated: Option<DateTime<Utc>>,
    pub is_dirty: bool,
    pub is_deleted: bool,
}

/// Paginated response wrapper returned by the Google Tasks `lists/{listId}/tasks` endpoint.
#[derive(Debug, Serialize, Deserialize)]
pub struct TasksResponse {
    pub items: Option<Vec<TaskGet>>,
    #[serde(rename = "nextPageToken")]
    pub next_page_token: Option<String>,
}

/// Builder for partial `PATCH` updates against a Google Task.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TaskPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
}

impl TaskPatch {
    /// Creates an empty [`TaskPatch`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the task title.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Sets the task notes/description.
    pub fn notes(mut self, notes: impl Into<String>) -> Self {
        self.notes = Some(notes.into());
        self
    }

    /// Sets completion status using Google Tasks `"completed"` / `"needsAction"` values.
    pub fn completed(mut self, completed: bool) -> Self {
        let status = if completed {
            TaskStatus::Completed
        } else {
            TaskStatus::NeedsAction
        };
        self.status = Some(status.as_str().to_string());
        self
    }

    /// Sets the RFC3339 due timestamp.
    pub fn due(mut self, due: &DateTime<Utc>) -> Self {
        self.due = Some(due.to_rfc3339());
        self
    }
}

/// Asynchronous client for the Google Tasks v1 REST API.
///
/// Features connection/request timeouts, singleflight 401 access-token refresh,
/// and bounded exponential backoff with jitter on HTTP 429 and 5xx errors.
#[derive(Clone)]
pub struct GoogleTasksClient {
    pub client: reqwest::Client,
    pub access_token: Arc<RwLock<String>>,
    refresh_lock: Arc<Mutex<()>>,
}

impl fmt::Debug for GoogleTasksClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleTasksClient")
            .field("access_token", &"[REDACTED]")
            .finish()
    }
}

fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Computes bounded exponential backoff with jitter (`200ms * 2^attempt + 0..=100ms`),
/// honoring numeric `Retry-After` headers clamped to `1..=10` seconds.
pub fn retry_backoff_duration(attempt: u32, retry_after_header: Option<&str>) -> Duration {
    if let Some(secs) = retry_after_header.and_then(|v| v.trim().parse::<u64>().ok()) {
        return Duration::from_secs(secs.clamp(1, 10));
    }
    let exp_ms = 200u64.saturating_mul(1u64 << attempt.min(4)).min(3200);
    let jitter_ms = rand::thread_rng().gen_range(0..=100);
    Duration::from_millis(exp_ms + jitter_ms)
}

impl GoogleTasksClient {
    /// Creates a new [`GoogleTasksClient`] with 10s connect and 30s request timeouts.
    pub fn new(access_token: String) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            client,
            access_token: Arc::new(RwLock::new(access_token)),
            refresh_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Returns a snapshot of the current bearer access token.
    pub async fn get_access_token(&self) -> String {
        self.access_token.read().await.clone()
    }

    /// Fetches all task lists for the authenticated user, automatically following `nextPageToken`.
    pub async fn get_task_lists(&self) -> crate::Result<Vec<TaskList>> {
        let url = "https://www.googleapis.com/tasks/v1/users/@me/lists";
        let mut all_lists = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let response = self
                .execute_with_retry(|client, token| {
                    let mut req = client.get(url).bearer_auth(token);
                    if let Some(ref pt) = page_token {
                        req = req.query(&[("pageToken", pt)]);
                    }
                    req
                })
                .await?;
            let response = response.error_for_status()?;
            let task_lists_response: TaskListsResponse = response.json().await?;

            if let Some(items) = task_lists_response.items {
                all_lists.extend(items);
            }

            match task_lists_response.next_page_token {
                Some(token) if !token.is_empty() => page_token = Some(token),
                _ => break,
            }
        }

        Ok(all_lists)
    }

    /// Creates a new remote Google Task list with `title`.
    pub async fn create_task_list(&self, title: &str) -> crate::Result<TaskList> {
        let url = "https://www.googleapis.com/tasks/v1/users/@me/lists";
        let payload = serde_json::json!({ "title": title });
        let response = self
            .execute_with_retry(|client, token| client.post(url).bearer_auth(token).json(&payload))
            .await?;
        let response = response.error_for_status()?;
        let created: TaskList = response.json().await?;
        Ok(created)
    }

    /// Deletes a remote Google Task list by ID (`404`/`204` treated as already deleted).
    pub async fn delete_task_list(&self, list_id: &str) -> crate::Result<()> {
        let url = format!(
            "https://www.googleapis.com/tasks/v1/users/@me/lists/{}",
            encode_path_segment(list_id)
        );
        let response = self
            .execute_with_retry(|client, token| client.delete(&url).bearer_auth(token))
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND
            || response.status() == reqwest::StatusCode::NO_CONTENT
        {
            return Ok(());
        }
        response.error_for_status()?;
        Ok(())
    }

    /// Fetches tasks for `list_id`, optionally filtered by an `updated_min` RFC3339 delta timestamp.
    pub async fn get_tasks(
        &self,
        list_id: &str,
        show_completed: bool,
        updated_min: Option<&DateTime<Utc>>,
    ) -> crate::Result<Vec<TaskGet>> {
        let url = format!(
            "https://www.googleapis.com/tasks/v1/lists/{}/tasks",
            encode_path_segment(list_id)
        );

        let updated_min_str = updated_min.map(|dt| dt.to_rfc3339());
        let mut all_tasks = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let response = self
                .execute_with_retry(|client, token| {
                    let mut query = vec![
                        ("showCompleted", show_completed.to_string()),
                        ("showHidden", show_completed.to_string()),
                        ("showDeleted", "true".to_string()),
                    ];
                    if let Some(ref dt_str) = updated_min_str {
                        query.push(("updatedMin", dt_str.clone()));
                    }
                    if let Some(ref pt) = page_token {
                        query.push(("pageToken", pt.clone()));
                    }
                    client.get(&url).bearer_auth(token).query(&query)
                })
                .await?;
            let response = response.error_for_status()?;
            let tasks_response: TasksResponse = response.json().await?;

            if let Some(items) = tasks_response.items {
                all_tasks.extend(items);
            }

            match tasks_response.next_page_token {
                Some(token) if !token.is_empty() => page_token = Some(token),
                _ => break,
            }
        }

        Ok(all_tasks)
    }

    /// Creates a new task in `list_id` from a local task representation.
    pub async fn create_task(&self, list_id: &str, task: &TaskLocal) -> crate::Result<TaskGet> {
        let url = format!(
            "https://www.googleapis.com/tasks/v1/lists/{}/tasks",
            encode_path_segment(list_id)
        );
        let body = serde_json::json!({
            "title": task.title,
            "notes": task.notes,
            "due": task.due.map(|d| d.to_rfc3339()),
            "parent": task.parent,
        });

        let response = self
            .execute_with_retry(|client, token| client.post(&url).bearer_auth(token).json(&body))
            .await?;
        let response = response.error_for_status()?;
        let created_task: TaskGet = response.json().await?;
        Ok(created_task)
    }

    /// Applies a partial [`TaskPatch`] to `task_id` in `list_id`.
    pub async fn patch_task(
        &self,
        list_id: &str,
        task_id: &str,
        patch: &TaskPatch,
    ) -> crate::Result<TaskGet> {
        let url = format!(
            "https://www.googleapis.com/tasks/v1/lists/{}/tasks/{}",
            encode_path_segment(list_id),
            encode_path_segment(task_id)
        );
        let response = self
            .execute_with_retry(|client, token| client.patch(&url).bearer_auth(token).json(patch))
            .await?;
        let response = response.error_for_status()?;
        let updated_task: TaskGet = response.json().await?;
        Ok(updated_task)
    }

    /// Updates task fields using optional parameters built into a [`TaskPatch`].
    pub async fn update_task(
        &self,
        list_id: &str,
        task_id: &str,
        title: Option<&str>,
        notes: Option<&str>,
        completed: Option<bool>,
        due: Option<&DateTime<Utc>>,
    ) -> crate::Result<TaskGet> {
        let mut patch = TaskPatch::new();
        if let Some(t) = title {
            patch = patch.title(t);
        }
        if let Some(n) = notes {
            patch = patch.notes(n);
        }
        if let Some(c) = completed {
            patch = patch.completed(c);
        }
        if let Some(d) = due {
            patch = patch.due(d);
        }
        self.patch_task(list_id, task_id, &patch).await
    }

    /// Toggles a task's completion status remotely.
    pub async fn toggle_task_completion(
        &self,
        list_id: &str,
        task_id: &str,
        completed: bool,
    ) -> crate::Result<TaskGet> {
        self.update_task(list_id, task_id, None, None, Some(completed), None)
            .await
    }

    async fn execute_with_retry(
        &self,
        build_request: impl Fn(&reqwest::Client, &str) -> reqwest::RequestBuilder,
    ) -> crate::Result<reqwest::Response> {
        let mut attempt: u32 = 0;
        let mut did_refresh = false;

        loop {
            let token = self.access_token.read().await.clone();
            let request = build_request(&self.client, &token);
            let response = match request.send().await {
                Ok(resp) => resp,
                Err(err)
                    if (err.is_timeout() || err.is_connect())
                        && attempt + 1 < MAX_TRANSIENT_ATTEMPTS =>
                {
                    let delay = retry_backoff_duration(attempt, None);
                    tracing::warn!(
                        "Transient HTTP transport error ({}); retrying in {:?}...",
                        err,
                        delay
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };

            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && !did_refresh {
                did_refresh = true;
                let _guard = self.refresh_lock.lock().await;
                let latest = self.access_token.read().await.clone();
                if latest != token {
                    continue;
                }

                if let Ok(Ok(refresh_token)) =
                    tokio::task::spawn_blocking(crate::auth::keyring::get_refresh_token).await
                {
                    if let Ok(token_response) =
                        crate::auth::refresh_access_token(&refresh_token).await
                    {
                        let mut token_writer = self.access_token.write().await;
                        *token_writer = token_response.access_token;
                        continue;
                    }
                }
                return Ok(response);
            }

            if (status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
                && attempt + 1 < MAX_TRANSIENT_ATTEMPTS
            {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok());
                let delay = retry_backoff_duration(attempt, retry_after);
                tracing::warn!(
                    "Google Tasks API returned {}; backing off for {:?} (attempt {}/{})...",
                    status,
                    delay,
                    attempt + 1,
                    MAX_TRANSIENT_ATTEMPTS
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }

            return Ok(response);
        }
    }

    /// Deletes a remote task (`404` treated as already deleted).
    pub async fn delete_task(&self, list_id: &str, task_id: &str) -> crate::Result<()> {
        let url = format!(
            "https://www.googleapis.com/tasks/v1/lists/{}/tasks/{}",
            encode_path_segment(list_id),
            encode_path_segment(task_id)
        );

        let response = self
            .execute_with_retry(|client, token| client.delete(&url).bearer_auth(token))
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        response.error_for_status()?;
        Ok(())
    }
}

impl TaskLocal {
    /// Converts a remote [`TaskGet`] payload into a clean [`TaskLocal`] model for `list_id`.
    pub fn from_task_get(task_get: TaskGet, list_id: String) -> Self {
        let due = task_get.due.as_ref().and_then(|due_str| {
            DateTime::parse_from_rfc3339(due_str)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        let completed = task_get.completed.as_ref().and_then(|completed_str| {
            DateTime::parse_from_rfc3339(completed_str)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        let updated = task_get.updated.as_ref().and_then(|updated_str| {
            DateTime::parse_from_rfc3339(updated_str)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });
        let is_dirty = false;
        let is_deleted = task_get.deleted.unwrap_or(false);
        let is_completed =
            task_get.status.as_deref().map(TaskStatus::from) == Some(TaskStatus::Completed);

        TaskLocal {
            id: task_get.id,
            list_id,
            title: task_get.title,
            is_completed,
            notes: task_get.notes,
            due,
            completed,
            parent: task_get.parent,
            updated,
            is_dirty,
            is_deleted,
        }
    }

    /// Returns `true` if the task has an unsynced local-only ID (`""` or `"local_*"`).
    pub fn is_local_id(&self) -> bool {
        TaskId::new(&self.id).is_local()
    }

    /// Returns `true` if the task belongs to an unsynced local-only list (`"list_*"`).
    pub fn is_local_list(&self) -> bool {
        TaskListId::new(&self.list_id).is_local()
    }

    /// Returns a cloned [`TaskLocal`] with `is_completed` toggled and `completed` timestamp updated.
    pub fn toggle_task_completion(&self) -> TaskLocal {
        let mut updated_task = self.clone();
        updated_task.is_completed = !self.is_completed;
        if updated_task.is_completed {
            updated_task.completed = Some(Utc::now());
        } else {
            updated_task.completed = None;
        }
        updated_task
    }
}

/// Completion state representation matching Google Tasks API `"needsAction"` / `"completed"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskStatus {
    NeedsAction,
    Completed,
}

impl TaskStatus {
    /// Returns the Google Tasks API string representation (`"needsAction"` or `"completed"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskStatus::NeedsAction => "needsAction",
            TaskStatus::Completed => "completed",
        }
    }
}

impl From<&str> for TaskStatus {
    fn from(s: &str) -> Self {
        match s {
            "completed" => TaskStatus::Completed,
            _ => TaskStatus::NeedsAction,
        }
    }
}

/// Strongly-typed task identifier wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub String);

impl TaskId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn is_local(&self) -> bool {
        self.0.is_empty() || self.0.starts_with("local_")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly-typed task list identifier wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskListId(pub String);

impl TaskListId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn is_local(&self) -> bool {
        self.0.starts_with("list_")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TaskListId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Trait abstracting Google Tasks API operations for testing and dependency injection.
pub trait TasksApi: Send + Sync {
    fn get_task_lists(&self) -> impl Future<Output = crate::Result<Vec<TaskList>>> + Send;
    fn create_task_list(&self, title: &str) -> impl Future<Output = crate::Result<TaskList>> + Send;
    fn delete_task_list(&self, list_id: &str) -> impl Future<Output = crate::Result<()>> + Send;
    fn get_tasks(
        &self,
        list_id: &str,
        show_completed: bool,
        updated_min: Option<&DateTime<Utc>>,
    ) -> impl Future<Output = crate::Result<Vec<TaskGet>>> + Send;
    fn create_task(
        &self,
        list_id: &str,
        task: &TaskLocal,
    ) -> impl Future<Output = crate::Result<TaskGet>> + Send;
    fn patch_task(
        &self,
        list_id: &str,
        task_id: &str,
        patch: &TaskPatch,
    ) -> impl Future<Output = crate::Result<TaskGet>> + Send;
    fn delete_task(
        &self,
        list_id: &str,
        task_id: &str,
    ) -> impl Future<Output = crate::Result<()>> + Send;
}

impl TasksApi for GoogleTasksClient {
    fn get_task_lists(&self) -> impl Future<Output = crate::Result<Vec<TaskList>>> + Send {
        self.get_task_lists()
    }
    fn create_task_list(&self, title: &str) -> impl Future<Output = crate::Result<TaskList>> + Send {
        self.create_task_list(title)
    }
    fn delete_task_list(&self, list_id: &str) -> impl Future<Output = crate::Result<()>> + Send {
        self.delete_task_list(list_id)
    }
    fn get_tasks(
        &self,
        list_id: &str,
        show_completed: bool,
        updated_min: Option<&DateTime<Utc>>,
    ) -> impl Future<Output = crate::Result<Vec<TaskGet>>> + Send {
        self.get_tasks(list_id, show_completed, updated_min)
    }
    fn create_task(
        &self,
        list_id: &str,
        task: &TaskLocal,
    ) -> impl Future<Output = crate::Result<TaskGet>> + Send {
        self.create_task(list_id, task)
    }
    fn patch_task(
        &self,
        list_id: &str,
        task_id: &str,
        patch: &TaskPatch,
    ) -> impl Future<Output = crate::Result<TaskGet>> + Send {
        self.patch_task(list_id, task_id, patch)
    }
    fn delete_task(
        &self,
        list_id: &str,
        task_id: &str,
    ) -> impl Future<Output = crate::Result<()>> + Send {
        self.delete_task(list_id, task_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_task_patch_serialization() {
        let patch = TaskPatch::new()
            .title("Deploy v0.1.3")
            .completed(true);
        let json = serde_json::to_value(&patch).expect("serialize patch");
        assert_eq!(json["title"], "Deploy v0.1.3");
        assert_eq!(json["status"], "completed");
        assert!(json.get("notes").is_none());
        assert!(json.get("due").is_none());
    }

    #[test]
    fn test_task_status_conversion() {
        assert_eq!(TaskStatus::from("completed"), TaskStatus::Completed);
        assert_eq!(TaskStatus::from("needsAction"), TaskStatus::NeedsAction);
        assert_eq!(TaskStatus::Completed.as_str(), "completed");
        assert_eq!(TaskStatus::NeedsAction.as_str(), "needsAction");
    }

    #[test]
    fn test_client_debug_redacts_token() {
        let client = GoogleTasksClient::new("ya29.very-secret-bearer".to_string());
        let dbg = format!("{client:?}");
        assert!(!dbg.contains("very-secret-bearer"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn test_retry_backoff_duration_bounds() {
        let d0 = retry_backoff_duration(0, None);
        assert!(d0 >= Duration::from_millis(200) && d0 <= Duration::from_millis(300));

        let d2 = retry_backoff_duration(2, None);
        assert!(d2 >= Duration::from_millis(800) && d2 <= Duration::from_millis(900));

        assert_eq!(retry_backoff_duration(0, Some("4")), Duration::from_secs(4));
        assert_eq!(retry_backoff_duration(0, Some("999")), Duration::from_secs(10));
    }
}
