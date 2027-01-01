//! Approvals by a second person and temporary rights, under a role that is subject to row-level
//! security, with an action that exists only here.

use rustwa_core::{Error, ErrorCode, new_uuid};
use rustwa_storage::PgPool;
use rustwa_storage::test_support::TestDb;
use rustwa_tenancy::access_grants::{self, AccessGrant, Elevation};
use rustwa_tenancy::approvals::{
    self, Approval, ApprovalAction, ApprovalRegistry, Kind, Status, expire_due,
};
use rustwa_tenancy::{
    Permission, PlatformAccess, PlatformActor, PlatformRole, PlatformTx, db_err, platform_tx,
    user_tx,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize)]
struct Rename {
    tenant_id: Uuid,
    name: String,
    #[serde(default)]
    note: String,
}

/// Appends to the name of a tenant; `!` fails after the change was made.
struct RenameTenant;

impl ApprovalAction for RenameTenant {
    const NAME: &'static str = "test.rename_tenant";
    const REQUEST: Permission = Permission::PlatformTenantRead;
    const APPROVE: Permission = Permission::PlatformTenantManage;
    type Payload = Rename;

    async fn execute(
        &self,
        tx: &mut PlatformTx,
        approval: &Approval,
        payload: Rename,
    ) -> Result<(), Error> {
        assert_eq!(approval.status, "approved");
        assert!(approval.decided_by.is_some());
        sqlx::query("UPDATE tenants SET name = name || $2 WHERE id = $1")
            .bind(payload.tenant_id)
            .bind(&payload.name)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
        if payload.name == "!" {
            return Err(ErrorCode::ServiceUnavailable.into());
        }
        Ok(())
    }
}

struct World {
    db: TestDb,
    app: PgPool,
    registry: ApprovalRegistry,
    tenant: Uuid,
}

impl World {
    async fn new() -> Self {
        let db = TestDb::new().await;
        let app = db.app_pool().await;
        let tenant = new_uuid();
        sqlx::query(
            "INSERT INTO tenants (id, plan_id, name, slug)
             VALUES ($1, (SELECT id FROM plans WHERE is_default), 'T', 't')",
        )
        .bind(tenant)
        .execute(db.pool())
        .await
        .unwrap();
        Self {
            db,
            app,
            registry: ApprovalRegistry::new().with(RenameTenant),
            tenant,
        }
    }

