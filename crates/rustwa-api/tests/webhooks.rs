//! Webhooks over the API: who may do what, what is stored, and what never leaves.

mod common;

use common::{Client, Fixture, PASSWORD, ref_id, ten, usr};
use http::Method;
use rustwa_config::{Config, Environment};
use rustwa_core::{IdPrefix, new_uuid};
use rustwa_provider::{ProviderRegistry, StaticSwitch};
use rustwa_storage::test_support::APP_ROLE;
use serde_json::{Value, json};
use uuid::Uuid;

const URL: &str = "https://hooks.example.com/rustwa?token=t0ps3cret";

struct World {
    f: Fixture,
    tenant: Uuid,
    owner: Client,
}

impl World {
    async fn new() -> Self {
        Self::with_config(Config::default()).await
    }

    async fn with_config(config: Config) -> Self {
        let f = Fixture::with_config(config).await;
        f.finish_setup().await;
        let tenant = f.tenant("alpha").await;
        f.member(tenant, "owner@example.com", "owner").await;
        let owner = f.login_step_up("owner@example.com").await;
        Self { f, tenant, owner }
    }

    async fn api_key(&mut self, permissions: &[&str]) -> Client {
        let body = json!({"name": "k", "permissions": permissions});
        let created = self.owner.post("/v1/api-keys", body).await.ok();
        self.f.client().bearer(created["secret"].as_str().unwrap())
    }

    /// Returns the path of the webhook.
    async fn webhook(&mut self, events: &[&str]) -> String {
        let body = json!({"url": URL, "events": events});
        let created = self.owner.post("/v1/webhooks", body).await.ok();
        path(&created["webhook"])
    }
}

fn path(webhook: &Value) -> String {
    format!("/v1/webhooks/{}", webhook["id"].as_str().unwrap())
}

#[tokio::test]
async fn life_of_a_webhook() {
    let mut w = World::new().await;
    let created = w
        .owner
        .post(
            "/v1/webhooks",
            json!({"url": URL, "description": " CRM ", "events": ["session.created", "message.received"]}),
        )
        .await;
    assert_eq!(created.status.as_u16(), 201);
    let created = created.ok();
    let secret = created["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("whsec_") && secret.len() == 70);
    let hook = &created["webhook"];
    assert!(hook["id"].as_str().unwrap().starts_with("whk_"));
    assert_eq!(hook["url"], URL);
    assert_eq!(hook["description"], "CRM");
    assert_eq!(
        hook["events"],
        json!(["message.received", "session.created"])
    );
    assert_eq!(hook["enabled"], true);
    assert!(hook["disabled_reason"].is_null() && hook["failing_since"].is_null());
    assert_eq!(hook["secret_hint"], secret[66..]);
    let path = path(hook);

    let shown = w.owner.get(&path).await.ok();
    assert_eq!(&shown, hook);
    let list = w.owner.get("/v1/webhooks").await;
    assert!(!list.body.to_string().contains(&secret));
    assert_eq!(list.ok()[0], shown);

    // Only what is named changes.
    let off = w.owner.patch(&path, json!({"enabled": false})).await.ok();
    assert_eq!(
        (&off["enabled"], &off["disabled_reason"]),
        (&json!(false), &json!("user"))
    );
    assert_eq!(off["description"], "CRM");
    let on = json!({"enabled": true, "description": null, "events": ["*"]});
    let on = w.owner.patch(&path, on).await.ok();
    assert!(on["disabled_reason"].is_null() && on["description"].is_null());
    assert_eq!(on["events"], json!(["*"]));

    let rotated = w
        .owner
        .post(&format!("{path}/rotate-secret"), json!({}))
        .await
        .ok();
    assert_ne!(rotated["secret"], secret.as_str());
    assert!(rotated["webhook"]["previous_secret_expires_at"].is_string());
    w.owner
        .post(
            &format!("{path}/rotate-secret"),
            json!({"overlap_seconds": 604_801}),
        )
        .await
        .err(422, "VALIDATION_ERROR");

    w.owner.delete(&path).await.ok();
    w.owner.get(&path).await.err(404, "NOT_FOUND");

    // The audit log knows the host, neither the token in the address nor a secret.
    let log: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, metadata::text FROM audit_logs WHERE resource_type = 'webhook'
         ORDER BY chain_seq",
    )
    .fetch_all(w.f.sql())
    .await
    .unwrap();
    let actions: Vec<&str> = log.iter().map(|l| l.0.as_str()).collect();
    assert_eq!(
        actions,
        [
            "webhook.created",
            "webhook.updated",
            "webhook.updated",
            "webhook.secret_rotated",
            "webhook.deleted"
        ]
    );
    assert!(log[0].1.contains("hooks.example.com"));
    for (_, metadata) in &log {
        assert!(
            !metadata.contains("t0ps3cret") && !metadata.contains("whsec_"),
            "{metadata}"
        );
    }
    w.f.cleanup().await;
}

