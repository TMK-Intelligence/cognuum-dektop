//! Device unlock (protocol 1): one touch reopens the member's own signed-in
//! session after the application is quit and started again.
//!
//! WHAT THIS IS. After a full sign-in (password, and the member's two-step code
//! when their account has one) a member may turn on "unlock with Touch ID /
//! Windows Hello" for this installation. From then on the shell keeps a SEALED
//! copy of the live session beside the workspace file. On the next launch the
//! operating system verifies the member and only then releases the key that
//! opens the copy. The session that comes back is the one Supabase Auth issued:
//! nothing here mints, upgrades or edits a token, and the platform's existing
//! assurance checks run on it exactly as they do after a password sign-in.
//!
//! WHAT IS STORED, AND WHERE.
//!   * `unlock.json` in the application config directory holds the enrolment
//!     (account id, method, the vault PUBLIC key, non-secret custody data) and,
//!     while a session is live, a sealed box containing that session. Sealing
//!     needs only the public key, so a rotated refresh token is re-sealed on
//!     every token refresh without asking the member for anything.
//!   * The vault SECRET key is never written here in the clear and is never
//!     cached in memory. Each platform's `Custody` keeps it where only an
//!     operating-system verification of the member releases it.
//!
//! WHAT ENDS IT. Signing out drops the sealed copy (the enrolment stays, so the
//! next full sign-in by the same account arms it again). Another account
//! signing in removes the enrolment. `MAX_AGE_SECS` after the last full sign-in
//! the copy is refused and removed. A server-side revocation needs no local
//! rule: the restored refresh token is simply rejected.
//!
//! This file has no Tauri or platform dependency so every rule in it is
//! exercised by the tests at the bottom on any host.

use crate::session::session_owner;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use crypto_box::aead::OsRng;
use crypto_box::{PublicKey, SecretKey, KEY_SIZE};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use zeroize::Zeroizing;

/// A full sign-in is required again this long after the last one.
pub const MAX_AGE_SECS: u64 = 30 * 24 * 60 * 60;
/// A clock set back further than this makes a sealed copy unusable.
const CLOCK_SKEW_SECS: u64 = 24 * 60 * 60;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const FILE_NAME: &str = "unlock.json";
const VERSION: u8 = 1;

pub type Secret = Zeroizing<[u8; KEY_SIZE]>;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Method {
    TouchId,
    WindowsHello,
}

/// Why a build or a machine cannot offer device unlock right now.
// Each platform reports its own subset of these.
#[allow(dead_code)]
#[derive(Clone, Copy, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Unavailable {
    /// This build lacks what the platform requires (for example the signed
    /// keychain entitlement on macOS). A different build may have it.
    Build,
    /// The computer has no biometric or Hello sign-in set up.
    NoBiometrics,
    /// Anything else, including an operating system that cannot do this.
    Unsupported,
}

pub type Availability = Result<Method, Unavailable>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CustodyError {
    /// The member dismissed the prompt or failed verification.
    Cancelled,
    /// The platform could not run a verification at all.
    Unavailable,
    /// The operating system no longer holds a usable key for this enrolment
    /// (fingerprints changed, credential removed). The enrolment is dead.
    Invalidated,
    Failed,
}

/// Where the vault secret key lives. Implementations must ensure `release`
/// returns the secret ONLY after the operating system has verified the member
/// for this call, and must never cache it.
pub trait Custody: Send + Sync {
    /// Never prompts.
    fn availability(&self) -> Availability;
    /// Stores `secret` for `owner`, prompting the member, and returns the
    /// non-secret data `release` needs later.
    fn protect(&self, owner: &str, secret: &Secret) -> Result<serde_json::Value, CustodyError>;
    /// Asks the operating system to verify the member, then returns the secret.
    fn release(&self, owner: &str, custody: &serde_json::Value) -> Result<Secret, CustodyError>;
    /// Removes what `protect` created. Never prompts; best effort.
    fn destroy(&self, owner: &str, custody: &serde_json::Value);
}

/// A platform that can verify no one. Used when the vault has nowhere to keep
/// its file, so that nothing is offered and nothing is written.
pub struct NoCustody;

impl Custody for NoCustody {
    fn availability(&self) -> Availability {
        Err(Unavailable::Unsupported)
    }
    fn protect(&self, _: &str, _: &Secret) -> Result<serde_json::Value, CustodyError> {
        Err(CustodyError::Unavailable)
    }
    fn release(&self, _: &str, _: &serde_json::Value) -> Result<Secret, CustodyError> {
        Err(CustodyError::Unavailable)
    }
    fn destroy(&self, _: &str, _: &serde_json::Value) {}
}

/// The stable error vocabulary the hosted application matches on. Messages
/// carry no detail: the page decides the copy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnlockError {
    Unavailable,
    NotEnabled,
    NotReady,
    Expired,
    Cancelled,
    Busy,
    SignInRequired,
    Failed,
}

impl UnlockError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "unlock_unavailable",
            Self::NotEnabled => "unlock_not_enabled",
            Self::NotReady => "unlock_not_ready",
            Self::Expired => "unlock_expired",
            Self::Cancelled => "unlock_cancelled",
            Self::Busy => "unlock_busy",
            Self::SignInRequired => "unlock_sign_in_required",
            Self::Failed => "unlock_failed",
        }
    }
}