    async fn staff(&self, role: &str) -> PlatformActor {
        let id = new_uuid();
        sqlx::query(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, $1::text || '@example.com', $2, '$argon2id$x')",
        )
        .bind(id)
        .bind(role)
        .execute(self.db.pool())
        .await
        .unwrap();
        self.join(id, role).await;
        self.actor(id).await.unwrap()
    }

    async fn join(&self, user: Uuid, role: &str) {
        sqlx::query("INSERT INTO platform_memberships (id, user_id, role) VALUES ($1, $2, $3)")
            .bind(new_uuid())
            .bind(user)
            .bind(role)
            .execute(self.db.pool())
            .await
            .unwrap();
    }

    async fn tx(&self) -> PlatformTx {
        platform_tx(&self.app, PlatformAccess::SessionResolution)
            .await
            .unwrap()
    }

    async fn actor(&self, user: Uuid) -> Option<PlatformActor> {
        PlatformActor::load(&mut self.tx().await, user)
            .await
            .unwrap()
    }

    async fn is_admin(&self, actor: &PlatformActor) -> bool {
        let seen = self
            .actor(actor.user_id())
            .await
            .is_some_and(|a| a.roles().contains(&PlatformRole::Admin));
        let mut tx = self.tx().await;
        let allowed = actor
            .require(&mut tx, Permission::PlatformTenantManage)
            .await
            .is_ok();
        assert_eq!(seen, allowed, "both ways to check agree");
        seen
    }

    async fn rename(&self, by: &PlatformActor, name: &str) -> Result<Uuid, Error> {
        let payload = Rename {
            tenant_id: self.tenant,
            name: name.into(),
            note: String::new(),
        };
        let mut tx = self.tx().await;
        let approval = self
            .registry
            .request::<RenameTenant>(&mut tx, by, &payload, "typo")
            .await?;
        tx.commit().await?;
        Ok(approval.id)
    }

    async fn approve(&self, by: &PlatformActor, kind: Kind, id: Uuid) -> Result<Approval, Error> {
        let mut tx = self.tx().await;
        let approval = self.registry.approve(&mut tx, by, kind, id, None).await?;
        tx.commit().await?;
        Ok(approval)
    }

    async fn reject(&self, by: &PlatformActor, id: Uuid) -> Result<Approval, Error> {
        let mut tx = self.tx().await;
        let approval = self
            .registry
            .reject(&mut tx, by, Kind::Action, id, "no")
            .await?;
        tx.commit().await?;
        Ok(approval)
    }

    async fn ask_elevation(&self, by: &PlatformActor, minutes: i32) -> Result<Uuid, Error> {
        let mut tx = self.tx().await;
        let approval =
            access_grants::request(&self.registry, &mut tx, by, minutes, "incident").await?;
        tx.commit().await?;
        Ok(approval.id)
    }

    /// `who` gets temporary rights from `owner`.
    async fn elevate(&self, who: &PlatformActor, owner: &PlatformActor) -> AccessGrant {
        let id = self.ask_elevation(who, 60).await.unwrap();
        self.approve(owner, Kind::Access, id).await.unwrap();
        let mut tx = self.tx().await;
        let page = access_grants::list(&mut tx, who, None, None, 10)
            .await
            .unwrap();
        page.items.into_iter().next().unwrap()
    }

    async fn tenant_name(&self) -> String {
        sqlx::query_scalar("SELECT name FROM tenants WHERE id = $1")
            .bind(self.tenant)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    async fn exec(&self, sql: &str) -> Result<u64, sqlx::Error> {
        sqlx::query(AssertSqlSafe(sql.to_owned()))
            .execute(self.db.pool())
            .await
            .map(|r| r.rows_affected())
    }

    /// Let time pass. Only possible with the triggers off.
    async fn shift(&self, table: &str, hours: i32) {
        let columns = if table == "approvals" {
            format!("created_at = created_at - interval '{hours} hours',")
        } else {
            format!("starts_at = starts_at - interval '{hours} hours',")
        };
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER TABLE {table} DISABLE TRIGGER USER;
             UPDATE {table} SET {columns} expires_at = expires_at - interval '{hours} hours';
             ALTER TABLE {table} ENABLE TRIGGER USER;"
        )))
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    async fn cleanup(self) {
        self.app.close().await;
        self.db.cleanup().await;
    }
}

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T, Error>, code: ErrorCode, detail: &str) {
    let e = result.unwrap_err();
    assert_eq!(e.code(), code, "{e}");
    let details = e.details().map(Value::to_string).unwrap_or_default();
    assert!(details.contains(detail), "{details}");
}

#[tokio::test]
async fn an_approved_action_is_carried_out_once_by_a_second_person() {
    let w = World::new().await;
    let asker = w.staff("platform_admin").await;
    let other = w.staff("platform_admin").await;
    let viewer = w.staff("platform_viewer").await;
    let id = w.rename(&asker, "1").await.unwrap();

    refused(
        w.approve(&asker, Kind::Action, id).await,
        ErrorCode::SelfApprovalForbidden,
        "",
    );
    refused(
        w.reject(&asker, id).await,
        ErrorCode::SelfApprovalForbidden,
        "",
    );
    refused(
        w.approve(&viewer, Kind::Action, id).await,
        ErrorCode::Forbidden,
        "",
    );
    // Not a request for temporary rights, and no such request at all.
    refused(
        w.approve(&other, Kind::Access, id).await,
        ErrorCode::NotFound,
        "",
    );
    refused(
        w.approve(&other, Kind::Action, new_uuid()).await,
        ErrorCode::NotFound,
        "",
    );
    assert_eq!(w.tenant_name().await, "T");

    let done = w.approve(&other, Kind::Action, id).await.unwrap();
    assert_eq!(done.status, "approved");
    assert_eq!(done.decided_by.unwrap().id, other.user_id());
    assert_eq!(w.tenant_name().await, "T1");
    refused(
        w.approve(&other, Kind::Action, id).await,
        ErrorCode::ApprovalClosed,
        "approved",
    );
    refused(
        w.reject(&other, id).await,
        ErrorCode::ApprovalClosed,
        "approved",
    );
    assert_eq!(w.tenant_name().await, "T1");
    w.cleanup().await;
}

