//! Requests that need a second person, and temporary platform rights, over HTTP. The action that
//! is approved exists only here.

mod common;

use common::{Client, Fixture, Reply, ten, usr};
use rustwa_api::AppState;
use rustwa_core::{Error, IdPrefix, new_uuid};
use rustwa_tenancy::approvals::{Approval, ApprovalAction, ApprovalRegistry, Kind};
use rustwa_tenancy::{Permission, PlatformAccess, PlatformActor, PlatformTx, db_err, platform_tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct Rename {
    tenant_id: Uuid,
    name: String,
}

struct RenameTenant;

impl ApprovalAction for RenameTenant {
    const NAME: &'static str = "test.rename_tenant";
    const REQUEST: Permission = Permission::PlatformTenantManage;
    const APPROVE: Permission = Permission::PlatformTenantManage;
    type Payload = Rename;

    async fn execute(
        &self,
        tx: &mut PlatformTx,
        _: &Approval,
        payload: Rename,
    ) -> Result<(), Error> {
        sqlx::query("UPDATE tenants SET name = $2 WHERE id = $1")
            .bind(payload.tenant_id)
            .bind(payload.name)
            .execute(&mut **tx)
            .await
            .map(drop)
            .map_err(db_err)
    }
}

struct World {
    f: Fixture,
    state: AppState,
}

impl World {
    async fn new() -> Self {
        let mut f = Fixture::ready().await;
        let registry = ApprovalRegistry::new().with(RenameTenant);
        let state = f.state.clone().with_approvals(registry);
        f.app = rustwa_api::router(state.clone());
        Self { f, state }
    }

    async fn staff(&self, name: &str, role: &str) -> (Uuid, Client) {
        let email = format!("{name}@example.com");
        let user = self.f.user(&email).await;
        self.f.platform(user, role).await;
        (user, self.f.login_step_up(&email).await)
    }

    /// A request like a handler makes it.
    async fn rename(&self, by: Uuid, tenant: Uuid) -> String {
        let state = &self.state;
        let mut tx = platform_tx(state.pool(), PlatformAccess::SessionResolution)
            .await
            .unwrap();
        let actor = PlatformActor::load(&mut tx, by).await.unwrap().unwrap();
        let payload = Rename {
            tenant_id: tenant,
            name: "New".into(),
        };
        let approval = state
            .approvals()
            .request::<RenameTenant>(&mut tx, &actor, &payload, "typo")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        Kind::Action.display_id(approval.id)
    }

    async fn logged(&self, action: &str) -> Vec<(Option<String>, Option<String>, Value)> {
        sqlx::query_as(
            "SELECT actor_id, reason, metadata FROM audit_logs
             WHERE action = $1 AND tenant_id IS NULL ORDER BY chain_seq",
        )
        .bind(action)
        .fetch_all(self.f.sql())
        .await
        .unwrap()
    }
}

const REQUESTS: &str = "/admin/v1/access-requests";
const GRANTS: &str = "/admin/v1/access-grants";

async fn ask(c: &mut Client, minutes: i64) -> Reply {
    c.post(
        REQUESTS,
        json!({"duration_minutes": minutes, "reason": "incident 7"}),
    )
    .await
}

async fn end(c: &mut Client, base: &str, id: &str, how: &str, body: Value) -> Reply {
    c.post(&format!("{base}/{id}/{how}"), body).await
}

#[tokio::test]
async fn an_action_is_listed_approved_and_logged() {
    let w = World::new().await;
    let t = w.f.tenant("alpha").await;
    let (asker, mut a) = w.staff("a", "platform_admin").await;
    let (approver, mut b) = w.staff("b", "platform_admin").await;
    let (_, mut viewer) = w.staff("v", "platform_viewer").await;
    let base = "/admin/v1/approvals";
    let id = w.rename(asker, t).await;

    let seen = b.get(&format!("{base}?status=pending")).await.ok();
    let item = &seen[0];
    assert_eq!(item["id"], id);
    assert_eq!(item["action"], "test.rename_tenant");
    assert_eq!(item["payload"], json!({"tenant_id": t, "name": "New"}));
    assert_eq!(item["requested_by"]["id"], usr(asker));
    assert_eq!(item["requested_by"]["email"], "a@example.com");
    assert_eq!(
        (&item["can_decide"], &item["can_cancel"]),
        (&json!(true), &json!(false))
    );
    let own = a.get(base).await.ok();
    assert_eq!(
        (&own[0]["can_decide"], &own[0]["can_cancel"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(viewer.get(base).await.ok(), json!([]));
    b.get(&format!("{base}?status=open"))
        .await
        .err(422, "VALIDATION_ERROR");

    end(&mut a, base, &id, "approve", json!({}))
        .await
        .err(403, "SELF_APPROVAL_FORBIDDEN");
    end(&mut viewer, base, &id, "cancel", json!({}))
        .await
        .err(404, "NOT_FOUND");
    for (body, problem) in [
        (json!({}), "reason"),
        (json!({"reason": " "}), "required"),
        (json!({"reason": "a\nb"}), "invalid"),
    ] {
        let d = end(&mut b, base, &id, "reject", body)
            .await
            .err(422, "VALIDATION_ERROR");
        assert!(d.to_string().contains(problem), "{d}");
    }
    // The routes for temporary rights do not know it, whatever the prefix.
    let as_access = id.replace("apr_", "arq_");
    let (_, mut owner) = w.staff("o", "platform_owner").await;
    end(&mut owner, REQUESTS, &as_access, "approve", json!({}))
        .await
        .err(404, "NOT_FOUND");

    let done = end(&mut b, base, &id, "approve", json!({"reason": "checked"}))
        .await
        .ok();
    assert_eq!(done["status"], "approved");
    assert_eq!(done["decided_by"]["id"], usr(approver));
    assert_eq!(done["decision_reason"], "checked");
    assert_eq!(done["can_decide"], false);
    let tenant = b.get(&format!("/admin/v1/tenants/{}", ten(t))).await.ok();
    assert_eq!(tenant["name"], "New");
    let d = end(&mut b, base, &id, "reject", json!({"reason": "late"}))
        .await
        .err(409, "APPROVAL_CLOSED");
    assert_eq!(d, json!({"status": "approved"}));

    let second = w.rename(asker, t).await;
    end(&mut b, base, &second, "reject", json!({"reason": "no"}))
        .await
        .ok();
    let third = w.rename(asker, t).await;
    let withdrawn = end(&mut a, base, &third, "cancel", json!({})).await.ok();
    assert_eq!(withdrawn["status"], "cancelled");
    assert_eq!(withdrawn["decided_by"], Value::Null);

    for (action, actor, reason) in [
        ("approval.approved", approver, Some("checked")),
        ("approval.rejected", approver, Some("no")),
        ("approval.cancelled", asker, None),
    ] {
        let log = w.logged(action).await;
        assert_eq!(log.len(), 1, "{action}");
        assert_eq!(log[0].0, Some(usr(actor)));
        assert_eq!(log[0].1.as_deref(), reason);
        assert_eq!(log[0].2["action"], "test.rename_tenant");
        assert_eq!(log[0].2["payload"]["name"], "New");
        assert_eq!(log[0].2["requested_by"], usr(asker));
    }
    w.f.cleanup().await;
}

/// Two approvers press the button at the same moment.
#[tokio::test]
async fn two_approvers_at_once() {
    let w = World::new().await;
    let t = w.f.tenant("alpha").await;
    let (asker, _) = w.staff("a", "platform_admin").await;
    let (_, b) = w.staff("b", "platform_admin").await;
    let (_, c) = w.staff("c", "platform_owner").await;
    for _ in 0..5 {
        let id = w.rename(asker, t).await;
        let approve = |mut client: Client| {
            let id = id.clone();
            async move {
                end(
                    &mut client,
                    "/admin/v1/approvals",
                    &id,
                    "approve",
                    json!({}),
                )
                .await
            }
        };
        let (x, y) = tokio::join!(approve(b.clone()), approve(c.clone()));
        let mut codes = [x.code().to_owned(), y.code().to_owned()];
        codes.sort();
        assert_eq!(codes, ["APPROVAL_CLOSED", "OK"]);
    }
    assert_eq!(w.logged("approval.approved").await.len(), 5);
    w.f.cleanup().await;
}

#[tokio::test]
async fn temporary_rights_from_request_to_revocation() {
    let w = World::new().await;
    let t = w.f.tenant("alpha").await;
    let (staff, mut s) = w.staff("s", "platform_support").await;
    let (owner, mut o) = w.staff("o", "platform_owner").await;
    let (_, mut admin) = w.staff("a", "platform_admin").await;
    let (_, mut viewer) = w.staff("v", "platform_viewer").await;
    let suspend = format!("/admin/v1/tenants/{}/suspend", ten(t));
    let reason = json!({"reason": "abuse"});
    s.post(&suspend, reason.clone()).await.err(403, "FORBIDDEN");

    ask(&mut s, 241).await.err(422, "VALIDATION_ERROR");
    s.post(REQUESTS, json!({"duration_minutes": 60, "reason": ""}))
        .await
        .err(422, "VALIDATION_ERROR");
    for who in [&mut o, &mut admin] {
        let d = ask(who, 60).await.err(409, "CONFLICT");
        assert_eq!(d["reason"], "already_has_role");
    }
    let reply = ask(&mut s, 60).await;
    assert_eq!(reply.status.as_u16(), 201);
    let request = reply.ok();
    let id = request["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("arq_"));
    assert_eq!(
        request["payload"],
        json!({"role": "platform_admin", "duration_minutes": 60})
    );
    let d = ask(&mut s, 60).await.err(409, "CONFLICT");
    assert_eq!(d["reason"], "already_requested");

    // Only owners decide, and only owners see requests of others.
    assert_eq!(admin.get(REQUESTS).await.ok(), json!([]));
    end(&mut admin, REQUESTS, &id, "approve", json!({}))
        .await
        .err(403, "FORBIDDEN");
    let as_action = id.replace("arq_", "apr_");
    for who in [&mut admin, &mut o] {
        end(who, "/admin/v1/approvals", &as_action, "approve", json!({}))
            .await
            .err(404, "NOT_FOUND");
    }
    assert_eq!(o.get("/admin/v1/approvals").await.ok(), json!([]));
    assert_eq!(o.get(REQUESTS).await.ok()[0]["can_decide"], true);
    end(&mut o, REQUESTS, &id, "approve", json!({})).await.ok();

    // The session that was there before has the rights now.
    let me = s.get("/v1/auth/me").await.ok();
    assert_eq!(
        me["platform_roles"],
        json!(["platform_admin", "platform_support"])
    );
    s.post(&suspend, reason.clone()).await.ok();
    let grants = s.get(&format!("{GRANTS}?status=active")).await.ok();
    let grant = grants[0].clone();
    assert_eq!(grant["request_id"], id);
    assert_eq!(grant["user"]["id"], usr(staff));
    assert_eq!(grant["granted_by"]["id"], usr(owner));
    let d = ask(&mut s, 240).await.err(409, "CONFLICT");
    assert_eq!(d["reason"], "already_elevated");

    // It gives no say about temporary rights.
    let wish = ask(&mut viewer, 15).await.ok();
    let wish = wish["id"].as_str().unwrap();
    for how in ["approve", "reject"] {
        end(&mut s, REQUESTS, wish, how, json!({"reason": "x"}))
            .await
            .err(403, "FORBIDDEN");
    }
    let grant_id = grant["id"].as_str().unwrap();
    for who in [&mut admin, &mut viewer] {
        assert_eq!(who.get(GRANTS).await.ok(), json!([]));
        end(who, GRANTS, grant_id, "revoke", json!({}))
            .await
            .err(404, "NOT_FOUND");
    }

    let ended = end(
        &mut o,
        GRANTS,
        grant_id,
        "revoke",
        json!({"reason": "over"}),
    )
    .await
    .ok();
    assert_eq!(ended["status"], "revoked");
    assert_eq!(ended["revoked_by"]["id"], usr(owner));
    s.post(&suspend, reason).await.err(403, "FORBIDDEN");
    let me = s.get("/v1/auth/me").await.ok();
    assert_eq!(me["platform_roles"], json!(["platform_support"]));
    let d = end(&mut o, GRANTS, grant_id, "revoke", json!({}))
        .await
        .err(409, "CONFLICT");
    assert_eq!(d["reason"], "already_ended");

    for (action, actor) in [
        ("access_request.requested", staff),
        ("access_request.approved", owner),
        ("access_grant.revoked", owner),
    ] {
        let log = w.logged(action).await;
        assert_eq!(log[0].0, Some(usr(actor)), "{action}");
    }
    assert_eq!(
        w.logged("access_grant.revoked").await[0].1.as_deref(),
        Some("over")
    );
    w.f.cleanup().await;
}

/// The right is checked again inside the transaction of an action that overlaps the revocation.
#[tokio::test]
async fn a_revocation_overtakes_a_request_in_progress() {
    let w = World::new().await;
    let t = w.f.tenant("alpha").await;
    let (_, mut s) = w.staff("s", "platform_support").await;
    let (_, mut o) = w.staff("o", "platform_owner").await;
    let id = ask(&mut s, 60).await.ok()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    end(&mut o, REQUESTS, &id, "approve", json!({})).await.ok();
    let reply =
        w.f.overtaken_by(
            "UPDATE access_grants SET revoked_at = now()",
            s,
            http::Method::POST,
            &format!("/admin/v1/tenants/{}/suspend", ten(t)),
            Some(json!({"reason": "abuse"})),
        )
        .await;
    reply.err(403, "FORBIDDEN");
    w.f.cleanup().await;
}

#[tokio::test]
async fn changes_need_a_passkey_and_a_recent_confirmation() {
    let w = World::new().await;
    let (_, mut s) = w.staff("s", "platform_support").await;
    let (_, mut o) = w.staff("o", "platform_owner").await;
    let id = ask(&mut s, 60).await.ok()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let grant = common::ref_id(IdPrefix::AccessGrant, new_uuid());
    let approval = common::ref_id(IdPrefix::Approval, new_uuid());
    let changes = [
        REQUESTS.to_owned(),
        format!("{REQUESTS}/{id}/approve"),
        format!("{REQUESTS}/{id}/reject"),
        format!("{REQUESTS}/{id}/cancel"),
        format!("{GRANTS}/{grant}/revoke"),
        format!("/admin/v1/approvals/{approval}/approve"),
        format!("/admin/v1/approvals/{approval}/reject"),
        format!("/admin/v1/approvals/{approval}/cancel"),
    ];
    w.f.exec(
        "UPDATE user_sessions SET step_up_expires_at = NULL WHERE $1::uuid IS NOT NULL",
        new_uuid(),
    )
    .await;
    for uri in &changes {
        o.post(uri, json!({})).await.err(403, "STEP_UP_REQUIRED");
    }
    w.f.exec(
        "UPDATE user_sessions SET mfa_method = 'totp' WHERE $1::uuid IS NOT NULL",
        new_uuid(),
    )
    .await;
    for uri in &changes {
        o.post(uri, json!({})).await.err(403, "PASSKEY_REQUIRED");
    }
    for uri in [REQUESTS, GRANTS, "/admin/v1/approvals"] {
        o.get(uri).await.err(403, "PASSKEY_REQUIRED");
    }
    w.f.cleanup().await;
}

/// An instance with one owner keeps everything it could do. What needs a second person waits.
#[tokio::test]
async fn a_lone_owner_keeps_working_and_cannot_approve_alone() {
    let w = World::new().await;
    let t = w.f.tenant("alpha").await;
    let (owner, mut o) = w.staff("o", "platform_owner").await;
    for how in ["suspend", "reactivate"] {
        let uri = format!("/admin/v1/tenants/{}/{how}", ten(t));
        o.post(&uri, json!({"reason": "x"})).await.ok();
    }
    let quotas = format!("/admin/v1/tenants/{}/quotas", ten(t));
    o.patch(&quotas, json!({"set": {"max_users": 5}, "reason": "x"}))
        .await
        .ok();
    let id = w.rename(owner, t).await;
    for (how, body) in [("approve", json!({})), ("reject", json!({"reason": "x"}))] {
        end(&mut o, "/admin/v1/approvals", &id, how, body)
            .await
            .err(403, "SELF_APPROVAL_FORBIDDEN");
    }
    end(&mut o, "/admin/v1/approvals", &id, "cancel", json!({}))
        .await
        .ok();
    w.f.cleanup().await;
}
