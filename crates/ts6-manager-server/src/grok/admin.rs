//! [`AdminControlTransport`] adapter over [`ControlBackendPool`].
//!
//! Targets are resolved by cryptographic `ts_user_uid` via `clientlist -uid`.
//! Temp-bans are capped by grok-core. Permanent bans are rejected.

#![allow(dead_code)] // constructed when a server-scoped Grok action is dispatched

use std::sync::Arc;

use async_trait::async_trait;
use ts6_grok_core::{
    AdminControlError, AdminControlTransport, AuditEntry, GroupMembership, PermissionGrant,
    cap_temp_ban,
};

use crate::control::ControlBackendPool;
use crate::repos::admin_audit_log::{self, NewAdminAuditLog};
use crate::webquery::BanAddParams;

/// Default virtual server id used by the manager control plane.
const DEFAULT_SID: i64 = 1;

/// Adapter bound to one `server_connection.id`.
pub struct ControlAdminTransport {
    pool: ControlBackendPool,
    db: Arc<crate::db::Database>,
    config_id: i64,
    ts_server_uid: String,
}

impl ControlAdminTransport {
    pub fn new(
        pool: ControlBackendPool,
        db: Arc<crate::db::Database>,
        config_id: i64,
        ts_server_uid: String,
    ) -> Self {
        Self {
            pool,
            db: db.clone(),
            config_id,
            ts_server_uid,
        }
    }

    async fn backend(&self) -> Result<Arc<dyn crate::control::ControlBackend>, AdminControlError> {
        let connection = crate::repos::server_connections::find_by_id(&self.db, self.config_id)
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        self.pool
            .get_or_build(self.config_id, connection.as_ref())
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))
    }

    async fn resolve_client(
        &self,
        ts_user_uid: &str,
    ) -> Result<crate::webquery::models::ClientEntry, AdminControlError> {
        let backend = self.backend().await?;
        let clients = backend
            .clientlist_with_flags(DEFAULT_SID, &["-uid", "-groups"])
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        clients
            .into_iter()
            .find(|c| c.client_unique_identifier == ts_user_uid)
            .ok_or(AdminControlError::UnknownUser)
    }
}

#[async_trait]
impl AdminControlTransport for ControlAdminTransport {
    async fn kick(&self, ts_user_uid: &str, reason: &str) -> Result<(), AdminControlError> {
        let client = self.resolve_client(ts_user_uid).await?;
        let backend = self.backend().await?;
        backend
            .clientkick(DEFAULT_SID, client.clid, 5, Some(reason))
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        self.audit_log(AuditEntry {
            ts_server_uid: self.ts_server_uid.clone(),
            actor_ts_user_uid: None,
            action: "kick".into(),
            target_ts_user_uid: Some(ts_user_uid.to_string()),
            detail: reason.to_string(),
        })
        .await
    }

    async fn move_client(
        &self,
        ts_user_uid: &str,
        channel_id: i64,
    ) -> Result<(), AdminControlError> {
        let client = self.resolve_client(ts_user_uid).await?;
        let backend = self.backend().await?;
        backend
            .clientmove(DEFAULT_SID, client.clid, channel_id, None)
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        self.audit_log(AuditEntry {
            ts_server_uid: self.ts_server_uid.clone(),
            actor_ts_user_uid: None,
            action: "move".into(),
            target_ts_user_uid: Some(ts_user_uid.to_string()),
            detail: format!("channel_id={channel_id}"),
        })
        .await
    }

    async fn temp_ban(
        &self,
        ts_user_uid: &str,
        duration_secs: u64,
        reason: &str,
    ) -> Result<i64, AdminControlError> {
        let duration_secs = cap_temp_ban(duration_secs)?;
        let backend = self.backend().await?;
        let banid = backend
            .banadd(
                DEFAULT_SID,
                &BanAddParams {
                    ip: None,
                    uid: Some(ts_user_uid),
                    mytsid: None,
                    name: None,
                    banreason: Some(reason),
                    time: Some(duration_secs as i64),
                },
            )
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        self.audit_log(AuditEntry {
            ts_server_uid: self.ts_server_uid.clone(),
            actor_ts_user_uid: None,
            action: "temp_ban".into(),
            target_ts_user_uid: Some(ts_user_uid.to_string()),
            detail: format!("duration_secs={duration_secs} banid={banid}"),
        })
        .await?;
        Ok(banid)
    }

    async fn set_talk_power(
        &self,
        ts_user_uid: &str,
        can_talk: bool,
    ) -> Result<(), AdminControlError> {
        let client = self.resolve_client(ts_user_uid).await?;
        let backend = self.backend().await?;
        backend
            .client_set_talker(DEFAULT_SID, client.clid, can_talk)
            .await
            .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        self.audit_log(AuditEntry {
            ts_server_uid: self.ts_server_uid.clone(),
            actor_ts_user_uid: None,
            action: "set_talk_power".into(),
            target_ts_user_uid: Some(ts_user_uid.to_string()),
            detail: format!("can_talk={can_talk}"),
        })
        .await
    }

    async fn mute(&self, ts_user_uid: &str, muted: bool) -> Result<(), AdminControlError> {
        self.set_talk_power(ts_user_uid, !muted).await
    }

    async fn client_groups(
        &self,
        ts_user_uid: &str,
    ) -> Result<Vec<GroupMembership>, AdminControlError> {
        let client = self.resolve_client(ts_user_uid).await?;
        Ok(client
            .client_servergroups
            .split(',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<i64>().ok())
            .map(|sgid| GroupMembership { sgid, name: None })
            .collect())
    }

    async fn client_permissions(
        &self,
        ts_user_uid: &str,
    ) -> Result<Vec<PermissionGrant>, AdminControlError> {
        let client = self.resolve_client(ts_user_uid).await?;
        Ok(vec![PermissionGrant {
            permid: None,
            permsid: "client_is_talker".into(),
            value: client.client_is_talker,
        }])
    }

    async fn audit_log(&self, entry: AuditEntry) -> Result<(), AdminControlError> {
        admin_audit_log::insert(
            &self.db,
            NewAdminAuditLog {
                actorUserId: None,
                actorUsername: "grok-bot".into(),
                kind: format!("grok.{}", entry.action),
                targetKind: Some("ts_user_uid".into()),
                targetId: None,
                targetLabel: entry.target_ts_user_uid.clone(),
                payload: Some(serde_json::json!({
                    "tsServerUid": entry.ts_server_uid,
                    "detail": entry.detail,
                })),
                outcome: "success".into(),
                errorMsg: None,
                requestIp: None,
                requestUserAgent: None,
            },
        )
        .await
        .map_err(|e| AdminControlError::Transport(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ts6_grok_core::cap_temp_ban;

    #[test]
    fn adapter_uses_core_temp_ban_cap() {
        assert!(cap_temp_ban(0).is_err());
        assert_eq!(cap_temp_ban(300).unwrap(), 300);
    }
}