#[tokio::test]
async fn a_failed_action_undoes_the_approval() {
    let w = World::new().await;
    let asker = w.staff("platform_admin").await;
    let other = w.staff("platform_admin").await;
    let id = w.rename(&asker, "!").await.unwrap();
    refused(
        w.approve(&other, Kind::Action, id).await,
        ErrorCode::ServiceUnavailable,
        "",
    );
    assert_eq!(w.tenant_name().await, "T");
    // Still open, so it can be turned down.
    assert_eq!(w.reject(&other, id).await.unwrap().status, "rejected");
    w.cleanup().await;
}

#[tokio::test]
async fn of_many_decisions_at_once_one_counts() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let a = w.staff("platform_admin").await;
    let b = w.staff("platform_owner").await;
    for round in 1..=10 {
        let before = w.tenant_name().await;
        let id = w.rename(&asker, "x").await.unwrap();
        let (x, y, z, c) = tokio::join!(
            w.approve(&a, Kind::Action, id),
            w.approve(&b, Kind::Action, id),
            w.reject(&b, id),
            async {
                let mut tx = w.tx().await;
                let r = approvals::cancel(&mut tx, &asker, Kind::Action, id).await?;
                tx.commit().await?;
                Ok(r)
            }
        );
        let results = [x, y, z, c];
        let won: Vec<&Approval> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        assert_eq!(won.len(), 1, "round {round}: {results:?}");
        for e in results.iter().filter_map(|r| r.as_ref().err()) {
            assert_eq!(e.code(), ErrorCode::ApprovalClosed, "{e}");
        }
        let expected = if won[0].status == "approved" { "x" } else { "" };
        assert_eq!(w.tenant_name().await, before + expected, "round {round}");
    }
    w.cleanup().await;
}

#[tokio::test]
async fn both_people_need_their_rights_at_the_approval() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let other = w.staff("platform_admin").await;
    let id = w.rename(&asker, "1").await.unwrap();
    let demote = |who: &PlatformActor| {
        format!(
            "DELETE FROM platform_memberships WHERE user_id = '{}'",
            who.user_id()
        )
    };
    // `other` was authenticated before losing the role.
    w.exec(&demote(&other)).await.unwrap();
    refused(
        w.approve(&other, Kind::Action, id).await,
        ErrorCode::Forbidden,
        "",
    );
    w.join(other.user_id(), "platform_admin").await;
    w.exec(&demote(&asker)).await.unwrap();
    refused(
        w.approve(&other, Kind::Action, id).await,
        ErrorCode::Conflict,
        "requester_not_allowed",
    );
    w.join(asker.user_id(), "platform_viewer").await;
    w.exec(&format!(
        "UPDATE users SET status = 'disabled' WHERE id = '{}'",
        asker.user_id()
    ))
    .await
    .unwrap();
    refused(
        w.approve(&other, Kind::Action, id).await,
        ErrorCode::Conflict,
        "requester_not_allowed",
    );
    assert_eq!(w.tenant_name().await, "T");
    w.cleanup().await;
}

