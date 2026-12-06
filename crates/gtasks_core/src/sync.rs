use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{self, Duration};

use crate::api::GoogleTasksClient;
use crate::db::Database;
use crate::error::GTasksError;
use crate::{obtain_authenticated_client, sync_local_to_db, sync_remote_to_db_delta};

/// Commands accepted by the [`SyncManager`] background actor.
#[derive(Debug, Clone)]
pub enum SyncCommand {
    /// Triggers an immediate two-way delta sync and resets the polling timer.
    TriggerImmediateSync,
    /// Switches polling cadence between active (30s) and idle (180s) intervals.
    SetWindowActive(bool),
}

/// Lifecycle events emitted by [`SyncManager`] to UI consumers.
#[derive(Debug, Clone)]
pub enum SyncEvent {
    SyncStarted { is_manual: bool },
    SyncFinished(Result<DateTime<Utc>, String>),
}

/// Background actor coordinating periodic and focus-driven synchronization with Google Tasks.
pub struct SyncManager {
    cmd_tx: mpsc::Sender<SyncCommand>,
}

impl SyncManager {
    /// Spawns a [`SyncManager`] backed by `"task_lists.db"` in the current working directory.
    pub fn spawn(event_tx: mpsc::Sender<SyncEvent>) -> Arc<Self> {
        Self::spawn_with_db_path(event_tx, "task_lists.db")
    }

    /// Spawns a [`SyncManager`] backed by a custom SQLite file path.
    pub fn spawn_with_db_path(
        event_tx: mpsc::Sender<SyncEvent>,
        db_path: impl Into<String>,
    ) -> Arc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let path = db_path.into();

        tokio::spawn(async move {
            run_sync_actor(cmd_rx, event_tx, path).await;
        });

        Arc::new(Self { cmd_tx })
    }

    /// Enqueues an immediate sync request (non-blocking; drops if channel is full).
    pub fn trigger_sync(&self) {
        let _ = self.cmd_tx.try_send(SyncCommand::TriggerImmediateSync);
    }

    /// Updates window activity state; gaining focus triggers an immediate background sync.
    pub fn set_window_active(&self, active: bool) {
        let _ = self.cmd_tx.try_send(SyncCommand::SetWindowActive(active));
    }
}

async fn run_sync_actor(
    mut cmd_rx: mpsc::Receiver<SyncCommand>,
    event_tx: mpsc::Sender<SyncEvent>,
    db_path: String,
) {
    let mut is_active = true;
    let mut last_sync_time: Option<DateTime<Utc>> = None;
    let mut client: Option<GoogleTasksClient> = None;
    let mut db: Option<Database> = None;

    let active_duration = Duration::from_secs(30);
    let idle_duration = Duration::from_secs(180);

    let mut timer = time::interval(active_duration);
    timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SyncCommand::TriggerImmediateSync) => {
                        let _ = event_tx.send(SyncEvent::SyncStarted { is_manual: true }).await;
                        let res = perform_single_sync(
                            &mut client,
                            &mut db,
                            &mut last_sync_time,
                            &db_path,
                        )
                        .await
                        .map_err(|e| e.to_string());
                        let _ = event_tx.send(SyncEvent::SyncFinished(res)).await;
                        timer.reset();
                    }
                    Some(SyncCommand::SetWindowActive(active)) => {
                        let became_active = active && !is_active;
                        is_active = active;
                        let new_duration = if is_active { active_duration } else { idle_duration };
                        timer = time::interval(new_duration);
                        timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

                        if became_active {
                            tracing::info!("Window focused — triggering immediate background delta sync");
                            let _ = event_tx.send(SyncEvent::SyncStarted { is_manual: false }).await;
                            let res = perform_single_sync(
                                &mut client,
                                &mut db,
                                &mut last_sync_time,
                                &db_path,
                            )
                            .await
                            .map_err(|e| e.to_string());
                            let _ = event_tx.send(SyncEvent::SyncFinished(res)).await;
                        }
                    }
                    None => break,
                }
            }
            _ = timer.tick() => {
                let _ = event_tx.send(SyncEvent::SyncStarted { is_manual: false }).await;
                let res = perform_single_sync(
                    &mut client,
                    &mut db,
                    &mut last_sync_time,
                    &db_path,
                )
                .await
                .map_err(|e| e.to_string());
                let _ = event_tx.send(SyncEvent::SyncFinished(res)).await;
            }
        }
    }
}

async fn perform_single_sync(
    client_slot: &mut Option<GoogleTasksClient>,
    db_slot: &mut Option<Database>,
    last_sync_time: &mut Option<DateTime<Utc>>,
    db_path: &str,
) -> crate::Result<DateTime<Utc>> {
    let sync_start = Utc::now();

    if db_slot.is_none() {
        let path = db_path.to_string();
        let opened = tokio::task::spawn_blocking(move || Database::new(&path)).await??;
        *db_slot = Some(opened);
    }

    if client_slot.is_none() {
        *client_slot = Some(obtain_authenticated_client().await?);
    }

    let client = client_slot.as_ref().expect("initialized above");
    let db = db_slot.as_mut().expect("initialized above");

    let sync_res: crate::Result<()> = async {
        sync_local_to_db(client, db).await?;
        sync_remote_to_db_delta(client, db, *last_sync_time).await?;
        Ok(())
    }
    .await;

    if let Err(err) = sync_res {
        let is_auth_err = matches!(&err, GTasksError::Auth(_))
            || matches!(&err, GTasksError::Http(h) if h.status() == Some(reqwest::StatusCode::UNAUTHORIZED));
        if is_auth_err {
            *client_slot = None;
        }
        return Err(err);
    }

    *last_sync_time = Some(sync_start);
    Ok(sync_start)
}