#[tokio::test]
async fn input_is_validated() {
    let mut w = World::with_config(Config {
        webhook_allow_http: Some(false),
        ..Config::default()
    })
    .await;
    for (url, reason) in [
        ("http://example.com/", "https_required"),
        ("nonsense", "invalid"),
        ("https://user:pw@example.com/", "credentials_not_allowed"),
        ("https://127.0.0.1/", "address_not_allowed"),
        ("https://0x7f.1/", "address_not_allowed"),
        ("https://[::ffff:10.0.0.1]/", "address_not_allowed"),
        ("https://169.254.169.254/latest", "address_not_allowed"),
    ] {
        let body = json!({"url": url, "events": ["*"]});
        let details = w
            .owner
            .post("/v1/webhooks", body)
            .await
            .err(422, "VALIDATION_ERROR");
        assert_eq!(details["url"], reason, "{url}");
    }
    for events in [json!([]), json!(["nope"]), json!(["*", "session.created"])] {
        let body = json!({"url": URL, "events": events});
        let details = w
            .owner
            .post("/v1/webhooks", body)
            .await
            .err(422, "VALIDATION_ERROR");
        assert_eq!(details["events"], "invalid");
    }
    let body = json!({"url": URL, "events": ["*"], "tenant_id": "x"});
    w.owner
        .post("/v1/webhooks", body)
        .await
        .err(422, "VALIDATION_ERROR");
    let path = w.webhook(&["*"]).await;
    w.owner
        .patch(&path, json!({"url": "https://10.0.0.1/"}))
        .await
        .err(422, "VALIDATION_ERROR");
    w.owner
        .get(&format!("{path}/deliveries?status=nope"))
        .await
        .err(422, "VALIDATION_ERROR");

    let types = w.owner.get("/v1/webhooks/event-types").await.ok();
    let types = types["event_types"].as_array().unwrap();
    assert!(types.contains(&json!("message.received")) && types.contains(&json!("webhook.failed")));
    assert!(!types.contains(&json!("webhook.test")));
    w.f.cleanup().await;
}

