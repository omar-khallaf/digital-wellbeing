//! Policy CRUD handler bodies for `DaemonInterface`.
//!
//! The `#[interface]` methods in `mod.rs` stay thin: they authenticate
//! (SO_PEERCRED), apply the root check on `*ForUser` variants, resolve the
//! owning uid, and delegate to the shared `*_for_owner` helpers here. Each
//! operation is implemented once and keyed by the resolved owner, so the
//! base and `*ForUser` twins never duplicate bodies — and both emit
//! `PolicyChanged` for the owner, not the caller.

use wellbeing_core::{PolicyData, PolicyId, PolicyInput, Uid};
use zbus::fdo;

use crate::blocking::InternalEvent;
use crate::policy::data::PolicyRepo;

use crate::dbus::controller::DaemonInterface;
use crate::dbus::signals;

use super::query_handlers::map_err;

/// Look up the owner of a policy by ID.
async fn policy_owner_id(repo: &PolicyRepo, policy_id: i32) -> Result<i32, fdo::Error> {
    repo.get_owner(policy_id)
        .await
        .map_err(|e| map_err(e, "query failed"))
}

/// Look up the owner of a policy by ID and verify that the caller
/// is authorized to modify/delete it.
///
/// Returns `Ok(owner_id)` on success — the caller is either root (uid 0)
/// or the policy's actual owner.
///
/// Returns `Err(fdo::Error::AccessDenied)` if a non-root caller tries to
/// act on another user's policy.
pub(crate) async fn verify_policy_owner(
    repo: &PolicyRepo,
    policy_id: i32,
    caller: Uid,
) -> Result<i32, fdo::Error> {
    let owner_id = policy_owner_id(repo, policy_id).await?;
    if caller.0 != 0 && owner_id != caller.0 as i32 {
        return Err(fdo::Error::AccessDenied("access denied".into()));
    }
    Ok(owner_id)
}

/// Resolve the owner for a root-only `*ForUser` update/delete.
///
/// The caller (already root-checked by the handler) supplies the target
/// uid; the row owner must equal it. A mismatch is reported as
/// `Failed("policy not found")` so a wrong-target call cannot act on a
/// policy outside the requested scope.
pub(crate) async fn verify_policy_owner_for_target(
    repo: &PolicyRepo,
    policy_id: i32,
    target: Uid,
) -> Result<Uid, fdo::Error> {
    let owner_id = policy_owner_id(repo, policy_id).await?;
    if owner_id != target.0 as i32 {
        return Err(fdo::Error::Failed("policy not found".into()));
    }
    Ok(target)
}

impl DaemonInterface {
    /// List policies strictly for the resolved owner uid.
    pub(crate) async fn list_for_owner(&self, owner: Uid) -> fdo::Result<Vec<PolicyData>> {
        self.policy_repo
            .list(false, owner.0 as i32)
            .await
            .map(|policies| policies.into_iter().map(PolicyData::from).collect())
            .map_err(|e| map_err(e, "list policies failed"))
    }

    /// Create a policy for `owner`, recording `created_by` as the
    /// authenticated caller (equal for the base method, root for `*ForUser`).
    pub(crate) async fn create_for_owner(
        &self,
        conn: &zbus::Connection,
        owner: Uid,
        created_by: Uid,
        input: PolicyInput,
    ) -> fdo::Result<PolicyId> {
        let id = self
            .policy_repo
            .create(input, owner, created_by)
            .await
            .map_err(|e| map_err(e, "insert failed"))?;
        self.emit_policy_changed(conn, owner).await;
        Ok(PolicyId(id))
    }

    /// Update policy `id`, which the handler has already resolved to `owner`.
    pub(crate) async fn update_for_owner(
        &self,
        conn: &zbus::Connection,
        owner: Uid,
        id: PolicyId,
        input: PolicyInput,
    ) -> fdo::Result<()> {
        let updated = self
            .policy_repo
            .update(id, input)
            .await
            .map_err(|e| map_err(e, "update failed"))?;
        if !updated {
            return Err(fdo::Error::Failed("policy not found".into()));
        }
        self.emit_policy_changed(conn, owner).await;
        Ok(())
    }

    /// Delete policy `id`, which the handler has already resolved to `owner`.
    pub(crate) async fn delete_for_owner(
        &self,
        conn: &zbus::Connection,
        owner: Uid,
        id: PolicyId,
    ) -> fdo::Result<()> {
        let deleted = self
            .policy_repo
            .delete(id.0 as i32)
            .await
            .map_err(|e| map_err(e, "delete failed"))?;
        if !deleted {
            return Err(fdo::Error::Failed("policy not found".into()));
        }
        self.emit_policy_changed(conn, owner).await;
        Ok(())
    }

    /// Emit the D-Bus signal and internal event, keyed to the owner uid.
    async fn emit_policy_changed(&self, conn: &zbus::Connection, owner: Uid) {
        let _ = signals::policy_changed(conn, owner).await;
        let _ = self
            .policy_tx
            .send(InternalEvent::PolicyChanged { owner_id: owner })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wellbeing_core::{AppClass, DomainPattern, Effect, TargetType};

    fn sample_input() -> PolicyInput {
        PolicyInput {
            name: "test-policy".into(),
            effect: Effect::Block,
            target_type: TargetType::Any,
            app_class: AppClass::new("_").unwrap(),
            category_name: String::new(),
            domain_pattern: DomainPattern::new("unknown").unwrap(),
            priority: 100,
            time_limit_minutes: 0,
            schedule_json: "[]".into(),
        }
    }

    #[tokio::test]
    async fn create_persists_resolved_owner_and_creator_then_for_user_verify_matches_owner() {
        // Given a repo backed by a real temp database (enforcer test setup).
        let (_tmp, _pool, actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        let repo = &actor.policy_repo;

        // When root creates a policy owned by uid 1000.
        let id = repo
            .create(sample_input(), Uid(1000), Uid(0))
            .await
            .expect("create policy");

        // Then the row carries owner 1000 and creator 0.
        let policies = repo.list(false, 1000).await.expect("list owner policies");
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].user_id, 1000);
        assert_eq!(policies[0].created_by, 0);

        // When the *ForUser target matches the row owner, verification passes;
        // a mismatched target is rejected as not found.
        let verified = verify_policy_owner_for_target(repo, id as i32, Uid(1000))
            .await
            .expect("matching target");
        assert_eq!(verified, Uid(1000));
        let err = verify_policy_owner_for_target(repo, id as i32, Uid(1001))
            .await
            .unwrap_err();
        assert!(matches!(err, fdo::Error::Failed(_)));
    }
}
