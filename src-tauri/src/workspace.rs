//! Workspace metadata is durable; authentication is deliberately process-memory only.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use url::Url;

pub const MAX_WINDOWS: usize = 8;
pub const AUTH_EVENT: &str = "cognuum-desktop-auth";
const MAX_SESSION_BYTES: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct SavedWindow {
    pub label: String,
    pub path: String,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct SavedWorkspace {
    pub version: u8,
    pub owner: String,
    pub windows: Vec<SavedWindow>,
}

pub fn valid_label(label: &str) -> bool {
    label == "main"
        || label
            .strip_prefix("workspace-")
            .and_then(|id| id.parse::<usize>().ok())
            .is_some_and(|id| id > 0 && id < MAX_WINDOWS && label == format!("workspace-{id}"))
}

/// Persist only product routes and a bounded set of non-authentication query fields.
/// Login callbacks, URL fragments and arbitrary query strings never reach disk.
pub fn safe_path(url: &Url, origin: &str) -> Option<String> {
    if !crate::policy::same_origin(url, origin) || url.as_str().len() > 4096 {
        return None;
    }
    let path = url.path();
    if ![
        "/console",
        "/charting",
        "/analysis",
        "/article",
        "/articles",
        "/matrix",
    ]
    .iter()
    .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
    {
        return None;
    }
    let mut clean = Url::parse(origin).ok()?;
    clean.set_path(path);
    for (key, value) in url.query_pairs() {
        if [
            "tab",
            "section",
            "mode",
            "view",
            "id",
            "series",
            "seriesId",
            "series_id",
            "chart",
            "chartId",
            "dashboard",
            "dashboardId",
            "portfolio",
            "portfolioId",
            "symbol",
            "period",
            "range",
        ]
        .contains(&key.as_ref())
            && value.len() <= 256
        {
            clean.query_pairs_mut().append_pair(&key, &value);
        }
    }
    Some(format!(
        "{}{}",
        clean.path(),
        clean.query().map(|q| format!("?{q}")).unwrap_or_default()
    ))
}

impl SavedWorkspace {
    pub fn validated(self, origin: &str) -> Self {
        if self.version != 1 || self.owner.is_empty() || self.owner.len() > 128 {
            return Self::default();
        }
        let mut seen = BTreeSet::new();
        let windows = self
            .windows
            .into_iter()
            .take(MAX_WINDOWS)
            .filter_map(|entry| {
                if !valid_label(&entry.label) || !seen.insert(entry.label.clone()) {
                    return None;
                }
                let url = Url::parse(origin).ok()?.join(&entry.path).ok()?;
                Some(SavedWindow {
                    label: entry.label,
                    path: safe_path(&url, origin)?,
                })
            })
            .collect();
        Self {
            version: 1,
            owner: self.owner,
            windows,
        }
    }
}

/// Atomically replaces `workspace.json` unless `data` matches the last bytes
/// written. Saves run on the event loop for every focus change, so unchanged
/// workspaces must not pay for a synchronous create/write/rename.
/// Returns whether the file was written.
pub fn persist_workspace(
    dir: &Path,
    data: Vec<u8>,
    persisted: &mut Option<Vec<u8>>,
) -> std::io::Result<bool> {
    if persisted.as_deref() == Some(data.as_slice()) {
        return Ok(false);
    }
    fs::create_dir_all(dir)?;
    let temp = dir.join("workspace.json.tmp");
    fs::write(&temp, &data)?;
    fs::rename(temp, dir.join("workspace.json"))?;
    *persisted = Some(data);
    Ok(true)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthChange {
    pub revision: u64,
    pub event: &'static str,
}

#[derive(Default)]
pub struct AuthMemory {
    // All windows use the one supported key. Cache its validated owner so
    // voice eligibility never has to parse a session on the audio path.
    session: Option<String>,
    owner: Option<String>,
    pub revision: u64,
}

impl AuthMemory {
    fn valid_key(key: &str) -> bool {
        key == "sb-cognuum-desktop-auth-token"
    }
    pub fn read(&self, key: &str) -> Result<Option<String>, String> {
        if !Self::valid_key(key) {
            return Err("Unsupported session key".into());
        }
        Ok(self.session.clone())
    }
    pub fn owner(&self) -> Option<String> {
        self.owner.clone()
    }
    /// Allocation-free comparison for hot paths.
    pub fn is_owner(&self, owner: &str) -> bool {
        self.owner.as_deref() == Some(owner)
    }
    pub fn write(
        &mut self,
        key: String,
        value: Option<String>,
    ) -> Result<Option<AuthChange>, String> {
        if !Self::valid_key(&key) {
            return Err("Unsupported session key".into());
        }
        if self.session == value {
            return Ok(None);
        }
        let next_owner = if let Some(raw) = &value {
            if raw.len() > MAX_SESSION_BYTES {
                return Err("Session exceeds size limit".into());
            }
            let parsed: serde_json::Value =
                serde_json::from_str(raw).map_err(|_| "Invalid session")?;
            if !["access_token", "refresh_token"]
                .iter()
                .all(|key| parsed[key].as_str().is_some_and(|v| !v.is_empty()))
            {
                return Err("Invalid session".into());
            }
            let id = parsed["user"]["id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .ok_or("Invalid session")?;
            Some(id.to_owned())
        } else {
            None
        };
        let event = match next_owner.as_deref() {
            None => "SIGNED_OUT",
            Some(owner) if !self.is_owner(owner) => "SIGNED_IN",
            _ => "TOKEN_REFRESHED",
        };
        self.session = value;
        self.owner = next_owner;
        self.revision += 1;
        Ok(Some(AuthChange {
            revision: self.revision,
            event,
        }))
    }
}

pub struct LockHolder {
    pub window: String,
    pub lease: u64,
    pub _guard: OwnedMutexGuard<()>,
}

pub struct WorkspaceState {
    pub auth: Mutex<AuthMemory>,
    pub auth_lock: Arc<AsyncMutex<()>>,
    pub lock_holder: Mutex<Option<LockHolder>>,
    pub generations: Mutex<BTreeMap<String, u64>>,
    pub window_operations: Mutex<()>,
    pub next_lease: std::sync::atomic::AtomicU64,
    pub saved: Mutex<SavedWorkspace>,
    /// Serializes workspace.json writes and remembers the last bytes written,
    /// so focus changes that alter nothing never touch the disk.
    pub persisted: Mutex<Option<Vec<u8>>>,
    /// Set by move/resize/create/destroy; window geometry is only rewritten
    /// when something actually changed since the last successful save.
    pub geometry_dirty: std::sync::atomic::AtomicBool,
    pub ready_owner: Mutex<Option<String>>,
    pub restoring: std::sync::atomic::AtomicBool,
    pub quitting: std::sync::atomic::AtomicBool,
}

impl WorkspaceState {
    pub fn new(saved: SavedWorkspace) -> Self {
        Self {
            auth: Mutex::new(AuthMemory::default()),
            auth_lock: Arc::new(AsyncMutex::new(())),
            lock_holder: Mutex::new(None),
            generations: Mutex::new(BTreeMap::new()),
            window_operations: Mutex::new(()),
            next_lease: std::sync::atomic::AtomicU64::new(1),
            saved: Mutex::new(saved),
            persisted: Mutex::new(None),
            geometry_dirty: std::sync::atomic::AtomicBool::new(true),
            ready_owner: Mutex::new(None),
            restoring: std::sync::atomic::AtomicBool::new(false),
            quitting: std::sync::atomic::AtomicBool::new(false),
        }
    }
    pub fn release_window_lock(&self, label: &str) {
        let mut holder = self.lock_holder.lock().expect("auth lock state");
        if holder.as_ref().is_some_and(|h| h.window == label) {
            holder.take();
        }
    }
    pub fn generation(&self, label: &str) -> u64 {
        *self
            .generations
            .lock()
            .expect("window generations")
            .get(label)
            .unwrap_or(&0)
    }
    pub fn invalidate_window(&self, label: &str) {
        let mut generations = self.generations.lock().expect("window generations");
        *generations.entry(label.into()).or_default() += 1;
        self.release_window_lock(label);
    }
    pub fn unlock(&self, label: &str, lease: u64) {
        let mut holder = self.lock_holder.lock().expect("auth lock state");
        if holder
            .as_ref()
            .is_some_and(|h| h.window == label && h.lease == lease)
        {
            holder.take();
        }
    }
    pub fn hold_lock(
        &self,
        label: &str,
        generation: u64,
        lease: u64,
        guard: OwnedMutexGuard<()>,
    ) -> Result<(), String> {
        // Keep the generation check and holder installation atomic with unload.
        let generations = self.generations.lock().map_err(|_| "Session unavailable")?;
        if *generations.get(label).unwrap_or(&0) != generation {
            return Err("Window changed during authentication".into());
        }
        *self.lock_holder.lock().map_err(|_| "Session unavailable")? = Some(LockHolder {
            window: label.into(),
            lease,
            _guard: guard,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ORIGIN: &str = "https://access.cognuum.com";
    #[test]
    fn auth_leases_serialize_windows_and_abandoned_documents_cannot_hold_them() {
        let state = WorkspaceState::new(SavedWorkspace::default());
        let generation = state.generation("main");
        let guard = Arc::clone(&state.auth_lock).try_lock_owned().unwrap();
        state.hold_lock("main", generation, 1, guard).unwrap();
        assert!(Arc::clone(&state.auth_lock).try_lock_owned().is_err());
        state.unlock("workspace-1", 1);
        state.unlock("main", 999);
        assert!(Arc::clone(&state.auth_lock).try_lock_owned().is_err());
        state.invalidate_window("main");
        let guard = Arc::clone(&state.auth_lock).try_lock_owned().unwrap();
        assert!(state.hold_lock("main", generation, 2, guard).is_err());
        let guard = Arc::clone(&state.auth_lock).try_lock_owned().unwrap();
        state
            .hold_lock("workspace-1", state.generation("workspace-1"), 3, guard)
            .unwrap();
        state.unlock("workspace-1", 3);
        assert!(Arc::clone(&state.auth_lock).try_lock_owned().is_ok());
    }
    #[test]
    fn saved_routes_strip_credentials_and_reject_external_destinations() {
        assert_eq!(safe_path(&Url::parse(&format!("{ORIGIN}/console/settings?tab=account&access_token=secret&desktop_code=secret#secret")).unwrap(), ORIGIN), Some("/console/settings?tab=account".into()));
        for raw in [
            "https://access.cognuum.com.evil.test/console",
            "https://user@access.cognuum.com/console",
            "https://access.cognuum.com/login?desktop_code=secret",
            "file:///console",
        ] {
            assert!(safe_path(&Url::parse(raw).unwrap(), ORIGIN).is_none());
        }
    }
    #[test]
    fn corrupted_workspaces_are_bounded_deduplicated_and_sanitized() {
        let saved = SavedWorkspace {
            version: 1,
            owner: "member".into(),
            windows: vec![
                SavedWindow {
                    label: "main".into(),
                    path: "/console?token=secret".into(),
                },
                SavedWindow {
                    label: "main".into(),
                    path: "/console".into(),
                },
                SavedWindow {
                    label: "workspace-1".into(),
                    path: "//evil.test/console".into(),
                },
                SavedWindow {
                    label: "workspace-999".into(),
                    path: "/console".into(),
                },
            ],
        }
        .validated(ORIGIN);
        assert_eq!(
            saved.windows,
            vec![SavedWindow {
                label: "main".into(),
                path: "/console".into()
            }]
        );
        assert!(SavedWorkspace {
            version: 2,
            ..saved
        }
        .validated(ORIGIN)
        .windows
        .is_empty());
    }
    #[test]
    fn unchanged_workspaces_are_not_rewritten_and_failed_writes_retry() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "cognuum-workspace-test-{}-{nonce}",
            std::process::id()
        ));
        let file = dir.join("workspace.json");
        let mut persisted = None;
        assert!(persist_workspace(&dir, b"one".to_vec(), &mut persisted).unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"one");
        // An external change is not clobbered by a no-op save...
        fs::write(&file, b"external").unwrap();
        assert!(!persist_workspace(&dir, b"one".to_vec(), &mut persisted).unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"external");
        // ...but any real change is written atomically.
        assert!(persist_workspace(&dir, b"two".to_vec(), &mut persisted).unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"two");
        assert!(!dir.join("workspace.json.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
        // A failed write does not record the bytes, so the next save retries.
        fs::write(&dir, b"not a directory").unwrap();
        assert!(persist_workspace(&dir, b"three".to_vec(), &mut persisted).is_err());
        assert_eq!(persisted.as_deref(), Some(&b"two"[..]));
        fs::remove_file(&dir).unwrap();
        assert!(persist_workspace(&dir, b"three".to_vec(), &mut persisted).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn refresh_changes_the_session_once_and_invalid_writes_preserve_it() {
        let mut memory = AuthMemory::default();
        let key = "sb-cognuum-desktop-auth-token";
        let session = |access: &str, id: &str| {
            serde_json::json!({
                "access_token": access, "refresh_token": "fixture", "user": { "id": id }
            })
            .to_string()
        };
        let fresh = session("new", "member");
        memory
            .write(key.into(), Some(session("old", "member")))
            .unwrap();
        let change = memory
            .write(key.into(), Some(fresh.clone()))
            .unwrap()
            .unwrap();
        assert_eq!((change.revision, change.event), (2, "TOKEN_REFRESHED"));
        assert!(memory
            .write(key.into(), Some(fresh.clone()))
            .unwrap()
            .is_none());
        assert!(memory.write("other".into(), Some(fresh.clone())).is_err());
        for invalid in [
            session("", "other"),
            session("new", ""),
            session("new", &"x".repeat(129)),
            session(&"x".repeat(MAX_SESSION_BYTES), "other"),
        ] {
            assert!(memory.write(key.into(), Some(invalid)).is_err());
        }
        assert_eq!(memory.revision, 2);
        assert_eq!(memory.read(key).unwrap(), Some(fresh));
        assert!(memory.is_owner("member"));
    }

    #[test]
    fn authentication_is_memory_only_and_revisions_do_not_echo_identical_writes() {
        let mut memory = AuthMemory::default();
        let key = "sb-cognuum-desktop-auth-token".to_string();
        let session =
            r#"{"access_token":"access","refresh_token":"refresh","user":{"id":"member"}}"#;
        assert_eq!(
            memory
                .write(key.clone(), Some(session.into()))
                .unwrap()
                .unwrap()
                .event,
            "SIGNED_IN"
        );
        assert!(memory
            .write(key.clone(), Some(session.into()))
            .unwrap()
            .is_none());
        assert_eq!(memory.read(&key).unwrap().as_deref(), Some(session));
        assert_eq!(memory.owner().as_deref(), Some("member"));
        assert!(memory.is_owner("member") && !memory.is_owner("other"));
        let other = r#"{"access_token":"a2","refresh_token":"r2","user":{"id":"other"}}"#;
        assert_eq!(
            memory
                .write(key.clone(), Some(other.into()))
                .unwrap()
                .unwrap()
                .event,
            "SIGNED_IN"
        );
        assert!(memory.is_owner("other") && !memory.is_owner("member"));
        // A rejected write leaves the cached owner untouched.
        assert!(memory.write(key.clone(), Some("{}".into())).is_err());
        assert!(memory.is_owner("other"));
        memory.write(key.clone(), Some(session.into())).unwrap();
        assert_eq!(
            memory.write(key.clone(), None).unwrap().unwrap().event,
            "SIGNED_OUT"
        );
        assert!(memory.read(&key).unwrap().is_none());
        assert_eq!(memory.owner(), None);
        assert!(memory
            .write("arbitrary-file".into(), Some(session.into()))
            .is_err());
        assert!(memory.write(key, Some("{}".into())).is_err());
        assert!(!serde_json::to_string(&SavedWorkspace::default())
            .unwrap()
            .contains("token"));
    }
}
