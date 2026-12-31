//! Messages and conversations over HTTP.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Client, Fixture, ref_id};
use http::Method;
use rustwa_core::{IdPrefix, PrefixedId, new_uuid};
use rustwa_provider::sandbox::numbers;
use rustwa_session::{Supervisor, SupervisorConfig};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn text(to: &str, body: &str) -> Value {
    json!({"to": to, "content": {"type": "text", "body": body}})
}

/// A session that is meant to be connected.
async fn session(c: &mut Client) -> String {
    let created = c
        .post(
            "/v1/sessions",
            json!({"name": "Shop", "provider_type": "sandbox"}),
        )
        .await
        .ok();
    let uri = format!("/v1/sessions/{}", created["id"].as_str().unwrap());
    c.post(&format!("{uri}/connect"), json!({})).await.ok();
    uri
}

fn uuid(uri: &str) -> Uuid {
    let id = uri.rsplit('/').next().unwrap();
    PrefixedId::parse_with(IdPrefix::Session, id).unwrap()
}

async fn until(c: &mut Client, uri: &str, done: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..1000 {
        last = c.get(uri).await.ok();
        if done(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{uri} stays {last}");
}

#[tokio::test]
async fn an_api_key_sends_a_message_and_reads_the_answer() {
    let f = Fixture::ready().await;
    let t = f.tenant("alpha").await;
    f.member(t, "owner@example.com", "owner").await;
    let mut owner = f.login_step_up("owner@example.com").await;
    let uri = session(&mut owner).await;
    let key = owner
        .post(
            "/v1/api-keys",
            json!({"name": "ci", "permissions": ["message.send", "message.read"]}),
        )
        .await
        .ok();
    let mut c = f.client().bearer(key["secret"].as_str().unwrap());

    let stop = CancellationToken::new();
    let supervisor = Supervisor::new(
        f.state.pool().clone(),
        common::kms(),
        Arc::clone(&f.providers),
        Arc::clone(&f.media),
        SupervisorConfig::new(10),
    );
    let supervisor = tokio::spawn(supervisor.run(stop.clone()));
    until(&mut owner, &uri, |s| s["status"] == "WAITING_FOR_PAIRING").await;
    f.sandbox.control(uuid(&uri)).unwrap().complete_pairing();

    let mut body = text(numbers::REPLIES, "hello");
    body["priority"] = json!("transactional");
    body["ttl_seconds"] = json!(60);
    let reply = c.post(&format!("{uri}/messages"), body).await;
    assert_eq!(reply.status.as_u16(), 202);
    let queued = reply.ok();
    assert_eq!(queued["status"], "QUEUED");
    assert_eq!(queued["to"], numbers::REPLIES);
    assert_eq!(queued["from"], Value::Null);
    assert_eq!(queued["priority"], "transactional");
    let one = format!("/v1/messages/{}", queued["id"].as_str().unwrap());
    let read = until(&mut c, &one, |m| m["status"] == "READ").await;
    assert_eq!(read["attempts"][0]["status"], "ACCEPTED");
    assert_eq!(read["content"], json!({"type": "text", "body": "hello"}));
    let d = c.post(&format!("{one}/retry"), json!({})).await;
    assert_eq!(d.err(409, "CONFLICT")["reason"], "not_retryable");

    let chat = queued["conversation_id"].as_str().unwrap().to_owned();
    let thread = format!("/v1/conversations/{chat}/messages");
    let messages = until(&mut c, &thread, |m| m.as_array().unwrap().len() == 2).await;
    assert_eq!(messages[0]["direction"], "inbound");
    assert_eq!(messages[0]["from"], numbers::REPLIES);
    assert_eq!(messages[1]["id"], queued["id"]);
    let chats = c.get("/v1/conversations").await.ok();
    assert_eq!(chats[0]["id"], json!(chat));
    assert_eq!(chats[0]["last_message_id"], messages[0]["id"]);
    assert_eq!(chats[0]["display_name"], "Sandbox contact");

    // Answer it by conversation, quoting the message.
    let mut answer = text(&chat, "thanks");
    answer["reply_to"] = messages[0]["id"].clone();
    let sent = c.post(&format!("{uri}/messages"), answer).await.ok();
    assert_eq!(sent["to"], numbers::REPLIES);
    assert_eq!(sent["reply_to"], messages[0]["id"]);

    stop.cancel();
    supervisor.await.unwrap();
    f.cleanup().await;
}

#[tokio::test]
async fn an_idempotency_key_takes_effect_once() {
    let f = Fixture::ready().await;
    let (a, b) = (f.tenant("alpha").await, f.tenant("beta").await);
    f.member(a, "a@example.com", "owner").await;
    f.member(b, "b@example.com", "owner").await;
    let mut alice = f.login("a@example.com").await;
    let mut bob = f.login("b@example.com").await;
    let uri = format!("{}/messages", session(&mut alice).await);
    let theirs = format!("{}/messages", session(&mut bob).await);
    let hello = || text("+6281234567890", "hello");

    // At the same time.
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..5 {
        let mut c = alice.with_header("idempotency-key", "order-1");
        let (uri, body) = (uri.clone(), hello());
        requests.spawn(async move { c.post(&uri, body).await });
    }
    let mut ids = Vec::new();
    let mut replays = 0;
    while let Some(reply) = requests.join_next().await {
        let reply = reply.unwrap();
        assert_eq!(reply.status.as_u16(), 202);
        replays += i32::from(reply.body["meta"]["idempotent_replay"] == true);
        ids.push(reply.ok()["id"].as_str().unwrap().to_owned());
    }
    ids.dedup();
    assert_eq!((ids.len(), replays), (1, 4));

    let mut c = alice.with_header("idempotency-key", "order-1");
    let d = c.post(&uri, text("+6281234567890", "other")).await;
    assert_eq!(d.err(409, "CONFLICT")["reason"], "idempotency_key_reused");
    let bulk = json!({"messages": [hello()]});
    let d = c.post(&format!("{uri}/bulk"), bulk).await;
    assert_eq!(d.err(409, "CONFLICT")["reason"], "idempotency_key_reused");
    // Another tenant has its own keys.
    let mut other = bob.with_header("idempotency-key", "order-1");
    let reply = other.post(&theirs, hello()).await;
    assert_eq!(reply.body["meta"]["idempotent_replay"], false);
    reply.ok();

    // A refused request does not use up the key.
    let mut c = alice.with_header("idempotency-key", "order-2");
    c.post(&uri, text("0812", "x"))
        .await
        .err(422, "VALIDATION_ERROR");
    c.post(&uri, hello()).await.ok();
    for bad in ["with space", &"x".repeat(256)] {
        let mut c = alice.with_header("idempotency-key", bad);
        c.post(&uri, hello()).await.err(422, "VALIDATION_ERROR");
    }

    // After a day the key is new again.
    sqlx::query("UPDATE idempotency_keys SET expires_at = now()")
        .execute(f.sql())
        .await
        .unwrap();
    let mut c = alice.with_header("idempotency-key", "order-1");
    let again = c.post(&uri, hello()).await.ok();
    assert_ne!(again["id"], json!(ids[0]));
    rustwa_messaging::idempotency::purge(f.state.pool())
        .await
        .unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT key FROM idempotency_keys")
        .fetch_all(f.sql())
        .await
        .unwrap();
    assert_eq!(left, ["order-1"]);
    f.cleanup().await;
}

#[tokio::test]
async fn bulk_is_all_or_nothing_and_input_is_checked() {
    let f = Fixture::ready().await;
    let t = f.tenant("alpha").await;
    f.member(t, "owner@example.com", "owner").await;
    let mut c = f.login("owner@example.com").await;
    let uri = session(&mut c).await;
    let (one, bulk) = (format!("{uri}/messages"), format!("{uri}/messages/bulk"));

    let d = c
        .post(
            &bulk,
            json!({"messages": [text("+6281234567890", "a"), text("+6281234567890", " ")]}),
        )
        .await
        .err(422, "VALIDATION_ERROR");
    assert_eq!(
        (&d["index"], &d["reason"]),
        (&json!(1), &json!("text_invalid"))
    );
    assert_eq!(c.get("/v1/messages").await.ok(), json!([]));
    for messages in [vec![], vec![text("+6281234567890", "a"); 101]] {
        c.post(&bulk, json!({ "messages": messages }))
            .await
            .err(422, "VALIDATION_ERROR");
    }
    let many: Vec<Value> = (0..3)
        .map(|n| text("+6281234567890", &n.to_string()))
        .collect();
    let queued = c.post(&bulk, json!({ "messages": many })).await.ok();
    assert_eq!(queued[2]["content"]["body"], "2");
    assert_eq!(queued[2]["priority"], "bulk");

    let missing = ref_id(IdPrefix::Message, new_uuid());
    for (field, value) in [
        ("to", json!("0812")),
        ("ttl_seconds", json!(1)),
        ("priority", json!("urgent")),
        ("reply_to", json!(missing)),
        ("content", json!({"type": "text", "body": "a\u{0}b"})),
        ("content", json!({"type": "image"})),
        (
            "content",
            json!({"type": "reaction", "message_id": missing, "emoji": "x"}),
        ),
        ("tenant_id", json!("ten_x")),
    ] {
        let mut body = text("+6281234567890", "a");
        body[field] = value;
        c.post(&one, body).await.err(422, "VALIDATION_ERROR");
    }

    let page = c.get("/v1/messages?limit=2").await;
    let cursor = page.body["meta"]["next_cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(page.ok()[0]["id"], queued[2]["id"]);
    let rest = c
        .get(&format!("/v1/messages?limit=2&cursor={cursor}"))
        .await;
    assert_eq!(rest.body["meta"]["has_more"], false);
    assert_eq!(rest.ok()[0]["id"], queued[0]["id"]);
    let list = async |c: &mut Client, query: &str| {
        let found = c.get(&format!("/v1/messages?{query}")).await.ok();
        found.as_array().unwrap().len()
    };
    assert_eq!(list(&mut c, "status=QUEUED&direction=outbound").await, 3);
    assert_eq!(list(&mut c, "direction=inbound").await, 0);
    c.get("/v1/messages?status=LOST")
        .await
        .err(422, "VALIDATION_ERROR");

    c.post(&format!("{uri}/disconnect"), json!({})).await.ok();
    c.post(&one, text("+6281234567890", "a"))
        .await
        .err(409, "SESSION_NOT_CONNECTED");
    f.cleanup().await;
}

#[tokio::test]
async fn messages_stay_in_their_tenant() {
    let f = Fixture::ready().await;
    let (a, b) = (f.tenant("alpha").await, f.tenant("beta").await);
    f.member(a, "a@example.com", "owner").await;
    f.member(b, "b@example.com", "owner").await;
    let mut alice = f.login("a@example.com").await;
    let mut bob = f.login("b@example.com").await;
    let uri = session(&mut alice).await;
    let theirs = session(&mut bob).await;
    let sent = alice
        .post(&format!("{uri}/messages"), text("+6281234567890", "secret"))
        .await
        .ok();
    let id = sent["id"].as_str().unwrap();
    let chat = sent["conversation_id"].as_str().unwrap();

    for (method, path, body) in [
        (
            Method::POST,
            format!("{uri}/messages"),
            Some(text("+6281234567890", "x")),
        ),
        (Method::GET, format!("/v1/messages/{id}"), None),
        (
            Method::POST,
            format!("/v1/messages/{id}/retry"),
            Some(json!({"accept_duplicate": true})),
        ),
        (Method::GET, format!("/v1/conversations/{chat}"), None),
        (
            Method::GET,
            format!("/v1/conversations/{chat}/messages"),
            None,
        ),
    ] {
        bob.send(method, &path, body).await.err(404, "NOT_FOUND");
    }
    let session_id = uri.rsplit('/').next().unwrap();
    for path in [
        "/v1/messages".to_owned(),
        "/v1/conversations".to_owned(),
        format!("/v1/messages?session_id={session_id}"),
        format!("/v1/messages?conversation_id={chat}"),
    ] {
        assert_eq!(bob.get(&path).await.ok(), json!([]), "{path}");
    }
    // IDs of another tenant are as good as unknown ones.
    bob.post(&format!("{theirs}/messages"), text(chat, "x"))
        .await
        .err(422, "VALIDATION_ERROR");
    let mut answer = text("+6281234567890", "x");
    answer["reply_to"] = json!(id);
    bob.post(&format!("{theirs}/messages"), answer)
        .await
        .err(422, "VALIDATION_ERROR");
    f.cleanup().await;
}

/// Messages counted per month, oldest month first.
async fn counted(f: &Fixture, tenant: Uuid) -> Vec<i64> {
    sqlx::query_scalar("SELECT messages FROM message_usage WHERE tenant_id = $1 ORDER BY period")
        .bind(tenant)
        .fetch_all(f.sql())
        .await
        .unwrap()
}

#[tokio::test]
async fn concurrent_messages_stop_at_the_monthly_quota() {
    let f = Fixture::ready().await;
    let (a, b) = (f.tenant("alpha").await, f.tenant("beta").await);
    f.member(a, "a@example.com", "owner").await;
    f.member(b, "b@example.com", "owner").await;
    let mut alice = f.login("a@example.com").await;
    let mut bob = f.login("b@example.com").await;
    let uris = [session(&mut alice).await, session(&mut alice).await];
    let theirs = session(&mut bob).await;
    // The override wins over the plan, which still applies to the other tenant.
    f.exec(
        "UPDATE tenants SET quota_overrides = '{\"max_messages_per_month\": 5}' WHERE id = $1",
        a,
    )
    .await;
    sqlx::query("UPDATE plans SET quotas = '{\"max_messages_per_month\": 1}'")
        .execute(f.sql())
        .await
        .unwrap();

    let mut requests = tokio::task::JoinSet::new();
    for n in 0..12 {
        let mut c = alice.with_header("idempotency-key", format!("order-{n}"));
        let uri = format!("{}/messages", uris[n % 2]);
        requests.spawn(async move { c.post(&uri, text("+6281234567890", "hello")).await });
    }
    let mut accepted = 0;
    while let Some(reply) = requests.join_next().await {
        let reply = reply.unwrap();
        if reply.status.as_u16() == 202 {
            accepted += 1;
        } else {
            let d = reply.err(429, "QUOTA_EXCEEDED");
            assert_eq!(
                (&d["quota"], &d["limit"]),
                (&json!("max_messages_per_month"), &json!(5))
            );
        }
    }
    assert_eq!(accepted, 5);
    assert_eq!(counted(&f, a).await, [5]);
    let stored = alice.get("/v1/messages").await.ok();
    assert_eq!(stored.as_array().unwrap().len(), 5);

    assert_eq!(counted(&f, b).await, Vec::<i64>::new());
    let uri = format!("{theirs}/messages");
    bob.post(&uri, text("+6281234567890", "x")).await.ok();
    let d = bob.post(&uri, text("+6281234567890", "x")).await;
    assert_eq!(d.err(429, "QUOTA_EXCEEDED")["limit"], 1);
    assert_eq!(counted(&f, b).await, [1]);
    assert_eq!(counted(&f, a).await, [5]);
    f.cleanup().await;
}

#[tokio::test]
async fn a_message_counts_once_for_the_quota_of_its_month() {
    let f = Fixture::ready().await;
    let t = f.tenant("alpha").await;
    f.member(t, "owner@example.com", "owner").await;
    let staff = f.user("staff@example.com").await;
    f.platform(staff, "platform_admin").await;
    let mut admin = f.login_step_up("staff@example.com").await;
    let mut c = f.login("owner@example.com").await;
    let uri = session(&mut c).await;
    let (one, bulk) = (format!("{uri}/messages"), format!("{uri}/messages/bulk"));
    let hello = || text("+6281234567890", "hello");
    let many = |n: usize| json!({ "messages": vec![hello(); n] });
    let quotas = format!("/admin/v1/tenants/{}/quotas", common::ten(t));

    // Without a limit messages are counted too: repeated requests once, refused ones never.
    let mut keyed = c.with_header("idempotency-key", "order-1");
    let first = keyed.post(&one, hello()).await.ok();
    keyed.post(&one, hello()).await.ok();
    c.post(&one, text("0812", "x"))
        .await
        .err(422, "VALIDATION_ERROR");
    c.post(
        &bulk,
        json!({"messages": [hello(), text("+6281234567890", " ")]}),
    )
    .await
    .err(422, "VALIDATION_ERROR");
    c.post(&bulk, many(2)).await.ok();
    assert_eq!(counted(&f, t).await, [3]);

    let set = |limit: Value| json!({"set": {"max_messages_per_month": limit}, "reason": "x"});
    let usage = |data: &Value| {
        let all = data["quotas"].as_array().unwrap();
        let found = all.iter().find(|q| q["key"] == "max_messages_per_month");
        found.unwrap().clone()
    };
    let data = admin.patch(&quotas, set(json!(5))).await.ok();
    let status = usage(&data);
    assert_eq!(
        (&status["used"], &status["effective_limit"]),
        (&json!(3), &json!(5))
    );

    // All of a bulk request or nothing, and a refused request does not use up its key.
    let mut keyed = c.with_header("idempotency-key", "order-2");
    let d = keyed.post(&bulk, many(3)).await.err(429, "QUOTA_EXCEEDED");
    assert_eq!(
        d,
        json!({"quota": "max_messages_per_month", "limit": 5, "resets_at": status["resets_at"]})
    );
    let resets_at = d["resets_at"].as_str().unwrap();
    assert!(resets_at.ends_with("-01T00:00:00Z"), "{resets_at}");
    assert_eq!(counted(&f, t).await, [3]);
    keyed.post(&bulk, many(2)).await.ok();
    c.post(&one, hello()).await.err(429, "QUOTA_EXCEEDED");

    // Used up: an answer can still be repeated and a failed message sent again, uncounted. A
    // limit below the use changes nothing about that.
    let data = admin.patch(&quotas, set(json!(0))).await.ok();
    assert_eq!(usage(&data)["used"], 5);
    let mut keyed = c.with_header("idempotency-key", "order-1");
    let again = keyed.post(&one, hello()).await.ok();
    assert_eq!(again["id"], first["id"]);
    f.exec(
        "UPDATE messages SET status = 'FAILED' WHERE tenant_id = $1",
        t,
    )
    .await;
    let retry = format!("/v1/messages/{}/retry", first["id"].as_str().unwrap());
    c.post(&retry, json!({})).await.ok();
    c.post(&one, hello()).await.err(429, "QUOTA_EXCEEDED");
    assert_eq!(counted(&f, t).await, [5]);

    // A new month starts at zero, and the old one stays.
    admin.patch(&quotas, set(json!(1))).await.ok();
    f.exec(
        "UPDATE message_usage SET period = (period - interval '1 month')::date WHERE tenant_id = $1",
        t,
    )
    .await;
    let data = admin.get(&quotas).await.ok();
    assert_eq!(usage(&data)["used"], 0);
    c.post(&one, hello()).await.ok();
    c.post(&one, hello()).await.err(429, "QUOTA_EXCEEDED");
    assert_eq!(counted(&f, t).await, [5, 1]);
    f.cleanup().await;
}