#[tokio::test]
async fn messages_only_go_to_those_who_may_read_them() {
    let mut w = World::new().await;
    let with_messages = w.webhook(&["message.received"]).await;
    let mut limited = w.api_key(&["webhook.manage"]).await;
    for events in [json!(["*"]), json!(["session.created", "message.sent"])] {
        let body = json!({"url": URL, "events": events});
        let details = limited
            .post("/v1/webhooks", body)
            .await
            .err(403, "FORBIDDEN");
        assert_eq!(details["required"], "message.read");
    }
    let body = json!({"url": URL, "events": ["session.created"]});
    let own = path(&limited.post("/v1/webhooks", body).await.ok()["webhook"]);
    limited
        .patch(&own, json!({"events": ["*"]}))
        .await
        .err(403, "FORBIDDEN");
    limited
        .patch(&own, json!({"url": "https://example.org/"}))
        .await
        .ok();
    // Sending the messages of an existing webhook elsewhere is the same thing.
    limited
        .patch(&with_messages, json!({"url": "https://example.org/"}))
        .await
        .err(403, "FORBIDDEN");
    limited
        .patch(&with_messages, json!({"enabled": false}))
        .await
        .ok();
    limited
        .patch(&with_messages, json!({"enabled": true}))
        .await
        .err(403, "FORBIDDEN");
    w.owner
        .patch(&with_messages, json!({"enabled": true}))
        .await
        .ok();

    // One delivery that waits, one that is done.
    let mut ids = Vec::new();
    for (status, next) in [("PENDING", Some(0.0)), ("DELIVERED", None)] {
        let id = new_uuid();
        sqlx::query(
            "WITH e AS (INSERT INTO events (id, tenant_id, event_type, dispatched_at)
                        VALUES ($1, $2, 'message.received', now()) RETURNING id, tenant_id)
             INSERT INTO webhook_deliveries (id, tenant_id, webhook_id, event_id, status,
                                             next_attempt_at)
             SELECT $3, e.tenant_id, w.id, e.id, $4, now() + make_interval(secs => $5)
             FROM e, webhooks w WHERE w.events = '{message.received}'",
        )
        .bind(new_uuid())
        .bind(w.tenant)
        .bind(id)
        .bind(status)
        .bind(next)
        .execute(w.f.sql())
        .await
        .unwrap();
        ids.push(ref_id(IdPrefix::WebhookDelivery, id));
    }
    let retry = format!("{with_messages}/deliveries/{}/retry", ids[1]);
    limited.post(&retry, json!({})).await.err(403, "FORBIDDEN");
    // Ending the subscription in the same request does not make the new address harmless.
    let both = json!({"events": ["session.created"], "url": "https://example.org/"});
    limited
        .patch(&with_messages, both)
        .await
        .err(403, "FORBIDDEN");
    limited
        .patch(&with_messages, json!({"events": ["session.created"]}))
        .await
        .ok();
    let failed = format!("{with_messages}/deliveries?status=FAILED");
    let failed = w.owner.get(&failed).await.ok();
    assert_eq!(failed[0]["id"], ids[0].as_str());
    assert_eq!(failed[0]["error"], "NOT_SUBSCRIBED");
    // Now the address may change, but nothing from before goes there.
    limited
        .patch(&with_messages, json!({"url": "https://example.org/"}))
        .await
        .ok();
    limited.post(&retry, json!({})).await.err(403, "FORBIDDEN");
    let details = w.owner.post(&retry, json!({})).await.err(409, "CONFLICT");
    assert_eq!(details["reason"], "not_subscribed");

    let mut full = w.api_key(&["webhook.manage", "message.read"]).await;
    full.post("/v1/webhooks", json!({"url": URL, "events": ["*"]}))
        .await
        .ok();
    let mut none = w.api_key(&["message.read"]).await;
    none.get("/v1/webhooks").await.err(403, "FORBIDDEN");
    w.f.cleanup().await;
}

#[tokio::test]
async fn people_confirm_who_they_are_before_changing_where_events_go() {
    let mut w = World::new().await;
    let path = w.webhook(&["session.created"]).await;
    let mut c = w.f.login("owner@example.com").await;
    let body = json!({"url": URL, "events": ["*"]});
    c.post("/v1/webhooks", body)
        .await
        .err(403, "STEP_UP_REQUIRED");
    c.patch(&path, json!({"url": URL}))
        .await
        .err(403, "STEP_UP_REQUIRED");
    c.patch(&path, json!({"description": "x"})).await.ok();
    c.post(&format!("{path}/rotate-secret"), json!({}))
        .await
        .err(403, "STEP_UP_REQUIRED");
    c.delete(&path).await.err(403, "STEP_UP_REQUIRED");

    // A key cannot do that. It has to ask twice, for each webhook.
    let other = w.webhook(&["session.created"]).await;
    let mut key = w.api_key(&["webhook.manage"]).await;
    let d = key.delete(&path).await.err(409, "CONFIRMATION_REQUIRED");
    assert_eq!(d["action"], "webhook.delete");
    key.get(&path).await.ok();
    let mut sure = common::confirmed(&key, &d);
    let wrong = sure.delete(&other).await.err(409, "CONFIRMATION_REQUIRED");
    assert_eq!(wrong["reason"], "invalid");
    sure.delete(&path).await.ok();
    sure.delete(&path).await.err(404, "NOT_FOUND");
    key.get(&other).await.ok();
    w.f.cleanup().await;
}

