//! The one rule for what counts as a session the shell may hold.
//!
//! The in-memory broker and the device-unlock vault both accept a session only
//! through this predicate, so a value that could never have entered memory can
//! never be sealed, and a sealed value that is opened is checked the same way
//! before it is put back.

pub const MAX_SESSION_BYTES: usize = 64 * 1024;

/// The account a serialized Supabase session belongs to, or why it is refused.
pub fn session_owner(raw: &str) -> Result<String, &'static str> {
    if raw.len() > MAX_SESSION_BYTES {
        return Err("Session exceeds size limit");
    }
    let parsed: serde_json::Value = serde_json::from_str(raw).map_err(|_| "Invalid session")?;
    if !["access_token", "refresh_token"]
        .iter()
        .all(|key| parsed[key].as_str().is_some_and(|v| !v.is_empty()))
    {
        return Err("Invalid session");
    }
    parsed["user"]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
        .ok_or("Invalid session")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_a_complete_session_and_names_its_owner() {
        let ok = r#"{"access_token":"a","refresh_token":"r","user":{"id":"member-1"}}"#;
        assert_eq!(session_owner(ok).unwrap(), "member-1");
        for raw in [
            "",
            "null",
            "[]",
            r#"{"access_token":"a","user":{"id":"member-1"}}"#,
            r#"{"access_token":"","refresh_token":"r","user":{"id":"member-1"}}"#,
            r#"{"access_token":"a","refresh_token":"r","user":{"id":""}}"#,
            r#"{"access_token":"a","refresh_token":"r","user":{}}"#,
            r#"{"access_token":"a","refresh_token":"r"}"#,
        ] {
            assert!(session_owner(raw).is_err(), "{raw}");
        }
        let long_id = "x".repeat(129);
        let raw =
            format!(r#"{{"access_token":"a","refresh_token":"r","user":{{"id":"{long_id}"}}}}"#);
        assert!(session_owner(&raw).is_err());
        let huge = format!(
            r#"{{"access_token":"{}","refresh_token":"r","user":{{"id":"m"}}}}"#,
            "a".repeat(MAX_SESSION_BYTES)
        );
        assert_eq!(session_owner(&huge), Err("Session exceeds size limit"));
    }
}
