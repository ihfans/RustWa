//! Retention settings, and what the API says about messages whose contents are gone.

mod common;

use common::Fixture;
use serde_json::{Value, json};

const URI: &str = "/v1/retention/settings";

#[tokio::test]
async fn people_decide_how_long_messages_are_kept() {
    let f = Fixture::ready().await;
    let (a, b) = (f.tenant("alpha").await, f.tenant("beta").await);
    f.member(a, "owner@example.com", "owner").await;
    f.member(a, "viewer@example.com", "viewer").await;
    f.member(b, "other@example.com", "owner").await;
    let mut viewer = f.login("viewer@example.com").await;
    viewer.get(URI).await.err(403, "FORBIDDEN");
    let shorter = || json!({"contents_days": 30});
    let mut c = f.login("owner@example.com").await;
    c.patch(URI, shorter()).await.err(403, "STEP_UP_REQUIRED");

    let mut c = f.login_step_up("owner@example.com").await;
    let defaults = json!({"contents_days": 90, "metadata_days": 730, "deletion_starts_at": null});
    assert_eq!(c.get(URI).await.ok(), defaults);
    for bad in [
        json!({"contents_days": 0}),
        json!({"metadata_days": 3651}),
        json!({"contents_days": 731}),
        json!({"metadata_days": 89}),
        json!({"content_days": 5}),
    ] {
        let reply = c.patch(URI, bad).await;
        assert!(reply.status.is_client_error(), "{}", reply.body);
    }
    let d = c.patch(URI, json!({"metadata_days": 89})).await;
    let d = d.err(422, "VALIDATION_ERROR");
    assert_eq!(d["contents_days"], "longer_than_metadata");
    assert_eq!(c.get(URI).await.ok(), defaults);

    let changed = c.patch(URI, shorter()).await.ok();
    let expected = json!({"contents_days": 30, "metadata_days": 730, "deletion_starts_at": null});
    assert_eq!(changed, expected);
    c.patch(URI, shorter()).await.ok();
    assert_eq!(f.audit_count("retention.settings_changed").await, 1);
    let entry: Value = sqlx::query_scalar(
        "SELECT metadata FROM audit_logs WHERE action = 'retention.settings_changed'",
    )
    .fetch_one(f.sql())
    .await
    .unwrap();
    assert_eq!(entry["contents_days_before"], 90);
    assert_eq!(entry["contents_days"], 30);

    // A workspace from before messages were removed has time to decide, and changing the periods
    // does not end it.
    sqlx::query("UPDATE retention_settings SET deletion_starts_at = '2100-01-01T00:00:00Z'")
        .execute(f.sql())
        .await
        .unwrap();
    let starts = "2100-01-01T00:00:00Z";
    assert_eq!(c.get(URI).await.ok()["deletion_starts_at"], starts);
    let changed = c.patch(URI, json!({"contents_days": 31})).await.ok();
    assert_eq!(changed["deletion_starts_at"], starts);

    let mut other = f.login("other@example.com").await;
    assert_eq!(other.get(URI).await.ok(), defaults);
    let key = json!({"name": "ci", "permissions": ["message.send", "message.read"]});
    let key = c.post("/v1/api-keys", key).await.ok();
    let mut key = f.client().bearer(key["secret"].as_str().unwrap());
    for reply in [key.get(URI).await, key.patch(URI, shorter()).await] {
        assert!(matches!(reply.status.as_u16(), 401 | 403), "{}", reply.body);
    }
    f.cleanup().await;
}

#[tokio::test]
async fn a_message_says_that_its_contents_were_removed() {
    let f = Fixture::ready().await;
    let t = f.tenant("alpha").await;
    f.member(t, "owner@example.com", "owner").await;
    let mut c = f.login("owner@example.com").await;
    let new = json!({"name": "Shop", "provider_type": "sandbox"});
    let session = c.post("/v1/sessions", new).await.ok();
    let session = format!("/v1/sessions/{}", session["id"].as_str().unwrap());
    c.post(&format!("{session}/connect"), json!({})).await.ok();
    let text = json!({"to": "+6281234567890", "content": {"type": "text", "body": "hello"}});
    let sent = c.post(&format!("{session}/messages"), text).await.ok();
    assert_eq!(sent["contents_removed_at"], Value::Null);
    let uri = format!("/v1/messages/{}", sent["id"].as_str().unwrap());
    sqlx::query("UPDATE messages SET status = 'FAILED', created_at = now() - interval '91 days'")
        .execute(f.sql())
        .await
        .unwrap();
    let removed = rustwa_messaging::retention::purge(f.state.pool()).await;
    assert_eq!(removed.unwrap().contents, 1);

    let found = c.get(&uri).await.ok();
    assert_eq!(found["content"], json!({"type": "text"}));
    assert!(found["contents_removed_at"].is_string());
    assert_eq!(found["to"], "+6281234567890");
    let listed = c.get("/v1/messages").await.ok();
    assert_eq!(listed[0]["content"], json!({"type": "text"}));
    let d = c.post(&format!("{uri}/retry"), json!({})).await;
    assert_eq!(d.err(409, "CONFLICT")["reason"], "contents_removed");
    f.cleanup().await;
}
