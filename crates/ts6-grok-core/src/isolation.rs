//! Strict UID isolation for Grok Bot invocation.
//!
//! Authentication is the cryptographic `ts_user_uid` from the TeamSpeak
//! event. Nicknames are ignored. User A cannot invoke User B's bot unless
//! User B placed User A's UID on `shared_allowlist`.

use crate::error::IsolationError;
use crate::ids::{is_present_uid, uid_eq};
use crate::store::StoredUserBinding;

/// Decide whether `caller_ts_user_uid` on `caller_ts_server_uid` may
/// invoke the bot bound to `binding`.
pub fn authorize_invoke(
    caller_ts_server_uid: &str,
    caller_ts_user_uid: &str,
    binding: &StoredUserBinding,
) -> Result<(), IsolationError> {
    if !is_present_uid(caller_ts_user_uid) {
        return Err(IsolationError::MissingUid);
    }
    if !uid_eq(caller_ts_server_uid, &binding.ts_server_uid) {
        return Err(IsolationError::ServerMismatch);
    }
    if uid_eq(caller_ts_user_uid, &binding.ts_user_uid) {
        return Ok(());
    }
    if binding
        .shared_allowlist
        .iter()
        .any(|allowed| uid_eq(allowed, caller_ts_user_uid))
    {
        return Ok(());
    }
    Err(IsolationError::NotAllowlisted)
}

/// Resolve which binding a caller may invoke.
///
/// - If `target_owner_uid` is `None`, use the caller's own binding.
/// - If `target_owner_uid` is set, load that owner's binding and apply
///   [`authorize_invoke`].
pub fn resolve_owner_uid<'a>(
    caller_ts_user_uid: &'a str,
    target_owner_uid: Option<&'a str>,
) -> &'a str {
    target_owner_uid.unwrap_or(caller_ts_user_uid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoredUserBinding;

    fn binding(owner: &str, allow: &[&str]) -> StoredUserBinding {
        StoredUserBinding {
            ts_server_uid: "srv-1".into(),
            ts_user_uid: owner.into(),
            webhook_url: "https://hooks.example/x".into(),
            webhook_secret_enc: "grokenc:00:00".into(),
            bot_aliases: vec!["chief".into()],
            shared_allowlist: allow.iter().map(|s| (*s).to_string()).collect(),
            voice_wake_enabled: false,
            vision_opt_in_allowed: false,
            last_verified_at: None,
        }
    }

    #[test]
    fn owner_can_invoke_own_bot() {
        let b = binding("user-a", &[]);
        authorize_invoke("srv-1", "user-a", &b).unwrap();
    }

    #[test]
    fn stranger_cannot_invoke_another_users_bot() {
        let b = binding("user-b", &[]);
        let err = authorize_invoke("srv-1", "user-a", &b).unwrap_err();
        assert_eq!(err, IsolationError::NotAllowlisted);
    }

    #[test]
    fn allowlisted_user_can_invoke() {
        let b = binding("user-b", &["user-a"]);
        authorize_invoke("srv-1", "user-a", &b).unwrap();
    }

    #[test]
    fn nickname_is_not_an_allowlist_match() {
        let b = binding("user-b", &["Alice"]);
        let err = authorize_invoke("srv-1", "user-a", &b).unwrap_err();
        assert_eq!(err, IsolationError::NotAllowlisted);
    }

    #[test]
    fn cross_server_invoke_is_rejected() {
        let b = binding("user-a", &[]);
        let err = authorize_invoke("srv-other", "user-a", &b).unwrap_err();
        assert_eq!(err, IsolationError::ServerMismatch);
    }

    #[test]
    fn missing_uid_is_rejected() {
        let b = binding("user-a", &[]);
        let err = authorize_invoke("srv-1", "", &b).unwrap_err();
        assert_eq!(err, IsolationError::MissingUid);
    }
}
