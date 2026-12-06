# gtasks_core — Rust SDK for Google Tasks API v1

[![Crates.io](https://img.shields.io/crates/v/gtasks_core.svg?style=flat-square)](https://crates.io/crates/gtasks_core)
[![docs.rs](https://img.shields.io/docsrs/gtasks_core?style=flat-square)](https://docs.rs/gtasks_core)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](https://opensource.org/licenses/MIT)
[![CI](https://img.shields.io/github/actions/workflow/status/MCR-Project/google-tasks-gui/ci.yml?branch=main&style=flat-square)](https://github.com/MCR-Project/google-tasks-gui/actions/workflows/ci.yml)

**`gtasks_core`** is an ergonomic, batteries-included async **Rust SDK for the Google Tasks API v1** (`googleapis.com/tasks/v1`).

It wraps OAuth 2.0 PKCE desktop authentication, OS keyring secret storage, resilient HTTP calls (timeouts, singleflight 401 token refresh, bounded exponential backoff on 429/5xx), an offline-first SQLite WAL cache, and natural-language due-date parsing into one cohesive crate.

---

## Why `gtasks_core`?

| Capability | `gtasks_core` | Raw `google-tasks1` (codegen) | Hand-rolled `reqwest` |
| :--- | :--- | :--- | :--- |
| **Ergonomic Typed Client** | `GoogleTasksClient` + `TaskPatch` builder | Verbose `hyper`/service boilerplate | Manual URLs & pagination |
| **OAuth 2.0 PKCE + Keyring** | Built-in loopback listener, CSRF `state`, OS secret store | Bring your own `yup-oauth2` setup | Manual PKCE & token refresh |
| **Resilience & Rate Limits** | 10s/30s timeouts, singleflight 401 refresh, 429/5xx exponential backoff | Minimal defaults | Manual retry loops |
| **Offline-First SQLite Sync** | Built-in SQLite WAL cache, dirty tracking, soft-delete queue | None | Manual schema & sync |
| **Testability** | Mockable `TasksApi` & `TaskRepository` traits | Trait-heavy codegen | Hard to mock |

---

## Installation

```bash
cargo add gtasks_core
```

Or add to `Cargo.toml`:

```toml
[dependencies]
gtasks_core = "0.1.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
chrono = { version = "0.4", features = ["serde"] }
```

### Linux Build Prerequisites

Native headers are required for `keyring` (Secret Service) and TLS:

```bash
# Ubuntu / Debian
sudo apt install build-essential pkg-config libssl-dev libsecret-1-dev

# Fedora
sudo dnf install @development-tools openssl-devel libsecret-devel

# Arch Linux
sudo pacman -S base-devel openssl libsecret
```

### OAuth 2.0 Credentials

Provide your Google Cloud OAuth Desktop Client credentials via environment variables (or compile-time `GOOGLE_CLIENT_ID` / `GOOGLE_CLIENT_SECRET`):

```bash
export GOOGLE_CLIENT_ID="your-client-id.apps.googleusercontent.com"
export GOOGLE_CLIENT_SECRET="your-client-secret"
```

---

## Quickstart

### 1. Authenticate & Manage Tasks (`GoogleTasksClient`)

```rust,no_run
use gtasks_core::{obtain_authenticated_client, TaskPatch};
use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    // Checks OS keyring -> refreshes token (or evicts revoked token and runs PKCE browser flow)
    let client = obtain_authenticated_client().await?;

    // Fetch all task lists (handles nextPageToken pagination automatically)
    let lists = client.get_task_lists().await?;
    for list in &lists {
        println!("{} ({})", list.title, list.id);
    }

    // Create a list and patch a task
    let list = client.create_task_list("Engineering").await?;
    let tasks = client.get_tasks(&list.id, false, None).await?;
    if let Some(first) = tasks.first() {
        let patch = TaskPatch::new().title("Ship v0.1.3").completed(true);
        client.patch_task(&list.id, &first.id, &patch).await?;
    }

    Ok(())
}
```

### 2. Offline-First SQLite WAL Sync

```rust,no_run
use gtasks_core::{obtain_authenticated_client, sync_local_to_db, sync_remote_to_db, Database};
use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let client = obtain_authenticated_client().await?;
    let mut db = Database::new("tasks_cache.db")?;

    // Push offline creations/edits/deletions, then pull remote updates
    sync_local_to_db(&client, &mut db).await?;
    sync_remote_to_db(&client, &mut db).await?;

    for task in db.get_all_tasks()? {
        let mark = if task.is_completed { "x" } else { " " };
        println!("[{}] {}", mark, task.title.unwrap_or_default());
    }

    Ok(())
}
```

### 3. Mockable Sync Testing (`TasksApi` & `TaskRepository`)

`sync_remote_to_db_delta_with` and `sync_local_to_db_with` accept generic `TasksApi` and `TaskRepository` implementations so downstream apps can test sync logic offline with `Database::new(":memory:")` and mock API clients.

---

## Exported API Quick Reference

| Symbol | Kind | Purpose |
| :--- | :--- | :--- |
| `obtain_authenticated_client` | Async fn | Keyring refresh -> PKCE browser fallback, returns `GoogleTasksClient` |
| `GoogleTasksClient` | Struct | Async Google Tasks v1 REST client with timeouts, 401 refresh, 429/5xx backoff |
| `TasksApi` / `TaskRepository` | Traits | Async API and SQLite repository abstractions for dependency injection & testing |
| `TaskPatch` / `TaskStatus` | Struct / Enum | Partial `PATCH` builder and `"needsAction"` / `"completed"` mapping |
| `Database` | Struct | Thread-safe SQLite WAL cache with dirty tracking and soft-delete queue |
| `sync_remote_to_db` / `sync_remote_to_db_delta` | Async fns | Bounded-concurrency pull sync into SQLite (fails explicitly on partial list errors) |
| `sync_local_to_db` | Async fn | Pushes offline list creations, task creations/patches, and soft deletions |
| `SyncManager` | Struct | Tokio `mpsc` actor managing 30s active / 180s idle sync intervals |
| `parse_nlp_task` | Fn | Word-boundary NLP parser extracting `"today"`, `"tomorrow"`, `"next week"`, weekdays |
| `order_tasks_hierarchically` | Fn | Deterministic parent-child subtask tree ordering |

---

## License

MIT — see `LICENSE.md` in the [repository](https://github.com/MCR-Project/google-tasks-gui).