#[tokio::test]
async fn tenants_are_kept_apart() {
    let mut w = World::new().await;
    let path = w.webhook(&["*"]).await;
    let test = w.owner.post(&format!("{path}/test"), json!({})).await;
    assert_eq!(test.status.as_u16(), 202);
    let delivery = test.ok()["id"].as_str().unwrap().to_owned();

    let beta = w.f.tenant("beta").await;
    w.f.member(beta, "other@example.com", "owner").await;
    let mut other = w.f.login_step_up("other@example.com").await;
    assert_eq!(other.get("/v1/webhooks").await.ok(), json!([]));
    other.get(&path).await.err(404, "NOT_FOUND");
    other
        .patch(&path, json!({"enabled": false}))
        .await
        .err(404, "NOT_FOUND");
    other.delete(&path).await.err(404, "NOT_FOUND");
    for action in ["rotate-secret", "test"] {
        let uri = format!("{path}/{action}");
        other.post(&uri, json!({})).await.err(404, "NOT_FOUND");
    }
    other
        .get(&format!("{path}/deliveries"))
        .await
        .err(404, "NOT_FOUND");
    let retry = format!("{path}/deliveries/{delivery}/retry");
    other.post(&retry, json!({})).await.err(404, "NOT_FOUND");

    // Also not through a webhook of one's own.
    let body = json!({"url": URL, "events": ["*"]});
    let own = create_path(&mut other, body).await;
    let retry = format!("{own}/deliveries/{delivery}/retry");
    other.post(&retry, json!({})).await.err(404, "NOT_FOUND");
    w.f.cleanup().await;
}

async fn create_path(c: &mut Client, body: Value) -> String {
    path(&c.post("/v1/webhooks", body).await.ok()["webhook"])
}

#[tokio::test]
async fn deliveries_are_listed_and_retried() {
    let mut w = World::new().await;
    let path = w.webhook(&["*"]).await;
    let waiting = w.owner.post(&format!("{path}/test"), json!({})).await.ok();
    assert!(waiting["id"].as_str().unwrap().starts_with("dlv_"));
    assert!(waiting["event_id"].as_str().unwrap().starts_with("evt_"));
    assert_eq!(waiting["event_type"], "webhook.test");
    assert_eq!(waiting["status"], "PENDING");
    let retry = format!(
        "{path}/deliveries/{}/retry",
        waiting["id"].as_str().unwrap()
    );
    let details = w.owner.post(&retry, json!({})).await.err(409, "CONFLICT");
    assert_eq!(details["reason"], "delivery_pending");

    sqlx::query(
        "UPDATE webhook_deliveries SET status = 'FAILED', error = 'TIMEOUT', attempt_count = 1,
             next_attempt_at = NULL",
    )
    .execute(w.f.sql())
    .await
    .unwrap();
    for n in 0..2 {
        sqlx::query(
            "WITH e AS (INSERT INTO events (id, tenant_id, event_type)
                        VALUES ($1, $2, 'session.created') RETURNING id, tenant_id)
             INSERT INTO webhook_deliveries (id, tenant_id, webhook_id, event_id, status)
             SELECT $3, e.tenant_id, w.id, e.id, 'DELIVERED' FROM e, webhooks w",
        )
        .bind(new_uuid())
        .bind(w.tenant)
        .bind(new_uuid())
        .execute(w.f.sql())
        .await
        .unwrap_or_else(|e| panic!("{n}: {e}"));
    }
    let list = format!("{path}/deliveries");
    let failed = w.owner.get(&format!("{list}?status=FAILED")).await.ok();
    assert_eq!(failed.as_array().unwrap().len(), 1);
    assert_eq!(failed[0]["error"], "TIMEOUT");
    let first = w.owner.get(&format!("{list}?limit=2")).await;
    assert_eq!(first.body["meta"]["has_more"], true);
    assert_eq!(first.body["data"][0]["event_type"], "session.created");
    let cursor = first.body["meta"]["next_cursor"].as_str().unwrap();
    let rest = w.owner.get(&format!("{list}?cursor={cursor}")).await.ok();
    assert_eq!(rest, failed);

    let again = w.owner.post(&retry, json!({})).await;
    assert_eq!(again.status.as_u16(), 202);
    assert_eq!(again.ok()["status"], "PENDING");
    let unknown = ref_id(IdPrefix::WebhookDelivery, new_uuid());
    let unknown = format!("{path}/deliveries/{unknown}/retry");
    w.owner
        .post(&unknown, json!({}))
        .await
        .err(404, "NOT_FOUND");
    assert_eq!(w.f.audit_count("webhook.tested").await, 1);
    assert_eq!(w.f.audit_count("webhook.delivery_retried").await, 1);

    w.owner.patch(&path, json!({"enabled": false})).await.ok();
    for uri in [&retry, &format!("{path}/test")] {
        let details = w.owner.post(uri, json!({})).await.err(409, "CONFLICT");
        assert_eq!(details["reason"], "webhook_disabled");
    }
    let given_up = w.owner.get(&format!("{list}?status=FAILED")).await.ok();
    assert_eq!(given_up[0]["error"], "WEBHOOK_DISABLED");
    w.f.cleanup().await;
}