#[tokio::test]
async fn overdue_requests_cannot_be_approved_and_are_closed() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let other = w.staff("platform_admin").await;
    let id = w.rename(&asker, "1").await.unwrap();
    let access = w.ask_elevation(&asker, 60).await.unwrap();
    assert_eq!(expire_due(&w.app).await.unwrap(), 0);
    w.shift("approvals", 25).await;
    refused(
        w.approve(&other, Kind::Action, id).await,
        ErrorCode::ApprovalClosed,
        "expired",
    );
    // Shown as expired before anything was written.
    let mut tx = w.tx().await;
    for (status, found) in [(Status::Expired, 1), (Status::Pending, 0)] {
        let page = w
            .registry
            .list(&mut tx, &asker, Kind::Action, Some(status), None, 10)
            .await
            .unwrap();
        assert_eq!(page.items.len(), found);
    }
    drop(tx);
    // The old request stands in the way of a new one until it is closed.
    refused(
        w.ask_elevation(&asker, 60).await,
        ErrorCode::Conflict,
        "already_requested",
    );
    assert_eq!(expire_due(&w.app).await.unwrap(), 2);
    assert_eq!(expire_due(&w.app).await.unwrap(), 0);
    w.ask_elevation(&asker, 60).await.unwrap();
    let logged: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, resource_id FROM audit_logs WHERE actor_type = 'system' ORDER BY action",
    )
    .fetch_all(w.db.pool())
    .await
    .unwrap();
    let expected = [
        ("access_request.expired", Kind::Access.display_id(access)),
        ("approval.expired", Kind::Action.display_id(id)),
    ];
    assert_eq!(logged, expected.map(|(a, r)| (a.to_owned(), r)));
    w.cleanup().await;
}

/// A payload that the current version would read differently is not executed.
#[tokio::test]
async fn what_the_approver_saw_is_what_is_executed() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let other = w.staff("platform_admin").await;
    for payload in [
        json!({"tenant_id": w.tenant, "name": "1"}),
        json!({"tenant_id": w.tenant, "name": "1", "note": "", "unknown": true}),
        json!({"name": 5}),
    ] {
        let id = new_uuid();
        sqlx::query(
            "INSERT INTO approvals (id, action, payload, reason, requested_by, expires_at)
             VALUES ($1, 'test.rename_tenant', $2, 'x', $3, now() + interval '1 hour')",
        )
        .bind(id)
        .bind(payload)
        .bind(asker.user_id())
        .execute(w.db.pool())
        .await
        .unwrap();
        refused(
            w.approve(&other, Kind::Action, id).await,
            ErrorCode::Conflict,
            "payload_outdated",
        );
    }
    assert_eq!(w.tenant_name().await, "T");
    w.cleanup().await;
}

#[tokio::test]
async fn an_action_that_is_gone_can_only_be_rejected_by_an_owner() {
    let mut w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let admin = w.staff("platform_admin").await;
    let owner = w.staff("platform_owner").await;
    let id = w.rename(&asker, "1").await.unwrap();
    w.registry = ApprovalRegistry::new();
    assert_eq!(
        w.rename(&asker, "1").await.unwrap_err().code(),
        ErrorCode::InternalError
    );
    refused(w.reject(&admin, id).await, ErrorCode::Forbidden, "");
    refused(
        w.approve(&owner, Kind::Action, id).await,
        ErrorCode::Conflict,
        "unknown_action",
    );
    w.reject(&owner, id).await.unwrap();
    w.cleanup().await;
}

