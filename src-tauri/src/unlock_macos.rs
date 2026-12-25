//! macOS custody for the device-unlock vault secret.
//!
//! The secret is one generic-password item in the DATA-PROTECTION keychain,
//! behind `biometryCurrentSet`: macOS hands it back only after Touch ID has
//! verified a fingerprint that was already enrolled when the item was written.
//! There is deliberately no password fallback. Adding or removing a fingerprint
//! invalidates the item, which ends the enrolment and returns the member to a
//! full sign-in. The item is `ThisDeviceOnly`: it never syncs and never leaves
//! in a backup.
//!
//! WHY A SIGNED BUILD IS REQUIRED. Access-controlled items exist only in the
//! data-protection keychain, and macOS admits an application to that keychain
//! only when its signature carries an application identifier authorised by a
//! provisioning profile. An unsigned preview or a development build is refused
//! with `errSecMissingEntitlement`; `availability` reports that as
//! `Unavailable::Build` and nothing is ever written to the weaker file-based
//! keychain instead. The access group is the application's own identifier, so
//! the production and staging installations cannot read each other's item.
//!
//! None of this can run in CI or on an unsigned build. It is qualified on a
//! signed installation; see the README's release acceptance list.

use crate::unlock::{Availability, Custody, CustodyError, Method, Secret, Unavailable};
use objc2_local_authentication::{LAContext, LAPolicy};
use security_framework::access_control::{ProtectionMode, SecAccessControl};
use security_framework::passwords::{
    delete_generic_password_options, generic_password, set_generic_password_options,
    AccessControlOptions, PasswordOptions,
};
use zeroize::Zeroizing;

const ITEM_NOT_FOUND: i32 = -25300;
const MISSING_ENTITLEMENT: i32 = -34018;
const USER_CANCELED: i32 = -128;
const AUTH_FAILED: i32 = -25293;
/// Never written: reading it is the entitlement probe.
const PROBE_ACCOUNT: &str = "availability-probe";

pub struct KeychainCustody {
    service: String,
}

impl KeychainCustody {
    pub fn new(identifier: &str) -> Self {
        Self {
            service: format!("{identifier}.unlock"),
        }
    }

    fn item(&self, account: &str) -> PasswordOptions {
        let mut options = PasswordOptions::new_generic_password(&self.service, account);
        options.use_protected_keychain();
        options
    }

    /// Whether this build may use the data-protection keychain at all. Reading
    /// a name that is never written shows no prompt: an entitled build is told
    /// "not found", any other build is told it lacks the entitlement.
    fn entitled(&self) -> bool {
        match generic_password(self.item(PROBE_ACCOUNT)) {
            Ok(_) => true,
            Err(error) => error.code() == ITEM_NOT_FOUND,
        }
    }

    fn read(&self, owner: &str) -> Result<Secret, CustodyError> {
        match generic_password(self.item(owner)) {
            Ok(bytes) => {
                let bytes = Zeroizing::new(bytes);
                let secret: [u8; 32] = bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| CustodyError::Invalidated)?;
                Ok(Zeroizing::new(secret))
            }
            Err(error) => Err(match error.code() {
                // Dismissed, or too many failed attempts: nothing is released
                // and the member may try again or use their password.
                USER_CANCELED | AUTH_FAILED => CustodyError::Cancelled,
                // The fingerprint set changed, or the item was removed.
                ITEM_NOT_FOUND => CustodyError::Invalidated,
                MISSING_ENTITLEMENT => CustodyError::Unavailable,
                _ => CustodyError::Failed,
            }),
        }
    }
}

/// Touch ID is present and has at least one fingerprint enrolled. Shows no UI.
fn biometrics_enrolled() -> bool {
    // SAFETY: a fresh context is used on this thread only, and this call only
    // inspects device state.
    unsafe {
        LAContext::new()
            .canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthenticationWithBiometrics)
            .is_ok()
    }
}

impl Custody for KeychainCustody {
    fn availability(&self) -> Availability {
        if !self.entitled() {
            return Err(Unavailable::Build);
        }
        if !biometrics_enrolled() {
            return Err(Unavailable::NoBiometrics);
        }
        Ok(Method::TouchId)
    }

    fn protect(&self, owner: &str, secret: &Secret) -> Result<serde_json::Value, CustodyError> {
        // Deleting needs no verification. Replace rather than update: an
        // update of an access-controlled item would prompt for the OLD value.
        self.destroy(owner, &serde_json::Value::Null);
        let access = SecAccessControl::create_with_protection(
            Some(ProtectionMode::AccessibleWhenUnlockedThisDeviceOnly),
            AccessControlOptions::BIOMETRY_CURRENT_SET.bits(),
        )
        .map_err(|_| CustodyError::Unavailable)?;
        let mut options = self.item(owner);
        options.set_access_control(access);
        set_generic_password_options(secret.as_slice(), options).map_err(|error| {
            match error.code() {
                MISSING_ENTITLEMENT => CustodyError::Unavailable,
                _ => CustodyError::Failed,
            }
        })?;
        // Writing shows no prompt. Read it back now so that turning this on is
        // itself confirmed with Touch ID, and so an item that cannot be read
        // is never reported as an enrolment.
        match self.read(owner) {
            Ok(stored) if stored.as_slice() == secret.as_slice() => Ok(serde_json::json!({})),
            Ok(_) => {
                self.destroy(owner, &serde_json::Value::Null);
                Err(CustodyError::Failed)
            }
            Err(error) => {
                self.destroy(owner, &serde_json::Value::Null);
                Err(error)
            }
        }
    }

    fn release(&self, owner: &str, _: &serde_json::Value) -> Result<Secret, CustodyError> {
        self.read(owner)
    }

    fn destroy(&self, owner: &str, _: &serde_json::Value) {
        let _ = delete_generic_password_options(self.item(owner));
    }
}