#[tokio::test]
async fn the_quota_limits_endpoints() {
    let mut w = World::new().await;
    w.f.exec(
        "UPDATE tenants SET quota_overrides = '{\"max_webhooks\": 1}' WHERE id = $1",
        w.tenant,
    )
    .await;
    let path = w.webhook(&["*"]).await;
    let body = json!({"url": URL, "events": ["*"]});
    let details = w
        .owner
        .post("/v1/webhooks", body.clone())
        .await
        .err(429, "QUOTA_EXCEEDED");
    assert_eq!(details, json!({"quota": "max_webhooks", "limit": 1}));
    w.owner.delete(&path).await.ok();
    w.owner.post("/v1/webhooks", body).await.ok();
    w.f.cleanup().await;
}

#[tokio::test]
async fn without_a_master_key_there_are_no_webhooks() {
    let mut w = World::new().await;
    let state = rustwa_api::AppState::new(
        w.f.state.pool().clone(),
        std::sync::Arc::new(Config {
            env: Environment::Test,
            ..Config::default()
        }),
        None,
        rustwa_api::BuildInfo::default(),
        None,
        std::sync::Arc::new(ProviderRegistry::new(std::sync::Arc::new(
            StaticSwitch::default(),
        ))),
    );
    let mut key = w.api_key(&["webhook.manage", "message.read"]).await;
    w.f.app = rustwa_api::router(state);
    let bearer = key.headers.clone();
    key = w.f.client();
    key.headers = bearer;
    let details = key
        .post("/v1/webhooks", json!({"url": URL, "events": ["*"]}))
        .await
        .err(422, "CAPABILITY_NOT_SUPPORTED");
    assert_eq!(details["reason"], "master_key_missing");
    key.get("/v1/webhooks").await.ok();
    w.f.cleanup().await;
}

const ALERT: &str = "webhook.creator_removed";

/// A developer who is a member of the tenant of the owner and of another one.
struct Team {
    w: World,
    dev: Uuid,
    /// Signed in to the first tenant and to the other one.
    here: Client,
    there: Client,
}

impl Team {
    async fn new() -> Self {
        let w = World::new().await;
        let other = w.f.tenant("beta").await;
        let dev = w.f.member(w.tenant, "dev@example.com", "developer").await;
        w.f.join(other, dev, "developer").await;
        w.f.member(other, "beta@example.com", "owner").await;
        w.f.exec("UPDATE users SET name = 'Dewi' WHERE id = $1", dev)
            .await;
        let here = Self::sign_in(&w.f, w.tenant).await;
        let there = Self::sign_in(&w.f, other).await;
        Self {
            w,
            dev,
            here,
            there,
        }
    }

    async fn sign_in(f: &Fixture, tenant: Uuid) -> Client {
        let mut c = f.login("dev@example.com").await;
        c.post("/v1/auth/tenant", json!({"tenant_id": ten(tenant)}))
            .await
            .ok();
        c.post("/v1/auth/step-up", json!({"password": PASSWORD}))
            .await
            .ok();
        c
    }

    async fn remove(&mut self) -> common::Reply {
        let path = format!("/v1/users/{}", usr(self.dev));
        self.w.owner.delete(&path).await
    }
}

async fn create(c: &mut Client, host: &str) -> Value {
    let body =
        json!({"url": format!("https://{host}/?token=t0ps3cret"), "events": ["session.created"]});
    c.post("/v1/webhooks", body).await.ok()["webhook"].clone()
}

async fn alerts(c: &mut Client) -> Vec<Value> {
    let all = c.get("/v1/notifications").await.ok();
    let all = all.as_array().unwrap().iter();
    all.filter(|n| n["type"] == ALERT).cloned().collect()
}