/// Without any help of the application, and as a superuser.
#[tokio::test]
async fn the_database_refuses_what_must_never_happen() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let owner = w.staff("platform_owner").await;
    let (me, them) = (asker.user_id(), owner.user_id());
    let id = w.rename(&asker, "1").await.unwrap();
    let approve = |by: Uuid| {
        format!(
            "UPDATE approvals SET status = 'approved', approved_by = '{by}', decided_at = now()
             WHERE id = '{id}'"
        )
    };
    let fails = async |sql: String| {
        w.exec(&sql).await.expect_err(&sql);
    };
    fails(approve(me)).await;
    fails(format!(
        "UPDATE approvals SET status = 'approved', decided_at = now() WHERE id = '{id}'"
    ))
    .await;
    for change in [
        "payload = '{}'",
        "action = 'other'",
        "reason = 'other'",
        "expires_at = expires_at + interval '1 minute'",
        "tenant_id = (SELECT id FROM tenants)",
    ] {
        fails(format!("UPDATE approvals SET {change} WHERE id = '{id}'")).await;
    }
    fails(format!(
        "UPDATE approvals SET requested_by = '{them}' WHERE id = '{id}'"
    ))
    .await;
    fails(format!(
        "INSERT INTO approvals (id, action, payload, reason, requested_by, status, approved_by,
                                decided_at, expires_at)
         VALUES (gen_random_uuid(), 'x', '{{}}', 'x', '{me}', 'approved', '{them}', now(),
                 now() + interval '1 hour')"
    ))
    .await;
    // No grant without an approved request for it.
    let grant = |request: Uuid, user: Uuid, by: Uuid, role: &str, hours: &str| {
        format!(
            "INSERT INTO access_grants (id, approval_id, user_id, role, reason, granted_by,
                                        starts_at, expires_at)
             VALUES (gen_random_uuid(), '{request}', '{user}', '{role}', 'x', '{by}', now(),
                     now() + interval '{hours}')"
        )
    };
    let request = w.ask_elevation(&asker, 60).await.unwrap();
    fails(grant(request, me, them, "platform_admin", "1 hour")).await;
    assert_eq!(w.exec(&approve(them)).await.unwrap(), 1);
    fails(grant(id, me, them, "platform_admin", "1 hour")).await;
    // Decided once.
    fails(format!(
        "UPDATE approvals SET status = 'pending', approved_by = NULL, decided_at = NULL
         WHERE id = '{id}'"
    ))
    .await;
    fails(approve(new_uuid())).await;

    w.approve(&owner, Kind::Access, request).await.unwrap();
    fails(grant(request, me, them, "platform_admin", "1 hour")).await;
    w.exec("DELETE FROM access_grants").await.unwrap();
    fails(grant(request, me, them, "platform_owner", "1 hour")).await;
    fails(grant(request, me, them, "platform_admin", "241 minutes")).await;
    fails(grant(request, me, me, "platform_admin", "1 hour")).await;
    fails(grant(request, them, them, "platform_admin", "1 hour")).await;
    w.exec(&grant(request, me, them, "platform_admin", "4 hours"))
        .await
        .unwrap();
    fails("UPDATE access_grants SET expires_at = expires_at - interval '1 minute'".into()).await;
    w.exec("UPDATE access_grants SET revoked_at = now()")
        .await
        .unwrap();
    fails("UPDATE access_grants SET revoked_at = NULL".into()).await;
    w.cleanup().await;
}

/// Deleting the account of an approver keeps the request and its grant.
#[tokio::test]
async fn accounts_can_be_deleted() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let owner = w.staff("platform_owner").await;
    w.elevate(&asker, &owner).await;
    let delete = |who: &PlatformActor| format!("DELETE FROM users WHERE id = '{}'", who.user_id());
    w.exec(&delete(&owner)).await.unwrap();
    assert!(w.is_admin(&asker).await);
    w.exec(&delete(&asker)).await.unwrap();
    assert!(w.actor(asker.user_id()).await.is_none());
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM approvals) + (SELECT count(*) FROM access_grants)",
    )
    .fetch_one(w.db.pool())
    .await
    .unwrap();
    assert_eq!(left, 0);
    w.cleanup().await;
}