impl From<UnlockError> for String {
    fn from(error: UnlockError) -> Self {
        error.code().into()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Sealed {
    /// When the member last completed a full sign-in for this session.
    pub full_auth_at: u64,
    /// Sealed box (base64) of an `Envelope`.
    pub data: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Enrolment {
    pub version: u8,
    pub owner: String,
    pub method: Method,
    pub public_key: String,
    #[serde(default)]
    pub custody: serde_json::Value,
    pub enabled_at: u64,
    #[serde(default)]
    pub sealed: Option<Sealed>,
}

/// The sealed plaintext. Its copies of `owner` and `full_auth_at` are the ones
/// that count: the values beside the box are only a hint for deciding whether
/// a prompt is worth showing, and a mismatch after opening refuses the box.
#[derive(Serialize, Deserialize)]
struct Envelope {
    v: u8,
    owner: String,
    full_auth_at: u64,
    session: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Readiness {
    Empty,
    Expired,
    Ready,
}

#[derive(Clone, Serialize, PartialEq, Debug)]
pub struct Status {
    pub available: bool,
    pub method: Option<Method>,
    pub reason: Option<Unavailable>,
    /// An enrolment exists on this installation.
    pub enabled: bool,
    /// A sealed session is present and within its age limit.
    pub ready: bool,
}

fn decode_key(encoded: &str) -> Option<[u8; KEY_SIZE]> {
    B64.decode(encoded).ok()?.try_into().ok()
}

impl Enrolment {
    fn valid(&self) -> bool {
        self.version == VERSION
            && !self.owner.is_empty()
            && self.owner.len() <= 128
            && decode_key(&self.public_key).is_some()
            && self
                .sealed
                .as_ref()
                .is_none_or(|sealed| !sealed.data.is_empty())
    }

    pub fn readiness(&self, now: u64) -> Readiness {
        match &self.sealed {
            None => Readiness::Empty,
            Some(sealed) if expired(sealed.full_auth_at, now) => Readiness::Expired,
            Some(_) => Readiness::Ready,
        }
    }
}

fn expired(full_auth_at: u64, now: u64) -> bool {
    now.saturating_sub(full_auth_at) > MAX_AGE_SECS
        || full_auth_at > now.saturating_add(CLOCK_SKEW_SECS)
}

/// Creates the vault key pair and hands the secret half to the platform.
pub fn enrol(custody: &dyn Custody, owner: &str, now: u64) -> Result<Enrolment, UnlockError> {
    let method = custody
        .availability()
        .map_err(|_| UnlockError::Unavailable)?;
    if owner.is_empty() || owner.len() > 128 {
        return Err(UnlockError::Failed);
    }
    let secret_key = SecretKey::generate(&mut OsRng);
    let public_key = B64.encode(secret_key.public_key().as_bytes());
    let secret: Secret = Zeroizing::new(secret_key.to_bytes());
    let data = custody.protect(owner, &secret).map_err(custody_error)?;
    Ok(Enrolment {
        version: VERSION,
        owner: owner.into(),
        method,
        public_key,
        custody: data,
        enabled_at: now,
        sealed: None,
    })
}

/// Seals `session` to the enrolment's public key. Never prompts.
pub fn seal(
    enrolment: &mut Enrolment,
    session: &str,
    full_auth_at: u64,
) -> Result<(), UnlockError> {
    if session_owner(session).ok().as_deref() != Some(enrolment.owner.as_str()) {
        return Err(UnlockError::Failed);
    }
    let public_key =
        PublicKey::from_bytes(decode_key(&enrolment.public_key).ok_or(UnlockError::Failed)?);
    let envelope = Zeroizing::new(
        serde_json::to_vec(&Envelope {
            v: VERSION,
            owner: enrolment.owner.clone(),
            full_auth_at,
            session: session.into(),
        })
        .map_err(|_| UnlockError::Failed)?,
    );
    let sealed = public_key
        .seal(&mut OsRng, &envelope)
        .map_err(|_| UnlockError::Failed)?;
    enrolment.sealed = Some(Sealed {
        full_auth_at,
        data: B64.encode(sealed),
    });
    Ok(())
}

fn custody_error(error: CustodyError) -> UnlockError {
    match error {
        CustodyError::Cancelled => UnlockError::Cancelled,
        CustodyError::Unavailable => UnlockError::Unavailable,
        CustodyError::Invalidated => UnlockError::NotEnabled,
        CustodyError::Failed => UnlockError::Failed,
    }
}

/// Has the platform verify the member, then opens the sealed session.
pub fn open(
    custody: &dyn Custody,
    enrolment: &Enrolment,
    now: u64,
) -> Result<Zeroizing<String>, UnlockError> {
    let sealed = match (enrolment.readiness(now), &enrolment.sealed) {
        (Readiness::Ready, Some(sealed)) => sealed,
        (Readiness::Expired, _) => return Err(UnlockError::Expired),
        _ => return Err(UnlockError::NotReady),
    };
    let secret = custody
        .release(&enrolment.owner, &enrolment.custody)
        .map_err(custody_error)?;
    let secret_key = SecretKey::from_bytes(*secret);
    // A key from some other enrolment must never open this one.
    if B64.encode(secret_key.public_key().as_bytes()) != enrolment.public_key {
        return Err(UnlockError::NotEnabled);
    }
    let data = B64.decode(&sealed.data).map_err(|_| UnlockError::Failed)?;
    let plain = Zeroizing::new(secret_key.unseal(&data).map_err(|_| UnlockError::Failed)?);
    let envelope: Envelope = serde_json::from_slice(&plain).map_err(|_| UnlockError::Failed)?;
    let session = Zeroizing::new(envelope.session);
    if envelope.v != VERSION
        || envelope.owner != enrolment.owner
        || envelope.full_auth_at != sealed.full_auth_at
        || session_owner(&session).ok().as_deref() != Some(enrolment.owner.as_str())
    {
        return Err(UnlockError::Failed);
    }
    if expired(envelope.full_auth_at, now) {
        return Err(UnlockError::Expired);
    }
    Ok(session)
}

pub fn load(dir: &Path) -> Option<Enrolment> {
    let path = dir.join(FILE_NAME);
    if fs::metadata(&path).ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    serde_json::from_slice::<Enrolment>(&fs::read(path).ok()?)
        .ok()
        .filter(Enrolment::valid)
}

fn store(dir: &Path, enrolment: &Enrolment) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!("{FILE_NAME}.tmp"));
    fs::write(&temp, serde_json::to_vec(enrolment)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(temp, dir.join(FILE_NAME))
}

fn remove(dir: &Path) {
    let _ = fs::remove_file(dir.join(FILE_NAME));
    let _ = fs::remove_file(dir.join(format!("{FILE_NAME}.tmp")));
}

struct Inner {
    enrolment: Option<Enrolment>,
    /// When the session now in memory last passed a full sign-in.
    full_auth_at: Option<u64>,
}

/// The single owner of the enrolment file. Prompts never run under its lock.
pub struct UnlockState {
    dir: PathBuf,
    inner: Mutex<Inner>,
    prompting: AtomicBool,
}

struct Prompt<'a>(&'a AtomicBool);
impl Drop for Prompt<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl UnlockState {
    pub fn new(dir: PathBuf) -> Self {
        let enrolment = load(&dir);
        Self {
            dir,
            inner: Mutex::new(Inner {
                enrolment,
                full_auth_at: None,
            }),
            prompting: AtomicBool::new(false),
        }
    }

    fn prompt(&self) -> Result<Prompt<'_>, UnlockError> {
        self.prompting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Prompt(&self.prompting))
            .map_err(|_| UnlockError::Busy)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding this lock leaves plain data behind, never a
        // half-written file (writes go through a rename).
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Persists the enrolment, or forgets it when the disk refuses: a sealed
    /// copy that is not on disk must not be reported as ready.
    fn persist(&self, inner: &mut Inner) -> Result<(), UnlockError> {
        match &inner.enrolment {
            Some(enrolment) => store(&self.dir, enrolment).map_err(|_| UnlockError::Failed),
            None => {
                remove(&self.dir);
                Ok(())
            }
        }
    }

    pub fn status(&self, custody: &dyn Custody, now: u64) -> Status {
        let availability = custody.availability();
        let inner = self.lock();
        let enrolment = inner.enrolment.as_ref();
        Status {
            available: availability.is_ok(),
            method: availability.ok(),
            reason: availability.err(),
            enabled: enrolment.is_some(),
            ready: availability.is_ok()
                && enrolment.is_some_and(|e| e.readiness(now) == Readiness::Ready),
        }
    }

    /// Turns device unlock on for the account whose finished session is in
    /// memory. Prompts the member through the platform.
    ///
    /// `current_session` is read twice: before the prompt, to refuse early,
    /// and after it under this module's lock, so the copy that is sealed is
    /// the session that is live when the prompt returns. A token refresh in
    /// another window while the member is looking at the prompt must not
    /// leave an already-rotated refresh token in the vault.
    pub fn enable(
        &self,
        custody: &dyn Custody,
        current_session: &dyn Fn() -> Option<String>,
        now: u64,
    ) -> Result<(), UnlockError> {
        let _prompt = self.prompt()?;
        let owner = current_session()
            .and_then(|raw| session_owner(&raw).ok())
            .ok_or(UnlockError::SignInRequired)?;
        custody
            .availability()
            .map_err(|_| UnlockError::Unavailable)?;
        // One enrolment per installation: replace, never stack.
        let previous = self.lock().enrolment.take();
        if let Some(previous) = previous {
            custody.destroy(&previous.owner, &previous.custody);
        }
        remove(&self.dir);
        let mut enrolment = enrol(custody, &owner, now)?;
        let mut inner = self.lock();
        let sealed = current_session()
            .filter(|raw| session_owner(raw).ok().as_deref() == Some(owner.as_str()))
            .ok_or(UnlockError::SignInRequired)
            .and_then(|session| {
                let full_auth_at = *inner.full_auth_at.get_or_insert(now);
                seal(&mut enrolment, &session, full_auth_at)
            })
            .and_then(|()| store(&self.dir, &enrolment).map_err(|_| UnlockError::Failed));
        match sealed {
            Ok(()) => {
                inner.enrolment = Some(enrolment);
                Ok(())
            }
            Err(error) => {
                custody.destroy(&enrolment.owner, &enrolment.custody);
                remove(&self.dir);
                Err(error)
            }
        }
    }

    pub fn disable(&self, custody: &dyn Custody) {
        let mut inner = self.lock();
        if let Some(enrolment) = inner.enrolment.take() {
            custody.destroy(&enrolment.owner, &enrolment.custody);
        }
        remove(&self.dir);
    }

    /// Verifies the member through the platform and returns the sealed
    /// session with the time of its last full sign-in. That time becomes the
    /// age of the session in memory, so the refreshes that follow re-seal it
    /// without extending the limit.
    pub fn unlock(
        &self,
        custody: &dyn Custody,
        now: u64,
    ) -> Result<(Zeroizing<String>, u64), UnlockError> {
        let _prompt = self.prompt()?;
        custody
            .availability()
            .map_err(|_| UnlockError::Unavailable)?;
        let enrolment = self
            .lock()
            .enrolment
            .clone()
            .ok_or(UnlockError::NotEnabled)?;
        let outcome = open(custody, &enrolment, now);
        let mut inner = self.lock();
        // Only act on the enrolment this call examined.
        if inner.enrolment.as_ref() != Some(&enrolment) {
            return Err(UnlockError::Busy);
        }
        match outcome {
            Ok(session) => {
                let full_auth_at = enrolment
                    .sealed
                    .as_ref()
                    .map_or(now, |sealed| sealed.full_auth_at);
                inner.full_auth_at = Some(full_auth_at);
                Ok((session, full_auth_at))
            }
            Err(UnlockError::NotEnabled) => {
                custody.destroy(&enrolment.owner, &enrolment.custody);
                inner.enrolment = None;
                remove(&self.dir);
                Err(UnlockError::NotEnabled)
            }
            Err(error @ (UnlockError::Expired | UnlockError::Failed)) => {
                // A copy that cannot be used is not kept. The enrolment stays:
                // the next full sign-in by this account arms it again.
                if let Some(current) = inner.enrolment.as_mut() {
                    current.sealed = None;
                }
                let _ = self.persist(&mut inner);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// Follows the in-memory session: `session` is what memory holds now, and
    /// `signed_in` says the account just changed from none or from another.
    /// Never prompts and never calls the platform, so it is safe on the event
    /// loop. Returns an enrolment that has just ended because another account
    /// took over; the caller destroys its key off the event loop.
    #[must_use]
    pub fn session_changed(
        &self,
        session: Option<&str>,
        signed_in: bool,
        now: u64,
    ) -> Option<Enrolment> {
        let mut inner = self.lock();
        let live = session.and_then(|raw| Some((raw, session_owner(raw).ok()?)));
        let Some((session, owner)) = live else {
            // Signed out. The copy goes; the enrolment waits for the next
            // full sign-in by the same account.
            inner.full_auth_at = None;
            if inner
                .enrolment
                .as_mut()
                .is_some_and(|enrolment| enrolment.sealed.take().is_some())
                && self.persist(&mut inner).is_err()
            {
                remove(&self.dir);
                return inner.enrolment.take();
            }
            return None;
        };
        if signed_in {
            // A session that appears through the page is a sign-in the member
            // just completed. One that `unlock` put back never arrives here as
            // a sign-in: the shell installs it itself.
            inner.full_auth_at = Some(now);
        }
        let full_auth_at = *inner.full_auth_at.get_or_insert(now);
        match inner.enrolment.as_mut() {
            Some(enrolment) if enrolment.owner == owner => {
                if seal(enrolment, session, full_auth_at).is_err() {
                    enrolment.sealed = None;
                }
                if self.persist(&mut inner).is_err() {
                    // Not on disk means not ready. Say so.
                    if let Some(enrolment) = inner.enrolment.as_mut() {
                        enrolment.sealed = None;
                    }
                }
                None
            }
            Some(_) => {
                // Another account now owns this installation.
                remove(&self.dir);
                inner.enrolment.take()
            }
            None => None,
        }
    }
}

/// Windows keeps the vault secret encrypted under a key derived from a
/// Windows Hello signature. The derivation and the wrap are pure so they are
/// tested on every host; only the signature itself needs the platform.
#[cfg(any(windows, test))]
pub mod wrap {
    use super::{Secret, B64, KEY_SIZE};
    use base64::Engine as _;
    use crypto_box::aead::rand_core::RngCore;
    use crypto_box::aead::{Aead, KeyInit, OsRng};
    use crypto_secretbox::XSalsa20Poly1305;
    use hkdf::Hkdf;
    use serde::{Deserialize, Serialize};
    use sha2::Sha256;
    use zeroize::Zeroizing;

    const INFO: &[u8] = b"cognuum-desktop-unlock/v1/kek";
    pub const CHALLENGE_BYTES: usize = 32;

    #[derive(Serialize, Deserialize)]
    pub struct Wrapped {
        pub challenge: String,
        salt: String,
        nonce: String,
        wrapped: String,
    }

    pub fn challenge() -> [u8; CHALLENGE_BYTES] {
        let mut bytes = [0u8; CHALLENGE_BYTES];
        OsRng.fill_bytes(&mut bytes);
        bytes
    }

    fn kek(salt: &[u8], signature: &[u8], owner: &str) -> Option<Zeroizing<[u8; 32]>> {
        // A signature shorter than a 2048-bit RSA output is not one this
        // scheme was designed around; refuse rather than derive a weak key.
        if signature.len() < 64 {
            return None;
        }
        let mut key = Zeroizing::new([0u8; 32]);
        let info = [INFO, b"/", owner.as_bytes()].concat();
        Hkdf::<Sha256>::new(Some(salt), signature)
            .expand(&info, key.as_mut_slice())
            .ok()?;
        Some(key)
    }

    pub fn wrap(
        secret: &Secret,
        challenge: &[u8; CHALLENGE_BYTES],
        signature: &[u8],
        owner: &str,
    ) -> Option<Wrapped> {
        let mut salt = [0u8; 32];
        OsRng.fill_bytes(&mut salt);
        let mut nonce = [0u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let key = kek(&salt, signature, owner)?;
        let cipher = XSalsa20Poly1305::new_from_slice(key.as_slice()).ok()?;
        let wrapped = cipher.encrypt((&nonce).into(), secret.as_slice()).ok()?;
        Some(Wrapped {
            challenge: B64.encode(challenge),
            salt: B64.encode(salt),
            nonce: B64.encode(nonce),
            wrapped: B64.encode(wrapped),
        })
    }

    pub fn challenge_of(wrapped: &Wrapped) -> Option<[u8; CHALLENGE_BYTES]> {
        B64.decode(&wrapped.challenge).ok()?.try_into().ok()
    }

    pub fn unwrap(wrapped: &Wrapped, signature: &[u8], owner: &str) -> Option<Secret> {
        let salt = B64.decode(&wrapped.salt).ok()?;
        let nonce: [u8; 24] = B64.decode(&wrapped.nonce).ok()?.try_into().ok()?;
        let key = kek(&salt, signature, owner)?;
        let cipher = XSalsa20Poly1305::new_from_slice(key.as_slice()).ok()?;
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    (&nonce).into(),
                    B64.decode(&wrapped.wrapped).ok()?.as_slice(),
                )
                .ok()?,
        );
        let bytes: [u8; KEY_SIZE] = plain.as_slice().try_into().ok()?;
        Some(Zeroizing::new(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const NOW: u64 = 1_800_000_000;

    fn session(owner: &str, refresh: &str) -> String {
        format!(
            r#"{{"access_token":"access","refresh_token":"{refresh}","user":{{"id":"{owner}"}}}}"#
        )
    }

    /// Stands in for the platform: it "verifies the member" by consulting
    /// `answer`, and counts every prompt so a test can prove none happened.
    struct FakeCustody {
        availability: Mutex<Availability>,
        stored: Mutex<Option<(String, Secret)>>,
        answer: Mutex<Result<(), CustodyError>>,
        prompts: AtomicUsize,
        destroyed: AtomicUsize,
    }

    impl FakeCustody {
        fn new() -> Self {
            Self {
                availability: Mutex::new(Ok(Method::TouchId)),
                stored: Mutex::new(None),
                answer: Mutex::new(Ok(())),
                prompts: AtomicUsize::new(0),
                destroyed: AtomicUsize::new(0),
            }
        }
        fn answer(&self, answer: Result<(), CustodyError>) {
            *self.answer.lock().unwrap() = answer;
        }
        fn prompts(&self) -> usize {
            self.prompts.load(Ordering::SeqCst)
        }
    }

    impl Custody for FakeCustody {
        fn availability(&self) -> Availability {
            *self.availability.lock().unwrap()
        }
        fn protect(&self, owner: &str, secret: &Secret) -> Result<serde_json::Value, CustodyError> {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            (*self.answer.lock().unwrap())?;
            *self.stored.lock().unwrap() = Some((owner.into(), secret.clone()));
            Ok(serde_json::json!({ "fake": true }))
        }
        fn release(&self, owner: &str, _: &serde_json::Value) -> Result<Secret, CustodyError> {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            (*self.answer.lock().unwrap())?;
            match &*self.stored.lock().unwrap() {
                Some((stored_owner, secret)) if stored_owner == owner => Ok(secret.clone()),
                _ => Err(CustodyError::Invalidated),
            }
        }
        fn destroy(&self, _: &str, _: &serde_json::Value) {
            self.destroyed.fetch_add(1, Ordering::SeqCst);
            *self.stored.lock().unwrap() = None;
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cognuum-unlock-{name}-{}-{}",
            std::process::id(),
            OsRngCounter::next()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    struct OsRngCounter;
    impl OsRngCounter {
        fn next() -> usize {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            NEXT.fetch_add(1, Ordering::SeqCst)
        }
    }

    fn enabled(custody: &FakeCustody, dir: &Path, owner: &str) -> UnlockState {
        let state = UnlockState::new(dir.to_path_buf());
        let live = session(owner, "refresh-1");
        assert!(state.session_changed(Some(&live), true, NOW).is_none());
        state.enable(custody, &|| Some(live.clone()), NOW).unwrap();
        state
    }

    #[test]
    fn one_verified_touch_returns_exactly_the_session_that_was_sealed() {
        let custody = FakeCustody::new();
        let dir = temp_dir("roundtrip");
        let state = enabled(&custody, &dir, "member-1");
        let status = state.status(&custody, NOW);
        assert!(status.available && status.enabled && status.ready);
        assert_eq!(status.method, Some(Method::TouchId));

        // A fresh process: nothing but the file and the platform's key.
        let relaunched = UnlockState::new(dir.clone());
        let before = custody.prompts();
        let (restored, full_auth_at) = relaunched.unlock(&custody, NOW + 60).unwrap();
        assert_eq!(*restored, session("member-1", "refresh-1"));
        assert_eq!(full_auth_at, NOW);
        assert_eq!(custody.prompts(), before + 1);
    }

    #[test]
    fn the_file_never_contains_the_session_or_the_secret_key() {
        let custody = FakeCustody::new();
        let dir = temp_dir("at-rest");
        let _state = enabled(&custody, &dir, "member-1");
        let on_disk = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert!(!on_disk.contains("refresh-1"));
        assert!(!on_disk.contains("access"));
        let secret = custody.stored.lock().unwrap().clone().unwrap().1;
        assert!(!on_disk.contains(&B64.encode(secret.as_slice())));
        // Red proof for the assertion above: the same search does find a
        // value that IS stored in the clear.
        assert!(on_disk.contains("member-1"));
    }

    #[test]
    fn a_refused_or_cancelled_verification_releases_nothing_and_keeps_the_copy() {
        let custody = FakeCustody::new();
        let dir = temp_dir("cancel");
        let state = enabled(&custody, &dir, "member-1");
        custody.answer(Err(CustodyError::Cancelled));
        assert_eq!(
            state.unlock(&custody, NOW).unwrap_err(),
            UnlockError::Cancelled
        );
        assert!(state.status(&custody, NOW).ready);
        custody.answer(Ok(()));
        assert!(state.unlock(&custody, NOW).is_ok());
    }

    #[test]
    fn rotation_reseals_without_a_prompt_and_keeps_the_full_sign_in_time() {
        let custody = FakeCustody::new();
        let dir = temp_dir("rotation");
        let state = enabled(&custody, &dir, "member-1");
        let before = custody.prompts();
        let rotated = session("member-1", "refresh-2");
        assert!(state
            .session_changed(Some(&rotated), false, NOW + 3600)
            .is_none());
        assert_eq!(custody.prompts(), before, "sealing must never prompt");
        let (restored, full_auth_at) = UnlockState::new(dir).unlock(&custody, NOW + 7200).unwrap();
        assert_eq!(*restored, rotated);
        assert_eq!(
            full_auth_at, NOW,
            "a refresh is not a full sign-in and must not extend the limit"
        );
    }

    #[test]
    fn the_copy_expires_thirty_days_after_the_last_full_sign_in_however_often_it_refreshed() {
        let custody = FakeCustody::new();
        let dir = temp_dir("expiry");
        let state = enabled(&custody, &dir, "member-1");
        let late = NOW + MAX_AGE_SECS - 10;
        assert!(state
            .session_changed(Some(&session("member-1", "refresh-9")), false, late)
            .is_none());
        assert!(state.status(&custody, NOW + MAX_AGE_SECS).ready);
        let after = NOW + MAX_AGE_SECS + 1;
        assert!(!state.status(&custody, after).ready);
        let before = custody.prompts();
        assert_eq!(
            state.unlock(&custody, after).unwrap_err(),
            UnlockError::Expired
        );
        assert_eq!(
            custody.prompts(),
            before,
            "an expired copy asks for nothing"
        );
        // The dead copy is gone from disk; the enrolment survives for the next
        // full sign-in.
        let reloaded = load(&dir).unwrap();
        assert!(reloaded.sealed.is_none());
        assert!(state.status(&custody, after).enabled);
    }

    #[test]
    fn a_clock_set_far_back_does_not_revive_a_copy() {
        let custody = FakeCustody::new();
        let dir = temp_dir("clock");
        let state = enabled(&custody, &dir, "member-1");
        assert!(state.status(&custody, NOW - CLOCK_SKEW_SECS).ready);
        assert!(!state.status(&custody, NOW - CLOCK_SKEW_SECS - 1).ready);
        assert_eq!(
            state
                .unlock(&custody, NOW - CLOCK_SKEW_SECS - 1)
                .unwrap_err(),
            UnlockError::Expired
        );
    }

    #[test]
    fn the_age_inside_the_box_wins_over_the_number_beside_it() {
        let custody = FakeCustody::new();
        let dir = temp_dir("tamper-age");
        let _state = enabled(&custody, &dir, "member-1");
        // Someone edits the file to make an old copy look fresh.
        let mut tampered = load(&dir).unwrap();
        let later = NOW + MAX_AGE_SECS + 5;
        tampered.sealed.as_mut().unwrap().full_auth_at = later;
        store(&dir, &tampered).unwrap();
        let state = UnlockState::new(dir.clone());
        assert_eq!(
            state.unlock(&custody, later).unwrap_err(),
            UnlockError::Failed
        );
        assert!(load(&dir).unwrap().sealed.is_none());
    }

    #[test]
    fn a_box_sealed_for_another_account_or_key_is_refused() {
        let custody = FakeCustody::new();
        let dir = temp_dir("tamper-owner");
        let _state = enabled(&custody, &dir, "member-1");
        let original = load(&dir).unwrap();

        // The public key is in the file, so anyone who can write the file can
        // seal a box. One that carries a different account must not open.
        let mut planted = original.clone();
        planted.owner = "intruder".into();
        seal(&mut planted, &session("intruder", "theirs"), NOW).unwrap();
        let mut forged = original.clone();
        forged.sealed = planted.sealed;
        store(&dir, &forged).unwrap();
        assert_eq!(
            UnlockState::new(dir.clone())
                .unlock(&custody, NOW)
                .unwrap_err(),
            UnlockError::Failed
        );

        // A swapped public key no longer matches the key the platform holds.
        let mut swapped = original;
        swapped.public_key = B64.encode(SecretKey::generate(&mut OsRng).public_key().as_bytes());
        store(&dir, &swapped).unwrap();
        assert_eq!(
            UnlockState::new(dir.clone())
                .unlock(&custody, NOW)
                .unwrap_err(),
            UnlockError::NotEnabled
        );
        assert!(load(&dir).is_none(), "a dead enrolment is removed");
    }

    /// What anyone who can write the file can do: seal an envelope of their
    /// choosing to the public key stored beside it.
    fn forge(enrolment: &Enrolment, labelled: &str, session: &str) -> Sealed {
        let public_key = PublicKey::from_bytes(decode_key(&enrolment.public_key).unwrap());
        let envelope = serde_json::to_vec(&Envelope {
            v: VERSION,
            owner: labelled.into(),
            full_auth_at: NOW,
            session: session.into(),
        })
        .unwrap();
        Sealed {
            full_auth_at: NOW,
            data: B64.encode(public_key.seal(&mut OsRng, &envelope).unwrap()),
        }
    }

    #[test]
    fn a_box_is_refused_when_its_label_or_its_session_names_another_account() {
        let custody = FakeCustody::new();
        let dir = temp_dir("tamper-label");
        let _state = enabled(&custody, &dir, "member-1");
        let original = load(&dir).unwrap();
        // The two checks are independent: each forgery passes one of them.
        for (labelled, inside) in [("intruder", "member-1"), ("member-1", "intruder")] {
            let mut forged = original.clone();
            forged.sealed = Some(forge(&original, labelled, &session(inside, "theirs")));
            store(&dir, &forged).unwrap();
            assert_eq!(
                UnlockState::new(dir.clone())
                    .unlock(&custody, NOW)
                    .unwrap_err(),
                UnlockError::Failed,
                "labelled {labelled}, holding a session of {inside}"
            );
            assert!(
                load(&dir).unwrap().sealed.is_none(),
                "a refused box is not kept"
            );
        }
        // Red proof for the helper: the same forgery opens when both halves
        // name the enrolled account, so the refusals above are about the
        // account and not about how the box was made. (Making this one needs
        // that account's own session, which is the thing being protected.)
        let mut same_account = original.clone();
        same_account.sealed = Some(forge(&original, "member-1", &session("member-1", "mine")));
        store(&dir, &same_account).unwrap();
        assert!(UnlockState::new(dir).unlock(&custody, NOW).is_ok());
    }

    #[test]
    fn a_restored_session_keeps_the_age_of_its_last_full_sign_in() {
        let custody = FakeCustody::new();
        let dir = temp_dir("restored-age");
        let _state = enabled(&custody, &dir, "member-1");
        // Quit, reopen ten days later, one touch.
        let ten_days = NOW + 10 * 24 * 60 * 60;
        let relaunched = UnlockState::new(dir.clone());
        assert!(relaunched.unlock(&custody, ten_days).is_ok());
        // The SDK refreshes the restored session straight away. A touch is not
        // a full sign-in: the copy it leaves is as old as the one it opened.
        let rotated = session("member-1", "refresh-2");
        assert!(relaunched
            .session_changed(Some(&rotated), false, ten_days + 5)
            .is_none());
        assert_eq!(load(&dir).unwrap().sealed.unwrap().full_auth_at, NOW);
        // So opening the application every day cannot carry it past the limit.
        assert_eq!(
            UnlockState::new(dir)
                .unlock(&custody, NOW + MAX_AGE_SECS + 1)
                .unwrap_err(),
            UnlockError::Expired
        );
    }

    #[test]
    fn an_account_that_takes_over_without_a_sign_out_starts_its_own_limit() {
        let custody = FakeCustody::new();
        let dir = temp_dir("takeover-age");
        let state = UnlockState::new(dir.clone());
        assert!(state
            .session_changed(Some(&session("member-1", "first")), true, NOW)
            .is_none());
        // The page replaces one account's session with another's directly.
        let second = session("member-2", "second");
        assert!(state
            .session_changed(Some(&second), true, NOW + 1000)
            .is_none());
        state
            .enable(&custody, &|| Some(second.clone()), NOW + 2000)
            .unwrap();
        assert_eq!(
            load(&dir).unwrap().sealed.unwrap().full_auth_at,
            NOW + 1000,
            "the limit runs from the second account's own sign-in"
        );
    }

    #[test]
    fn signing_out_drops_the_copy_and_the_same_account_rearms_without_a_prompt() {
        let custody = FakeCustody::new();
        let dir = temp_dir("sign-out");
        let state = enabled(&custody, &dir, "member-1");
        assert!(state.session_changed(None, false, NOW + 10).is_none());
        let status = state.status(&custody, NOW + 10);
        assert!(status.enabled && !status.ready);
        assert!(load(&dir).unwrap().sealed.is_none());
        assert_eq!(
            state.unlock(&custody, NOW + 10).unwrap_err(),
            UnlockError::NotReady
        );

        let before = custody.prompts();
        let again = session("member-1", "refresh-after-password");
        assert!(state
            .session_changed(Some(&again), true, NOW + 500)
            .is_none());
        assert_eq!(custody.prompts(), before);
        let (restored, full_auth_at) = UnlockState::new(dir).unlock(&custody, NOW + 600).unwrap();
        assert_eq!(*restored, again);
        assert_eq!(
            full_auth_at,
            NOW + 500,
            "a new full sign-in restarts the limit"
        );
    }

    #[test]
    fn another_account_signing_in_removes_the_enrolment_and_its_key() {
        let custody = FakeCustody::new();
        let dir = temp_dir("other-account");
        let state = enabled(&custody, &dir, "member-1");
        assert!(state.session_changed(None, false, NOW).is_none());
        // The ended enrolment is handed back so its key can be destroyed away
        // from the event loop; it is already gone from memory and from disk.
        let ended = state
            .session_changed(Some(&session("member-2", "other")), true, NOW)
            .expect("the first account's enrolment ends");
        assert_eq!(ended.owner, "member-1");
        assert!(!state.status(&custody, NOW).enabled);
        assert!(load(&dir).is_none());
        assert!(state
            .session_changed(Some(&session("member-2", "other-2")), false, NOW)
            .is_none());
        assert!(
            load(&dir).is_none(),
            "nothing is ever sealed without an enrolment"
        );
        custody.destroy(&ended.owner, &ended.custody);
        assert_eq!(custody.destroyed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn enabling_needs_a_finished_session_and_an_available_platform() {
        let custody = FakeCustody::new();
        let dir = temp_dir("enable");
        let state = UnlockState::new(dir.clone());
        assert_eq!(
            state.enable(&custody, &|| None, NOW).unwrap_err(),
            UnlockError::SignInRequired
        );
        assert_eq!(
            state
                .enable(&custody, &|| Some("{}".into()), NOW)
                .unwrap_err(),
            UnlockError::SignInRequired
        );
        *custody.availability.lock().unwrap() = Err(Unavailable::Build);
        let live = session("member-1", "refresh-1");
        assert_eq!(
            state
                .enable(&custody, &|| Some(live.clone()), NOW)
                .unwrap_err(),
            UnlockError::Unavailable
        );
        let status = state.status(&custody, NOW);
        assert!(!status.available && !status.enabled && !status.ready);
        assert_eq!(status.reason, Some(Unavailable::Build));
        *custody.availability.lock().unwrap() = Ok(Method::TouchId);
        custody.answer(Err(CustodyError::Cancelled));
        assert_eq!(
            state
                .enable(&custody, &|| Some(live.clone()), NOW)
                .unwrap_err(),
            UnlockError::Cancelled
        );
        assert!(load(&dir).is_none(), "a declined prompt enrols nothing");
    }

    #[test]
    fn an_unavailable_platform_is_never_reported_ready_and_is_never_prompted() {
        let custody = FakeCustody::new();
        let dir = temp_dir("unavailable");
        let state = enabled(&custody, &dir, "member-1");
        *custody.availability.lock().unwrap() = Err(Unavailable::NoBiometrics);
        let status = state.status(&custody, NOW);
        assert!(status.enabled && !status.ready && !status.available);
        let before = custody.prompts();
        assert_eq!(
            state.unlock(&custody, NOW).unwrap_err(),
            UnlockError::Unavailable
        );
        assert_eq!(custody.prompts(), before);
    }

    #[test]
    fn a_key_the_platform_no_longer_holds_ends_the_enrolment() {
        let custody = FakeCustody::new();
        let dir = temp_dir("invalidated");
        let state = enabled(&custody, &dir, "member-1");
        custody.answer(Err(CustodyError::Invalidated));
        assert_eq!(
            state.unlock(&custody, NOW).unwrap_err(),
            UnlockError::NotEnabled
        );
        assert!(!state.status(&custody, NOW).enabled);
        assert!(load(&dir).is_none());
    }

    #[test]
    fn disabling_removes_the_file_and_the_key() {
        let custody = FakeCustody::new();
        let dir = temp_dir("disable");
        let state = enabled(&custody, &dir, "member-1");
        state.disable(&custody);
        assert!(load(&dir).is_none());
        assert!(custody.stored.lock().unwrap().is_none());
        assert_eq!(
            state.unlock(&custody, NOW).unwrap_err(),
            UnlockError::NotEnabled
        );
    }

    #[test]
    fn only_one_prompt_can_be_outstanding() {
        let custody = FakeCustody::new();
        let dir = temp_dir("busy");
        let state = enabled(&custody, &dir, "member-1");
        let held = state.prompt().unwrap();
        assert_eq!(state.unlock(&custody, NOW).unwrap_err(), UnlockError::Busy);
        assert_eq!(
            state
                .enable(&custody, &|| Some(session("member-1", "r")), NOW)
                .unwrap_err(),
            UnlockError::Busy
        );
        drop(held);
        assert!(state.unlock(&custody, NOW).is_ok());
    }

    #[test]
    fn a_damaged_or_oversized_file_is_no_enrolment() {
        let dir = temp_dir("damaged");
        fs::create_dir_all(&dir).unwrap();
        for bytes in [
            b"not json".to_vec(),
            br#"{"version":2,"owner":"m","method":"touch-id","public_key":"AAAA","enabled_at":1}"#
                .to_vec(),
            br#"{"version":1,"owner":"","method":"touch-id","public_key":"AAAA","enabled_at":1}"#
                .to_vec(),
            vec![b' '; (MAX_FILE_BYTES + 1) as usize],
        ] {
            fs::write(dir.join(FILE_NAME), bytes).unwrap();
            assert!(load(&dir).is_none());
        }
    }

    #[test]
    fn a_session_is_only_ever_sealed_for_its_own_account() {
        let custody = FakeCustody::new();
        let dir = temp_dir("seal-owner");
        let _state = enabled(&custody, &dir, "member-1");
        let mut enrolment = load(&dir).unwrap();
        let before = enrolment.sealed.clone();
        assert_eq!(
            seal(&mut enrolment, &session("member-2", "theirs"), NOW).unwrap_err(),
            UnlockError::Failed
        );
        assert_eq!(
            seal(&mut enrolment, "not a session", NOW).unwrap_err(),
            UnlockError::Failed
        );
        assert_eq!(enrolment.sealed, before);
    }

    #[test]
    fn enabling_seals_the_session_that_is_live_when_the_prompt_returns() {
        let custody = FakeCustody::new();
        let dir = temp_dir("enable-live");
        let state = UnlockState::new(dir.clone());
        let reads = AtomicUsize::new(0);
        let read = || match reads.fetch_add(1, Ordering::SeqCst) {
            0 => Some(session("member-1", "before-the-prompt")),
            _ => Some(session("member-1", "rotated-during-the-prompt")),
        };
        state.enable(&custody, &read, NOW).unwrap();
        let (restored, _) = UnlockState::new(dir).unlock(&custody, NOW).unwrap();
        assert_eq!(*restored, session("member-1", "rotated-during-the-prompt"));

        // The member signed out, or another account arrived, while the prompt
        // was on screen: nothing is enrolled and the new key is destroyed.
        for after in [None, Some(session("member-2", "other"))] {
            let dir = temp_dir("enable-gone");
            let state = UnlockState::new(dir.clone());
            let reads = AtomicUsize::new(0);
            let read = || {
                if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    Some(session("member-1", "refresh-1"))
                } else {
                    after.clone()
                }
            };
            assert_eq!(
                state.enable(&custody, &read, NOW).unwrap_err(),
                UnlockError::SignInRequired
            );
            assert!(load(&dir).is_none());
            assert!(custody.stored.lock().unwrap().is_none());
            assert!(!state.status(&custody, NOW).enabled);
        }
    }

    #[test]
    fn with_no_platform_nothing_is_offered_and_nothing_is_written() {
        let dir = temp_dir("no-custody");
        let state = UnlockState::new(dir.clone());
        let live = session("member-1", "refresh-1");
        assert!(state.session_changed(Some(&live), true, NOW).is_none());
        let status = state.status(&NoCustody, NOW);
        assert!(!status.available && !status.enabled && !status.ready);
        assert_eq!(status.reason, Some(Unavailable::Unsupported));
        assert_eq!(
            state
                .enable(&NoCustody, &|| Some(live.clone()), NOW)
                .unwrap_err(),
            UnlockError::Unavailable
        );
        assert_eq!(
            state.unlock(&NoCustody, NOW).unwrap_err(),
            UnlockError::Unavailable
        );
        assert!(!dir.exists(), "no file, no directory");
    }

    #[test]
    fn the_error_vocabulary_is_stable() {
        // The hosted application matches these strings exactly.
        let all = [
            (UnlockError::Unavailable, "unlock_unavailable"),
            (UnlockError::NotEnabled, "unlock_not_enabled"),
            (UnlockError::NotReady, "unlock_not_ready"),
            (UnlockError::Expired, "unlock_expired"),
            (UnlockError::Cancelled, "unlock_cancelled"),
            (UnlockError::Busy, "unlock_busy"),
            (UnlockError::SignInRequired, "unlock_sign_in_required"),
            (UnlockError::Failed, "unlock_failed"),
        ];
        for (error, code) in all {
            assert_eq!(String::from(error), code);
        }
        assert_eq!(
            serde_json::to_string(&Method::WindowsHello).unwrap(),
            r#""windows-hello""#
        );
        assert_eq!(
            serde_json::to_string(&Unavailable::NoBiometrics).unwrap(),
            r#""no-biometrics""#
        );
    }

    #[test]
    fn the_windows_wrap_opens_only_with_the_same_signature_and_account() {
        let secret: Secret = Zeroizing::new([7u8; KEY_SIZE]);
        let challenge = wrap::challenge();
        let signature = vec![0x5a_u8; 256];
        let wrapped = wrap::wrap(&secret, &challenge, &signature, "member-1").unwrap();
        assert_eq!(wrap::challenge_of(&wrapped), Some(challenge));
        assert_eq!(
            wrap::unwrap(&wrapped, &signature, "member-1")
                .unwrap()
                .as_slice(),
            secret.as_slice()
        );
        let mut other = signature.clone();
        other[0] ^= 1;
        assert!(wrap::unwrap(&wrapped, &other, "member-1").is_none());
        assert!(wrap::unwrap(&wrapped, &signature, "member-2").is_none());
        assert!(wrap::wrap(&secret, &challenge, &[1u8; 16], "member-1").is_none());
        // The wrapped form serializes without the secret in the clear.
        let text = serde_json::to_string(&wrapped).unwrap();
        assert!(!text.contains(&B64.encode(secret.as_slice())));
    }
}