#[tokio::test]
async fn webhooks_outlive_their_creator_and_the_tenant_is_told() {
    let mut t = Team::new().await;
    let creator = json!({"id": usr(t.dev), "name": "Dewi"});
    let channel = json!({
        "name": "Ops", "type": "telegram", "events": [ALERT],
        "config": {"bot_token": format!("42:{}", "t0ps3cret-".repeat(3)), "chat_id": "-1001234567890"}
    });
    t.w.owner
        .post("/v1/notification-channels", channel)
        .await
        .ok();

    let first = create(&mut t.here, "a.example.com").await;
    assert_eq!(first["created_by"], creator);
    // Whoever created the key also stands behind what is done with it.
    let key = json!({"name": "k", "permissions": ["webhook.manage"]});
    let key = t.here.post("/v1/api-keys", key).await.ok();
    let mut key = t.w.f.client().bearer(key["secret"].as_str().unwrap());
    let second = create(&mut key, "b.example.com").await;
    assert_eq!(second["created_by"], creator);
    // Turned off, deleted, of somebody else, and of the other tenant: these do not count.
    let off = create(&mut t.here, "off.example.com").await;
    t.here
        .patch(&path(&off), json!({"enabled": false}))
        .await
        .ok();
    let gone = create(&mut t.here, "gone.example.com").await;
    t.here.delete(&path(&gone)).await.ok();
    create(&mut t.w.owner, "owner.example.com").await;
    for host in ["x.example.com", "y.example.com", "z.example.com"] {
        create(&mut t.there, host).await;
    }

    let members = t.w.owner.get("/v1/users").await.ok();
    let count = |id: Uuid| {
        let mut all = members.as_array().unwrap().iter();
        all.find(|m| m["id"] == usr(id)).unwrap()["active_webhooks"].clone()
    };
    assert_eq!(count(t.dev), 2);
    let removed = t.remove().await.ok();
    assert_eq!(removed, json!({"active_api_keys": 1, "active_webhooks": 2}));

    // One alert, which names hosts and neither the person nor the rest of the address.
    let told = alerts(&mut t.w.owner).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["subject"], "a.example.com, b.example.com");
    assert_eq!(told[0]["severity"], "warning");
    assert_eq!(told[0]["webhook_id"], Value::Null);
    let jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE tenant_id = $1 AND queue = 'alerts-telegram'",
    )
    .bind(t.w.tenant)
    .fetch_one(t.w.f.sql())
    .await
    .unwrap();
    assert_eq!(jobs, 1);
    let metadata: Value =
        sqlx::query_scalar("SELECT metadata FROM audit_logs WHERE action = 'member.removed'")
            .fetch_one(t.w.f.sql())
            .await
            .unwrap();
    assert_eq!(metadata["active_webhooks"], 2);
    assert!(!metadata.to_string().contains("example.com"));

    // Nothing was turned off, and the tenant still sees who it was.
    for hook in [&first, &second] {
        let hook = t.w.owner.get(&path(hook)).await.ok();
        assert_eq!(hook["enabled"], true);
        assert_eq!(hook["created_by"], creator);
    }
    // A second attempt removes nobody and tells nothing.
    t.remove().await.err(404, "NOT_FOUND");
    assert_eq!(alerts(&mut t.w.owner).await.len(), 1);

    // The other tenant, where the person stays a member, notices nothing.
    let mut beta = t.w.f.login_step_up("beta@example.com").await;
    assert!(alerts(&mut beta).await.is_empty());
    let members = beta.get("/v1/users").await.ok();
    let members = members.as_array().unwrap();
    let dev = members.iter().find(|m| m["id"] == usr(t.dev)).unwrap();
    assert_eq!(dev["active_webhooks"], 3);
    assert_eq!(
        t.there
            .get("/v1/webhooks")
            .await
            .ok()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let removed = beta.delete(&format!("/v1/users/{}", usr(t.dev))).await.ok();
    assert_eq!(removed["active_webhooks"], 3);
    assert_eq!(alerts(&mut beta).await.len(), 1);
    assert_eq!(alerts(&mut t.w.owner).await.len(), 1);

    t.w.f.exec("DELETE FROM users WHERE id = $1", t.dev).await;
    let hook = t.w.owner.get(&path(&first)).await.ok();
    assert_eq!(hook["created_by"], Value::Null);
    t.w.f.cleanup().await;
}

#[tokio::test]
async fn no_alert_without_webhooks_or_without_a_removal() {
    let mut t = Team::new().await;
    create(&mut t.there, "x.example.com").await;
    create(&mut t.w.owner, "owner.example.com").await;
    // The last owner stays.
    let me = t.w.owner.get("/v1/auth/me").await.ok();
    let own = format!("/v1/users/{}", me["user"]["id"].as_str().unwrap());
    t.w.owner.delete(&own).await.err(409, "CONFLICT");
    let removed = t.remove().await.ok();
    assert_eq!(removed, json!({"active_api_keys": 0, "active_webhooks": 0}));
    assert!(alerts(&mut t.w.owner).await.is_empty());
    t.w.f.cleanup().await;
}

