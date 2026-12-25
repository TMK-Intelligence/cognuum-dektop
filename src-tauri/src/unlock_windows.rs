//! Windows custody for the device-unlock vault secret.
//!
//! Windows Hello gives an unpackaged desktop application one primitive: a key
//! pair held by the platform (the TPM where the machine has one) that signs
//! only after Hello has verified the member. Hello has no "decrypt", so the
//! vault secret is kept encrypted under a key derived from a Hello SIGNATURE
//! over a random challenge stored beside it (`unlock::wrap`). Producing that
//! signature again is the only way to open the wrap, and Windows produces it
//! only after a Hello verification for this call.
//!
//! This relies on the signature being deterministic, which RSASSA-PKCS1-v1_5
//! (what Hello key credentials sign with) is. It is not re-checked when the
//! feature is turned on: a second signature would be a third Hello prompt in
//! a row for every member. If a machine ever signed differently the scheme
//! fails closed on the first unlock: the wrap does not open, the enrolment
//! ends, and the member signs in with their password as before.
//!
//! Hello accepts the member's Hello PIN as well as a fingerprint or face. The
//! PIN is bound to this device and unlocks the same hardware key; it cannot be
//! excluded through this API.
//!
//! None of this can run in CI. It is qualified on a real installation; see
//! the README's release acceptance list.

use crate::unlock::{wrap, Availability, Custody, CustodyError, Method, Secret, Unavailable};
use windows::core::{Array, HSTRING};
use windows::Security::Credentials::{
    KeyCredential, KeyCredentialCreationOption, KeyCredentialManager, KeyCredentialStatus,
};
use windows::Security::Cryptography::CryptographicBuffer;

pub struct HelloCustody {
    name: HSTRING,
}

fn status_error(status: KeyCredentialStatus) -> CustodyError {
    if status == KeyCredentialStatus::UserCanceled
        || status == KeyCredentialStatus::UserPrefersPassword
    {
        CustodyError::Cancelled
    } else if status == KeyCredentialStatus::NotFound {
        CustodyError::Invalidated
    } else if status == KeyCredentialStatus::SecurityDeviceLocked {
        CustodyError::Unavailable
    } else {
        CustodyError::Failed
    }
}

impl HelloCustody {
    pub fn new(identifier: &str) -> Self {
        Self {
            name: HSTRING::from(format!("{identifier}.unlock")),
        }
    }

    /// One Hello verification, one signature.
    fn sign(credential: &KeyCredential, challenge: &[u8]) -> Result<Vec<u8>, CustodyError> {
        let run = || -> windows::core::Result<Result<Vec<u8>, CustodyError>> {
            let data = CryptographicBuffer::CreateFromByteArray(challenge)?;
            let result = credential.RequestSignAsync(&data)?.get()?;
            let status = result.Status()?;
            if status != KeyCredentialStatus::Success {
                return Ok(Err(status_error(status)));
            }
            let mut signature = Array::<u8>::new();
            CryptographicBuffer::CopyToByteArray(&result.Result()?, &mut signature)?;
            Ok(Ok(signature.to_vec()))
        };
        run().unwrap_or(Err(CustodyError::Failed))
    }

    fn open(&self) -> Result<KeyCredential, CustodyError> {
        let run = || -> windows::core::Result<Result<KeyCredential, CustodyError>> {
            let found = KeyCredentialManager::OpenAsync(&self.name)?.get()?;
            let status = found.Status()?;
            if status != KeyCredentialStatus::Success {
                return Ok(Err(status_error(status)));
            }
            Ok(Ok(found.Credential()?))
        };
        run().unwrap_or(Err(CustodyError::Failed))
    }

    fn create(&self) -> Result<KeyCredential, CustodyError> {
        let run = || -> windows::core::Result<Result<KeyCredential, CustodyError>> {
            let created = KeyCredentialManager::RequestCreateAsync(
                &self.name,
                KeyCredentialCreationOption::ReplaceExisting,
            )?
            .get()?;
            let status = created.Status()?;
            if status != KeyCredentialStatus::Success {
                return Ok(Err(status_error(status)));
            }
            Ok(Ok(created.Credential()?))
        };
        run().unwrap_or(Err(CustodyError::Failed))
    }

    fn delete(&self) {
        if let Ok(operation) = KeyCredentialManager::DeleteAsync(&self.name) {
            let _ = operation.get();
        }
    }
}

impl Custody for HelloCustody {
    fn availability(&self) -> Availability {
        match KeyCredentialManager::IsSupportedAsync().and_then(|operation| operation.get()) {
            Ok(true) => Ok(Method::WindowsHello),
            Ok(false) => Err(Unavailable::NoBiometrics),
            Err(_) => Err(Unavailable::Unsupported),
        }
    }

    fn protect(&self, owner: &str, secret: &Secret) -> Result<serde_json::Value, CustodyError> {
        // Two Hello prompts: one to create the key, one to use it.
        let credential = self.create()?;
        let challenge = wrap::challenge();
        Self::sign(&credential, &challenge)
            .and_then(|signature| {
                wrap::wrap(secret, &challenge, &signature, owner).ok_or(CustodyError::Failed)
            })
            .and_then(|wrapped| serde_json::to_value(wrapped).map_err(|_| CustodyError::Failed))
            // A half-made enrolment leaves no Hello credential behind.
            .inspect_err(|_| self.delete())
    }

    fn release(&self, owner: &str, custody: &serde_json::Value) -> Result<Secret, CustodyError> {
        let wrapped: wrap::Wrapped =
            serde_json::from_value(custody.clone()).map_err(|_| CustodyError::Invalidated)?;
        let challenge = wrap::challenge_of(&wrapped).ok_or(CustodyError::Invalidated)?;
        let credential = self.open()?;
        let signature = Self::sign(&credential, &challenge)?;
        // A wrap this signature cannot open belongs to a Hello key that no
        // longer exists (Hello was reset, or the credential was replaced).
        wrap::unwrap(&wrapped, &signature, owner).ok_or(CustodyError::Invalidated)
    }

    fn destroy(&self, _: &str, _: &serde_json::Value) {
        self.delete();
    }
}