#[tokio::test]
async fn temporary_rights_work_and_end() {
    let w = World::new().await;
    let staff = w.staff("platform_support").await;
    let owner = w.staff("platform_owner").await;
    let other_owner = w.staff("platform_owner").await;
    assert!(!w.is_admin(&staff).await);

    // Only within the limits, and not for somebody who has the role.
    for minutes in [14, 241, -60] {
        refused(
            w.ask_elevation(&staff, minutes).await,
            ErrorCode::ValidationError,
            "duration_minutes",
        );
    }
    refused(
        w.ask_elevation(&owner, 60).await,
        ErrorCode::Conflict,
        "already_has_role",
    );

    let grant = w.elevate(&staff, &owner).await;
    assert_eq!(grant.status, "active");
    assert_eq!(grant.expires_at - grant.starts_at, time::Duration::hours(1));
    assert!(w.is_admin(&staff).await);

    // They do not lead to more: nobody else gets rights from it, and it is not prolonged.
    let elevated = w.actor(staff.user_id()).await.unwrap();
    assert!(
        !elevated
            .permissions()
            .contains(&Permission::PlatformAccessManage)
    );
    let viewer = w.staff("platform_viewer").await;
    let wish = w.ask_elevation(&viewer, 60).await.unwrap();
    refused(
        w.approve(&elevated, Kind::Access, wish).await,
        ErrorCode::Forbidden,
        "",
    );
    refused(
        w.ask_elevation(&elevated, 240).await,
        ErrorCode::Conflict,
        "already_elevated",
    );
    let own = w.rename(&elevated, "1").await.unwrap();
    refused(
        w.approve(&elevated, Kind::Action, own).await,
        ErrorCode::SelfApprovalForbidden,
        "",
    );

    // By itself.
    w.shift("access_grants", 2).await;
    assert!(!w.is_admin(&staff).await);

    // By an owner, or by the holder; not by others, and not twice.
    for revoker in [&other_owner, &staff] {
        let grant = w.elevate(&staff, &owner).await;
        assert!(w.is_admin(&staff).await);
        let mut tx = w.tx().await;
        refused(
            access_grants::revoke(&mut tx, &viewer, grant.id, None).await,
            ErrorCode::NotFound,
            "",
        );
        let ended = access_grants::revoke(&mut tx, revoker, grant.id, Some("done"))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(ended.status, "revoked");
        assert_eq!(ended.revoked_by.unwrap().id, revoker.user_id());
        assert!(!w.is_admin(&staff).await);
        let mut tx = w.tx().await;
        refused(
            access_grants::revoke(&mut tx, revoker, grant.id, None).await,
            ErrorCode::Conflict,
            "already_ended",
        );
    }
    w.cleanup().await;
}

#[tokio::test]
async fn temporary_rights_never_outlive_the_membership_or_the_account() {
    let w = World::new().await;
    let staff = w.staff("platform_support").await;
    let owner = w.staff("platform_owner").await;
    let id = staff.user_id();
    w.elevate(&staff, &owner).await;
    w.exec(&format!(
        "DELETE FROM platform_memberships WHERE user_id = '{id}'"
    ))
    .await
    .unwrap();
    assert!(w.actor(id).await.is_none());
    w.join(id, "platform_support").await;
    assert!(!w.is_admin(&staff).await, "it must not come back");

    w.elevate(&staff, &owner).await;
    for status in ["disabled", "active"] {
        w.exec(&format!(
            "UPDATE users SET status = '{status}' WHERE id = '{id}'"
        ))
        .await
        .unwrap();
        let mut tx = w.tx().await;
        refused(
            staff
                .require(&mut tx, Permission::PlatformTenantManage)
                .await,
            ErrorCode::Forbidden,
            "",
        );
    }
    w.cleanup().await;
}