/// A webhook is either counted when its creator is removed, or not created at all.
#[tokio::test]
async fn a_removal_does_not_miss_a_webhook_being_created() {
    let mut t = Team::new().await;
    let only = create(&mut t.here, "a.example.com").await;
    let (f, dev) = (&t.w.f, t.dev);
    let create_another = format!(
        "SELECT 1 FROM tenant_memberships WHERE user_id = '{dev}' FOR SHARE;
         INSERT INTO webhooks (id, tenant_id, url, events, encrypted_secret, secret_key_id,
                               secret_hint, created_by)
         SELECT gen_random_uuid(), tenant_id, url, events, encrypted_secret, secret_key_id,
                secret_hint, created_by FROM webhooks"
    );
    let remove = format!("/v1/users/{}", usr(dev));
    let owner = t.w.owner.clone();
    let removed = f
        .overtaken_by(&create_another, owner, Method::DELETE, &remove, None)
        .await
        .ok();
    assert_eq!(removed["active_webhooks"], 2);
    // Twice the same host.
    assert_eq!(alerts(&mut t.w.owner).await[0]["subject"], "a.example.com");
    assert_eq!(only["enabled"], true);

    f.join(t.w.tenant, dev, "developer").await;
    let leave = format!(
        "DELETE FROM tenant_memberships WHERE user_id = '{dev}' AND tenant_id = '{}'",
        t.w.tenant
    );
    let body = json!({"url": URL, "events": ["session.created"]});
    let here = t.here.clone();
    f.overtaken_by(&leave, here, Method::POST, "/v1/webhooks", Some(body))
        .await
        .err(403, "FORBIDDEN");
    t.w.f.cleanup().await;
}

/// Runs the migration again on webhooks from before it, as an owner of the tables who is subject
/// to row-level security.
#[tokio::test]
async fn creators_of_older_webhooks_come_from_the_audit_log() {
    let mut t = Team::new().await;
    let by_person = create(&mut t.here, "a.example.com").await;
    let key = json!({"name": "k", "permissions": ["webhook.manage"]});
    let key = t.here.post("/v1/api-keys", key).await.ok();
    let mut key = t.w.f.client().bearer(key["secret"].as_str().unwrap());
    let by_key = create(&mut key, "b.example.com").await;
    let by_owner = create(&mut t.w.owner, "c.example.com").await;
    let elsewhere = create(&mut t.there, "d.example.com").await;
    let sql = t.w.f.sql();
    let unknown = new_uuid();
    sqlx::query(
        "INSERT INTO webhooks (id, tenant_id, url, events, encrypted_secret, secret_key_id,
                               secret_hint)
         SELECT $1, tenant_id, url, events, encrypted_secret, secret_key_id, secret_hint
         FROM webhooks WHERE tenant_id = $2 LIMIT 1",
    )
    .bind(unknown)
    .bind(t.w.tenant)
    .execute(sql)
    .await
    .unwrap();

    let migration = rustwa_storage::MIGRATOR
        .iter()
        .find(|m| m.version == 20_270_101_000_010)
        .unwrap();
    let mut tx = sql.begin().await.unwrap();
    let before: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("SELECT id, created_by FROM webhooks ORDER BY id")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    let undo = format!(
        "DROP POLICY webhook_creator_read ON users;
         ALTER TABLE webhooks DROP COLUMN created_by;
         GRANT CREATE ON SCHEMA \"{schema}\" TO {APP_ROLE};
         ALTER TABLE webhooks OWNER TO {APP_ROLE};
         ALTER TABLE notifications OWNER TO {APP_ROLE};
         ALTER TABLE users OWNER TO {APP_ROLE};
         SET LOCAL ROLE {APP_ROLE};",
        schema = t.w.f.schema(),
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(undo))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql(migration.sql.clone())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql("RESET ROLE").execute(&mut *tx).await.unwrap();
    let after: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("SELECT id, created_by FROM webhooks ORDER BY id")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert_eq!(before, after);
    assert_eq!(after.iter().filter(|w| w.1 == Some(t.dev)).count(), 3);
    assert!(after.contains(&(unknown, None)));
    drop(tx);
    for hook in [by_person, by_key, elsewhere] {
        assert_eq!(hook["created_by"]["id"], usr(t.dev));
    }
    assert_ne!(by_owner["created_by"]["id"], usr(t.dev));
    t.w.f.cleanup().await;
}
