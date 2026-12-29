use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

use super::Session;
use super::client::Stack;

const MAX_AGE: Duration = Duration::from_secs(600);

struct Known {
    stacks: Arc<Vec<Stack>>,
    checked: Option<Instant>,
}

#[derive(Default)]
pub struct StackList {
    known: Mutex<Option<Known>>,
    refreshing: AtomicBool,
}

fn file(session: &Session) -> PathBuf {
    session.cache_dir.join("stacks.json")
}

async fn saved(session: &Session) -> Option<Known> {
    let bytes = tokio::fs::read(file(session)).await.ok()?;
    Some(Known {
        stacks: serde_json::from_slice(&bytes).ok()?,
        checked: None,
    })
}

async fn fetch(session: &Session) -> Result<Known, String> {
    log::info!("Loading the Immich stacks");
    let started = Instant::now();
    let stacks = Arc::new(session.client.stacks().await?);
    log::info!(
        "Loaded {} Immich stacks in {:.1}s",
        stacks.len(),
        started.elapsed().as_secs_f32()
    );
    Ok(Known {
        stacks,
        checked: Some(Instant::now()),
    })
}

fn save(session: &Session, stacks: &[Stack]) {
    let path = file(session);
    let result = std::fs::create_dir_all(&session.cache_dir)
        .and_then(|()| Ok(serde_json::to_vec(stacks)?))
        .and_then(|bytes| crate::library::file_ops::write_file_atomic(&path, &bytes));
    if let Err(e) = result {
        log::warn!("Could not save '{}': {e}", path.display());
    }
}

pub async fn current(
    app_handle: &AppHandle,
    session: &Arc<Session>,
) -> Result<Arc<Vec<Stack>>, String> {
    let mut known = session.stacks.known.lock().await;
    if known.is_none() {
        *known = saved(session).await;
    }
    if let Some(Known { stacks, checked }) = known.as_ref() {
        if checked.is_none_or(|at| at.elapsed() >= MAX_AGE)
            && !session.stacks.refreshing.swap(true, Ordering::Relaxed)
        {
            tauri::async_runtime::spawn(refresh(
                app_handle.clone(),
                session.clone(),
                stacks.clone(),
            ));
        }
        return Ok(stacks.clone());
    }
    let fetched = fetch(session).await?;
    save(session, &fetched.stacks);
    let stacks = fetched.stacks.clone();
    *known = Some(fetched);
    Ok(stacks)
}

async fn refresh(app_handle: AppHandle, session: Arc<Session>, old: Arc<Vec<Stack>>) {
    match fetch(&session).await {
        Ok(fetched) => {
            let mut known = session.stacks.known.lock().await;
            if known.as_ref().is_some_and(|k| Arc::ptr_eq(&k.stacks, &old)) {
                let changed = fetched.stacks != old;
                if changed {
                    save(&session, &fetched.stacks);
                }
                *known = Some(fetched);
                if changed {
                    let _ = app_handle.emit("immich-library-changed", json!({}));
                }
            }
        }
        Err(e) => log::warn!("Could not refresh the Immich stacks: {e}"),
    }
    session.stacks.refreshing.store(false, Ordering::Relaxed);
}

pub async fn forget(session: &Session) {
    let mut known = session.stacks.known.lock().await;
    *known = None;
    let _ = tokio::fs::remove_file(file(session)).await;
}
