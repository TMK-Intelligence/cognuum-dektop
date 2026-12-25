//! The four device-unlock commands, and the hook that keeps the vault in step
//! with the in-memory session. The rules live in `unlock.rs`; this file only
//! connects them to the windows, the session broker and the platform.
//!
//! Like every other native command these answer only the exact channel origin
//! in `main` / `workspace-*` (`desktop::verify`). None of them accepts or
//! returns a token: `desktop_unlock` puts the restored session where a
//! sign-in would have put it, and the page reads it through the existing
//! `desktop_auth_read` under the existing lease.
//!
//! Lock order: the vault's own lock may be held while the session broker is
//! read; never the reverse. Platform calls (which can block on a prompt) run
//! on blocking threads, never on the event loop.

use crate::desktop::verify;
use crate::unlock::{Custody, NoCustody, Status, UnlockError, UnlockState};
use crate::workspace::{WorkspaceState, AUTH_EVENT, SESSION_KEY};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

/// What this build advertises to the hosted application. The page still asks
/// `desktop_unlock_status` before offering anything.
#[cfg(target_os = "macos")]
pub const METHOD: &str = "touch-id";
#[cfg(windows)]
pub const METHOD: &str = "windows-hello";

pub struct Unlock {
    state: UnlockState,
    custody: Arc<dyn Custody>,
}

impl Unlock {
    /// Never fails: a machine where the vault cannot keep its file simply has
    /// no device unlock, and the application starts as it always did.
    pub fn new(app: &AppHandle) -> Self {
        let Ok(dir) = app.path().app_config_dir() else {
            return Self {
                state: UnlockState::new(std::env::temp_dir().join("cognuum-unlock-unavailable")),
                custody: Arc::new(NoCustody),
            };
        };
        let identifier = app.config().identifier.as_str();
        #[cfg(target_os = "macos")]
        let custody: Arc<dyn Custody> =
            Arc::new(crate::unlock_macos::KeychainCustody::new(identifier));
        #[cfg(windows)]
        let custody: Arc<dyn Custody> =
            Arc::new(crate::unlock_windows::HelloCustody::new(identifier));
        Self {
            state: UnlockState::new(dir),
            custody,
        }
    }

    fn status(&self) -> Status {
        self.state.status(self.custody.as_ref(), now())
    }
}

/// Before 1970 reads as zero, which makes every sealed copy look as if it
/// came from the future and therefore unusable.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn live_session(app: &AppHandle) -> Option<String> {
    app.state::<WorkspaceState>()
        .auth
        .lock()
        .ok()
        .and_then(|auth| auth.read(SESSION_KEY).ok().flatten())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, UnlockError> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| String::from(UnlockError::Failed))?
        .map_err(String::from)
}

#[tauri::command]
pub async fn desktop_unlock_status(window: WebviewWindow) -> Result<Status, String> {
    verify(&window)?;
    let app = window.app_handle().clone();
    blocking(move || Ok(app.state::<Unlock>().status())).await
}

#[tauri::command]
pub async fn desktop_unlock_enable(window: WebviewWindow) -> Result<Status, String> {
    verify(&window)?;
    let app = window.app_handle().clone();
    blocking(move || {
        let unlock = app.state::<Unlock>();
        unlock
            .state
            .enable(unlock.custody.as_ref(), &|| live_session(&app), now())?;
        Ok(unlock.status())
    })
    .await
}

#[tauri::command]
pub async fn desktop_unlock_disable(window: WebviewWindow) -> Result<Status, String> {
    verify(&window)?;
    let app = window.app_handle().clone();
    blocking(move || {
        let unlock = app.state::<Unlock>();
        unlock.state.disable(unlock.custody.as_ref());
        Ok(unlock.status())
    })
    .await
}

/// Verifies the member through the platform and, on success, installs the
/// sealed session as the shared session. Only the primary window signs in.
#[tauri::command]
pub async fn desktop_unlock(window: WebviewWindow) -> Result<(), String> {
    verify(&window)?;
    if window.label() != "main" {
        return Err(UnlockError::Failed.into());
    }
    let app = window.app_handle().clone();
    if live_session(&app).is_some() {
        return Ok(());
    }
    let worker = app.clone();
    let (session, _) = blocking(move || {
        let unlock = worker.state::<Unlock>();
        unlock.state.unlock(unlock.custody.as_ref(), now())
    })
    .await?;
    // The prompt can stay up for a long time. The page that asked must still
    // be the trusted one.
    verify(&window)?;
    let state = app.state::<WorkspaceState>();
    // The lease every window's SDK holds across read/refresh/write: a restored
    // session never lands in the middle of another window's operation.
    let lease = tokio::time::timeout(
        Duration::from_secs(30),
        Arc::clone(&state.auth_lock).lock_owned(),
    )
    .await
    .map_err(|_| String::from(UnlockError::Busy))?;
    let change = {
        let mut auth = state
            .auth
            .lock()
            .map_err(|_| String::from(UnlockError::Failed))?;
        if auth.owner().is_some() {
            // A sign-in finished while the prompt was up. It wins.
            None
        } else {
            auth.write(SESSION_KEY.into(), Some(session.as_str().to_owned()))
                .map_err(|_| String::from(UnlockError::Failed))?
        }
    };
    drop(lease);
    if let Some(change) = change {
        // Only a revision and an event name; each window re-reads the broker.
        for other in app.webview_windows().into_values() {
            if verify(&other).is_ok() {
                let _ = other.emit(AUTH_EVENT, &change);
            }
        }
    }
    Ok(())
}

/// Called by the session broker after every accepted write. Runs on the event
/// loop: it seals (public key only) and writes one small file, and hands any
/// platform call to a blocking thread.
pub fn session_changed(app: &AppHandle, event: &str) {
    let Some(unlock) = app.try_state::<Unlock>() else {
        return;
    };
    let session = live_session(app);
    let ended = unlock
        .state
        .session_changed(session.as_deref(), event == "SIGNED_IN", now());
    if let Some(ended) = ended {
        let custody = Arc::clone(&unlock.custody);
        tauri::async_runtime::spawn_blocking(move || {
            custody.destroy(&ended.owner, &ended.custody);
        });
    }
}