/// An action that started under a grant finishes before the grant ends; one that starts while it
/// is being ended is refused.
#[tokio::test]
async fn revoking_waits_for_what_is_running_and_stops_the_rest() {
    let w = World::new().await;
    let staff = w.staff("platform_support").await;
    let owner = w.staff("platform_owner").await;
    let grant = w.elevate(&staff, &owner).await;
    let mut running = w.tx().await;
    staff
        .require(&mut running, Permission::PlatformTenantManage)
        .await
        .unwrap();
    let mut revoke = Box::pin(async {
        let mut tx = w.tx().await;
        access_grants::revoke(&mut tx, &owner, grant.id, None)
            .await
            .unwrap();
        // Somebody checks before the commit.
        let late = tokio::spawn({
            let (app, staff) = (w.app.clone(), staff.clone());
            async move {
                let mut tx = platform_tx(&app, PlatformAccess::SessionResolution)
                    .await
                    .unwrap();
                staff
                    .require(&mut tx, Permission::PlatformTenantManage)
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!late.is_finished());
        tx.commit().await.unwrap();
        refused(late.await.unwrap(), ErrorCode::Forbidden, "");
    });
    tokio::select! {
        () = &mut revoke => panic!("did not wait"),
        () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
    }
    running.commit().await.unwrap();
    revoke.await;
    w.cleanup().await;
}

#[tokio::test]
async fn lists_show_what_concerns_the_person() {
    let w = World::new().await;
    let asker = w.staff("platform_viewer").await;
    let bystander = w.staff("platform_support").await;
    let admin = w.staff("platform_admin").await;
    let owner = w.staff("platform_owner").await;
    let mut ids = Vec::new();
    for name in ["1", "2", "3"] {
        ids.push(w.rename(&asker, name).await.unwrap());
    }
    w.ask_elevation(&asker, 60).await.unwrap();
    let mut tx = w.tx().await;
    for (who, actions, access) in [
        (&asker, 3, 1),
        (&bystander, 0, 0),
        (&admin, 3, 0),
        (&owner, 3, 1),
    ] {
        for (kind, expected) in [(Kind::Action, actions), (Kind::Access, access)] {
            let page = w
                .registry
                .list(&mut tx, who, kind, None, None, 10)
                .await
                .unwrap();
            assert_eq!(page.items.len(), expected, "{:?} {kind:?}", who.roles());
            for a in &page.items {
                assert_eq!(Kind::of(&a.action), kind);
                assert_eq!(
                    w.registry.can_decide(who, a),
                    who.user_id() != asker.user_id()
                );
            }
        }
    }
    let first = w
        .registry
        .list(&mut tx, &admin, Kind::Action, None, None, 2)
        .await
        .unwrap();
    let seen: Vec<Uuid> = first.items.iter().map(|a| a.id).collect();
    assert_eq!(seen, [ids[2], ids[1]]);
    let rest = w
        .registry
        .list(&mut tx, &admin, Kind::Action, None, first.next, 2)
        .await
        .unwrap();
    assert_eq!(rest.items[0].id, ids[0]);
    assert!(rest.next.is_none());
    assert_eq!(rest.items[0].payload["name"], "1");
    drop(tx);
    w.cleanup().await;
}

#[tokio::test]
async fn nothing_is_visible_without_platform_access() {
    let w = World::new().await;
    let staff = w.staff("platform_support").await;
    let owner = w.staff("platform_owner").await;
    w.elevate(&staff, &owner).await;
    let mut tx = user_tx(&w.app, staff.user_id()).await.unwrap();
    for sql in [
        "SELECT count(*) FROM approvals",
        "SELECT count(*) FROM access_grants",
    ] {
        let n: i64 = sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(n, 0, "{sql}");
    }
    let changed = sqlx::query("UPDATE access_grants SET revoked_at = now()")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 0);
    drop(tx);
    assert!(w.is_admin(&staff).await);
    w.cleanup().await;
}

#[test]
fn the_built_in_action_is_the_one_of_the_migrations() {
    for file in [
        include_str!("../../../migrations/20270102000110_approvals.sql"),
        include_str!("../../../migrations/20270102000120_access_grants.sql"),
    ] {
        assert!(file.contains(&format!("'{}'", Elevation::NAME)));
    }
}
