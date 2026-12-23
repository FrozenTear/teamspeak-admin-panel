//! Admin/control transport boundary over SSH ServerQuery or WebQuery.
//!
//! Actions are scoped moderator operations. Permanent bans are rejected
//! by [`cap_temp_ban`]. Callers identify targets by cryptographic
//! `ts_user_uid`, never by nickname.

use async_trait::async_trait;

use crate::error::AdminControlError;

/// Inclusive cap for autonomous or bot-driven temp-bans (seconds).
pub const MAX_TEMP_BAN_SECS: u64 = 3600;

/// Minimum temp-ban duration. Zero would mean permanent and is rejected.
pub const MIN_TEMP_BAN_SECS: u64 = 1;

/// One server-group membership row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMembership {
    pub sgid: i64,
    pub name: Option<String>,
}

/// One permission grant row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionGrant {
    pub permid: Option<i64>,
    pub permsid: String,
    pub value: i64,
}

/// Audit record written after a scoped admin action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub ts_server_uid: String,
    pub actor_ts_user_uid: Option<String>,
    pub action: String,
    pub target_ts_user_uid: Option<String>,
    pub detail: String,
}

/// Cap `duration_secs` into `MIN_TEMP_BAN_SECS..=MAX_TEMP_BAN_SECS`.
pub fn cap_temp_ban(duration_secs: u64) -> Result<u64, AdminControlError> {
    if !(MIN_TEMP_BAN_SECS..=MAX_TEMP_BAN_SECS).contains(&duration_secs) {
        return Err(AdminControlError::BanDurationRejected(duration_secs));
    }
    Ok(duration_secs)
}

/// ServerQuery / WebQuery admin surface. Object-safe.
#[async_trait]
pub trait AdminControlTransport: Send + Sync {
    async fn kick(&self, ts_user_uid: &str, reason: &str) -> Result<(), AdminControlError>;

    async fn move_client(
        &self,
        ts_user_uid: &str,
        channel_id: i64,
    ) -> Result<(), AdminControlError>;

    /// Temporary ban. `duration_secs` must pass [`cap_temp_ban`].
    /// Returns the upstream ban id.
    async fn temp_ban(
        &self,
        ts_user_uid: &str,
        duration_secs: u64,
        reason: &str,
    ) -> Result<i64, AdminControlError>;

    /// Grant (`can_talk = true`) or revoke talker / talk-power.
    async fn set_talk_power(
        &self,
        ts_user_uid: &str,
        can_talk: bool,
    ) -> Result<(), AdminControlError>;

    /// Channel mute via the same talker flag the live TS6 host honours.
    async fn mute(&self, ts_user_uid: &str, muted: bool) -> Result<(), AdminControlError>;

    async fn client_groups(
        &self,
        ts_user_uid: &str,
    ) -> Result<Vec<GroupMembership>, AdminControlError>;

    async fn client_permissions(
        &self,
        ts_user_uid: &str,
    ) -> Result<Vec<PermissionGrant>, AdminControlError>;

    async fn audit_log(&self, entry: AuditEntry) -> Result<(), AdminControlError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_ban_rejects_permanent_and_over_cap() {
        assert!(cap_temp_ban(0).is_err());
        assert!(cap_temp_ban(3601).is_err());
        assert_eq!(cap_temp_ban(1).unwrap(), 1);
        assert_eq!(cap_temp_ban(3600).unwrap(), 3600);
    }
}
