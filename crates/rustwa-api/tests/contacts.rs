//! Contacts, their fields and tags, over HTTP and under row-level security.

mod common;

use std::collections::BTreeSet;

use common::{Client, Fixture, confirmed};
use http::Method;
use rustwa_api::{AppState, BuildInfo};
use rustwa_core::{IdPrefix, PrefixedId};
use serde_json::{Value, json};
use uuid::Uuid;

const URI: &str = "/v1/contacts";
const PHONE: &str = "+6281200000001";

/// Instance with a workspace in Indonesia, and its owner with a recent confirmation.
async fn workspace() -> (Fixture, Uuid, Client) {
    let f = Fixture::ready().await;
    let t = f.tenant("alpha").await;
    f.exec(
        "UPDATE tenants SET country = 'ID', default_timezone = 'Asia/Jakarta' WHERE id = $1",
        t,
    )
    .await;
    f.member(t, "owner@example.com", "owner").await;
    let c = f.login_step_up("owner@example.com").await;
    (f, t, c)
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_owned()
}

fn uuid(prefix: IdPrefix, v: &Value) -> Uuid {
    PrefixedId::parse_with(prefix, v["id"].as_str().unwrap()).unwrap()
}

async fn add(c: &mut Client, body: Value) -> Value {
    c.post(URI, body).await.ok()
}

async fn key(f: &Fixture, owner: &mut Client, permissions: &[&str]) -> Client {
    let body = json!({"name": "k", "permissions": permissions});
    let key = owner.post("/v1/api-keys", body).await.ok();
    f.client().bearer(key["secret"].as_str().unwrap())
}

async fn names(c: &mut Client, query: &str) -> Vec<String> {
    let found = c.get(&format!("{URI}?{query}")).await.ok();
    let found = found.as_array().unwrap().iter();
    found
        .map(|c| c["name"].as_str().unwrap_or("-").to_owned())
        .collect()
}

#[tokio::test]
async fn a_contact_from_beginning_to_end() {
    let (f, _, mut c) = workspace().await;
    let made = c
        .post(
            URI,
            json!({
                "phone_number": "0812-0000-0001", "email": "Ani@Example.com", "name": " Ani Wijaya ",
                "identities": [{"type": "username", "value": "@Ani"}], "city": "Bandung",
                "birthday": "1990-04-30", "notes": "Likes blue", "locale": "id",
            }),
        )
        .await;
    assert_eq!(made.status, 201);
    let made = made.ok();
    for (field, value) in [
        ("phone_number", json!(PHONE)),
        ("email", json!("ani@example.com")),
        ("name", json!("Ani Wijaya")),
        (
            "identities",
            json!([{"type": "username", "value": "ani", "provider": null}]),
        ),
        ("timezone", json!("Asia/Jakarta")),
        ("timezone_guessed", json!(true)),
        ("birthday", json!("1990-04-30")),
        ("notes", json!("Likes blue")),
        ("notes_error", Value::Null),
        ("source", json!("manual")),
        ("status", json!("active")),
        ("consent_status", json!("unknown")),
        ("country", Value::Null),
        ("custom_fields", json!({})),
        ("tags", json!([])),
    ] {
        assert_eq!(made[field], value, "{field}");
    }
    let uri = format!("{URI}/{}", id(&made));
    assert_eq!(c.get(&uri).await.ok(), made);

    // Absent keeps, null removes.
    let patch = json!({"name": "Ani W", "city": null, "timezone": "Asia/Makassar"});
    let changed = c.patch(&uri, patch).await.ok();
    assert_eq!(changed["name"], "Ani W");
    assert_eq!(changed["city"], Value::Null);
    assert_eq!(changed["notes"], "Likes blue");
    assert_eq!(changed["phone_number"], PHONE);
    assert_eq!(changed["timezone_guessed"], false);
    // Nothing new, nothing recorded.
    c.patch(&uri, json!({"name": "Ani W"})).await.ok();
    c.patch(&uri, json!({})).await.ok();
    assert_eq!(f.audit_count("contact.updated").await, 1);

    // One identity has to remain.
    let gone = json!({"phone_number": null, "email": null, "identities": []});
    let d = c.patch(&uri, gone).await.err(422, "VALIDATION_ERROR");
    assert_eq!(d, json!({"identities": "required"}));
    c.patch(&uri, json!({"phone_number": null, "email": null}))
        .await
        .ok();
    // The number is free again.
    let other = add(&mut c, json!({"phone_number": PHONE})).await;
    let d = c.patch(&uri, json!({"phone_number": PHONE})).await;
    let d = d.err(409, "CONFLICT");
    assert_eq!(d["contact_id"], other["id"]);

    for bad in [
        json!({"identities": null}),
        json!({"status": null}),
        json!({"custom_fields": null}),
        json!({"status": "asleep"}),
        json!({"consent_status": "opted_in"}),
        json!({"source": "import"}),
        json!({"id": "con_x"}),
    ] {
        c.patch(&uri, bad.clone())
            .await
            .err(422, "VALIDATION_ERROR");
        let mut new = bad;
        new["phone_number"] = json!("+6281200000077");
        if !new.as_object().unwrap().values().any(Value::is_null) {
            c.post(URI, new).await.err(422, "VALIDATION_ERROR");
        }
    }

    // The audit log knows which fields, not what was in them.
    let log: Vec<(String, Value)> = sqlx::query_as(
        "SELECT action, metadata FROM audit_logs WHERE resource_type = 'contact' ORDER BY id",
    )
    .fetch_all(f.sql())
    .await
    .unwrap();
    assert_eq!(log[0].0, "contact.created");
    assert_eq!(log[1].1["fields"], json!(["name", "city", "timezone"]));
    let text = format!("{log:?}");
    for private in ["Ani", "ani", "8120000", "Bandung", "blue"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
    f.cleanup().await;
}

#[tokio::test]
async fn a_deleted_contact_frees_its_identities() {
    let (f, _, mut c) = workspace().await;
    let body = json!({"phone_number": PHONE, "email": "a@example.com", "name": "Ani"});
    let old = add(&mut c, body.clone()).await;
    let tag = c.post("/v1/tags", json!({"name": "vip"})).await.ok();
    let uri = format!("{URI}/{}", id(&old));
    c.post(&format!("{uri}/tags"), json!({"tag_ids": [tag["id"]]}))
        .await
        .ok();
    c.delete(&uri).await.ok();
    for reply in [
        c.get(&uri).await,
        c.patch(&uri, json!({"name": "x"})).await,
        c.delete(&uri).await,
        c.post(&format!("{uri}/tags"), json!({"tag_ids": [tag["id"]]}))
            .await,
    ] {
        reply.err(404, "NOT_FOUND");
    }
    for query in [
        "",
        "q=ani",
        "status=active",
        &format!("tag_id={}", id(&tag)),
    ] {
        assert!(names(&mut c, query).await.is_empty(), "{query}");
    }
    let new = add(&mut c, body).await;
    assert_ne!(new["id"], old["id"]);
    assert_eq!(new["tags"], json!([]));
    // The record stays, without anything that leads to it.
    let (rows, hidden, identities): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(deleted_at), (SELECT count(*) FROM contact_identities)
         FROM contacts",
    )
    .fetch_one(f.sql())
    .await
    .unwrap();
    assert_eq!((rows, hidden, identities), (2, 1, 2));
    f.cleanup().await;
}

#[tokio::test]
async fn duplicates_name_the_contact_that_exists() {
    let (f, _, mut c) = workspace().await;
    let first = add(
        &mut c,
        json!({
            "phone_number": PHONE, "email": "a@example.com",
            "identities": [{"type": "external", "value": "1001", "provider": "shop"},
                           {"type": "wa_id", "value": "6281200000001"}],
        }),
    )
    .await;
    for (body, identity) in [
        (json!({"phone_number": "081200000001"}), "phone_e164"),
        (json!({"email": "A@example.com"}), "email"),
        (
            json!({"identities": [{"type": "wa_id", "value": "6281200000001"}]}),
            "wa_id",
        ),
        (
            json!({"identities": [{"type": "external", "value": "1001", "provider": "shop"}]}),
            "external",
        ),
    ] {
        let d = c.post(URI, body).await.err(409, "CONFLICT");
        let expected =
            json!({"reason": "contact_exists", "contact_id": first["id"], "identity": identity});
        assert_eq!(d, expected);
    }
    // The same ID in another system, and in none.
    for provider in [json!("crm"), Value::Null] {
        let other = json!({"type": "external", "value": "1001", "provider": provider});
        add(&mut c, json!({"identities": [other]})).await;
        let again = c.post(URI, json!({"identities": [other]})).await;
        again.err(409, "CONFLICT");
    }
    // A refused contact leaves nothing behind.
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM contacts")
        .fetch_one(f.sql())
        .await
        .unwrap();
    assert_eq!(left, 3);
    f.cleanup().await;
}

#[tokio::test]
async fn the_same_number_at_the_same_time() {
    let (f, _, mut c) = workspace().await;
    let mut requests = Vec::new();
    for n in 0..8 {
        let mut c = c.clone();
        // Half of them share the address as well, in another order of fields.
        let body = if n % 2 == 0 {
            json!({"phone_number": PHONE, "email": "a@example.com"})
        } else {
            json!({"email": format!("{n}@example.com"), "phone_number": "081200000001"})
        };
        requests.push(tokio::spawn(async move { c.post(URI, body).await }));
    }
    let (mut created, mut refused) = (Vec::new(), Vec::new());
    for request in requests {
        let reply = request.await.unwrap();
        if reply.status == 201 {
            created.push(id(&reply.ok()));
        } else {
            let d = reply.err(409, "CONFLICT");
            refused.push(d["contact_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!((created.len(), refused.len()), (1, 7));
    assert!(refused.iter().all(|r| *r == created[0]));

    // Two contacts that want each other's number get an answer, not a deadlock.
    let two = add(&mut c, json!({"phone_number": "+6281200000002"})).await;
    for _ in 0..5 {
        let swap = [(&created[0], "+6281200000002"), (&id(&two), PHONE)].map(|(id, number)| {
            let (mut c, uri) = (c.clone(), format!("{URI}/{id}"));
            let body = json!({"phone_number": number});
            tokio::spawn(async move { c.patch(&uri, body).await })
        });
        for request in swap {
            request.await.unwrap().err(409, "CONFLICT");
        }
    }
    f.cleanup().await;
}

#[tokio::test]
async fn numbers_need_a_country() {
    let (f, t, mut c) = workspace().await;
    let settings = "/v1/contact-settings";
    let inherited = json!({"default_country": "ID", "inherited": true});
    assert_eq!(c.get(settings).await.ok(), inherited);
    let changed = c.patch(settings, json!({"default_country": "sg"})).await;
    let expected = json!({"default_country": "SG", "inherited": false});
    assert_eq!(changed.ok(), expected);
    assert_eq!(c.patch(settings, json!({})).await.ok(), expected);
    let made = add(&mut c, json!({"phone_number": "8123 4567"})).await;
    assert_eq!(made["phone_number"], "+6581234567");
    assert_eq!(made["timezone"], "Asia/Singapore");
    for bad in ["XX", "", "AQ", "62"] {
        let d = c.patch(settings, json!({"default_country": bad})).await;
        assert_eq!(
            d.err(422, "VALIDATION_ERROR"),
            json!({"default_country": "invalid"})
        );
    }
    let back = c.patch(settings, json!({"default_country": null})).await;
    assert_eq!(back.ok(), inherited);
    assert_eq!(f.audit_count("contact_settings.changed").await, 2);

    f.exec("UPDATE tenants SET country = NULL WHERE id = $1", t)
        .await;
    for (number, reason) in [
        ("081200000001", "country_required"),
        ("+62812", "invalid"),
        ("call me", "invalid"),
    ] {
        let reply = c.post(URI, json!({"phone_number": number})).await;
        // The number is not repeated.
        assert!(!reply.body.to_string().contains(number));
        let d = reply.err(422, "VALIDATION_ERROR");
        assert_eq!(d, json!({"phone_number": reason}));
    }
    add(&mut c, json!({"phone_number": PHONE})).await;
    f.cleanup().await;
}

#[tokio::test]
async fn custom_fields_follow_their_definitions() {
    let (f, _, mut c) = workspace().await;
    let fields = "/v1/contact-fields";
    let early = add(&mut c, json!({"phone_number": PHONE})).await;
    let mut ids = Vec::new();
    for body in [
        json!({"key": "level", "label": "Level", "type": "choice", "options": ["Gold", "Silver"],
               "required": true}),
        json!({"key": "debt", "label": "Debt", "type": "number"}),
        json!({"key": "due", "label": "Due", "type": "date"}),
        json!({"key": "reseller", "label": "Reseller", "type": "boolean"}),
        json!({"key": "note", "label": "Note", "type": "text"}),
    ] {
        ids.push(id(&c.post(fields, body).await.ok()));
    }
    let all = c.get(fields).await.ok();
    assert_eq!(all.as_array().unwrap().len(), 5);
    assert_eq!(all[0]["options"], json!(["Gold", "Silver"]));
    for bad in [
        json!({"key": "Level", "label": "x", "type": "text"}),
        json!({"key": "x", "label": " ", "type": "text"}),
        json!({"key": "x", "label": "x", "type": "json"}),
        json!({"key": "x", "label": "x", "type": "choice"}),
        json!({"key": "x", "label": "x", "type": "text", "options": ["a"]}),
    ] {
        c.post(fields, bad).await.err(422, "VALIDATION_ERROR");
    }
    let taken = json!({"key": "level", "label": "x", "type": "text"});
    let d = c.post(fields, taken.clone()).await.err(409, "CONFLICT");
    assert_eq!(d["reason"], "key_taken");

    // A new contact has to be complete, one from before can stay as it is.
    let new = |values: Value| json!({"phone_number": "+6281200000002", "custom_fields": values});
    let d = c.post(URI, new(json!({"debt": "much", "x": 1}))).await;
    let expected = json!({"level": "required", "debt": "invalid", "x": "unknown"});
    assert_eq!(d.err(422, "VALIDATION_ERROR")["custom_fields"], expected);
    let values = json!({"level": "Gold", "debt": 12.5, "due": "2027-02-01", "reseller": true,
                        "note": "a\nb"});
    let made = add(&mut c, new(values.clone())).await;
    assert_eq!(made["custom_fields"], values);
    let old = format!("{URI}/{}", id(&early));
    c.patch(&old, json!({"name": "Early"})).await.ok();
    c.patch(&old, json!({"custom_fields": {"debt": 1}}))
        .await
        .ok();

    let uri = format!("{URI}/{}", id(&made));
    let set = async |c: &mut Client, values: Value| {
        let body = json!({"custom_fields": values});
        c.patch(&uri, body).await
    };
    let after = set(&mut c, json!({"debt": null, "note": "c"})).await.ok();
    let expected = json!({"level": "Gold", "due": "2027-02-01", "reseller": true, "note": "c"});
    assert_eq!(after["custom_fields"], expected);
    let d = set(&mut c, json!({"level": null})).await;
    let d = d.err(422, "VALIDATION_ERROR");
    assert_eq!(d["custom_fields"], json!({"level": "required"}));

    // An option that is gone keeps its values, but takes no new ones.
    let level = format!("{fields}/{}", ids[0]);
    let options = json!({"options": ["Silver", "Bronze"], "required": false});
    c.patch(&level, options).await.ok();
    for fixed in [
        json!({"type": "text"}),
        json!({"key": "x"}),
        json!({"label": null}),
    ] {
        c.patch(&level, fixed).await.err(422, "VALIDATION_ERROR");
    }
    let after = set(&mut c, json!({"note": null})).await.ok();
    assert_eq!(after["custom_fields"]["level"], "Gold");
    let d = set(&mut c, json!({"level": "Gold"})).await;
    let d = d.err(422, "VALIDATION_ERROR");
    assert_eq!(d["custom_fields"], json!({"level": "not_an_option"}));

    // Deleted values do not come back with a field of the same name, and the next change of the
    // custom fields removes them for good.
    c.delete(&level).await.ok();
    c.get(&level).await.err(404, "NOT_FOUND");
    c.post(fields, taken).await.ok();
    let shown = c.get(&uri).await.ok()["custom_fields"].clone();
    assert_eq!(shown, json!({"due": "2027-02-01", "reseller": true}));
    let stored = async || -> String {
        sqlx::query_scalar("SELECT custom_fields::text FROM contacts WHERE id = $1")
            .bind(uuid(IdPrefix::Contact, &made))
            .fetch_one(f.sql())
            .await
            .unwrap()
    };
    assert!(stored().await.contains("Gold"));
    set(&mut c, json!({"debt": 2})).await.ok();
    assert!(!stored().await.contains("Gold"));

    // 5 exist.
    for n in 0..45 {
        let body = json!({"key": format!("f{n}"), "label": "x", "type": "text"});
        c.post(fields, body).await.ok();
    }
    let body = json!({"key": "one_more", "label": "x", "type": "text"});
    let d = c.post(fields, body).await.err(429, "QUOTA_EXCEEDED");
    assert_eq!(d, json!({"quota": "max_contact_fields", "limit": 50}));
    f.cleanup().await;
}

#[tokio::test]
async fn tags() {
    let (f, _, mut c) = workspace().await;
    let mut tag = async |name: &str| {
        let body = json!({"name": name, "color": "#0EA5E9"});
        c.post("/v1/tags", body).await.ok()
    };
    let (vip, shop) = (tag("VIP").await, tag("shop").await);
    assert_eq!(vip["color"], "#0ea5e9");
    let d = c.post("/v1/tags", json!({"name": " vip "})).await;
    assert_eq!(d.err(409, "CONFLICT")["reason"], "name_taken");
    let listed = c.get("/v1/tags?limit=1").await;
    assert_eq!(listed.body["meta"]["has_more"], true);
    assert_eq!(listed.ok()[0]["name"], "shop");

    let body = json!({"phone_number": PHONE, "name": "Ani", "tag_ids": [vip["id"]]});
    let made = add(&mut c, body).await;
    assert_eq!(made["tags"][0]["name"], "VIP");
    add(
        &mut c,
        json!({"phone_number": "+6281200000002", "name": "Budi"}),
    )
    .await;
    let uri = format!("{URI}/{}/tags", id(&made));
    let both = json!({"tag_ids": [shop["id"], vip["id"], vip["id"]]});
    for _ in 0..2 {
        let after = c.post(&uri, both.clone()).await.ok();
        assert_eq!(after["tags"].as_array().unwrap().len(), 2);
    }
    assert_eq!(f.audit_count("contact.tags_added").await, 1);
    let nowhere = PrefixedId::new(IdPrefix::Tag).to_string();
    for (ids, reason) in [
        (json!([]), "required"),
        (json!([shop["id"], nowhere]), "unknown"),
    ] {
        let d = c.post(&uri, json!({"tag_ids": ids})).await;
        assert_eq!(d.err(422, "VALIDATION_ERROR")["tag_ids"], reason);
    }
    let by_tag = format!("tag_id={}", id(&shop));
    assert_eq!(names(&mut c, &by_tag).await, ["Ani"]);
    let one = format!("{uri}/{}", id(&shop));
    let after = c.delete(&one).await.ok();
    assert_eq!(after["tags"].as_array().unwrap().len(), 1);
    c.delete(&one).await.err(404, "NOT_FOUND");
    assert!(names(&mut c, &by_tag).await.is_empty());

    let vip = format!("/v1/tags/{}", id(&vip));
    let renamed = json!({"name": "Gold", "color": null});
    let renamed = c.patch(&vip, renamed).await.ok();
    assert_eq!(
        (&renamed["name"], &renamed["color"]),
        (&json!("Gold"), &Value::Null)
    );
    c.delete(&vip).await.ok();
    let contact = c.get(&format!("{URI}/{}", id(&made))).await.ok();
    assert_eq!(contact["tags"], json!([]));

    // At most 50 on one contact, also when they come one by one.
    let mut ids = Vec::new();
    for n in 0..51 {
        ids.push(id(&c
            .post("/v1/tags", json!({"name": format!("t{n}")}))
            .await
            .ok()));
    }
    let d = c.post(&uri, json!({"tag_ids": ids})).await;
    assert_eq!(d.err(422, "VALIDATION_ERROR")["tag_ids"], "too_many");
    c.post(&uri, json!({"tag_ids": &ids[..50]})).await.ok();
    let d = c.post(&uri, json!({"tag_ids": &ids[50..]})).await;
    assert_eq!(d.err(422, "VALIDATION_ERROR")["tag_ids"], "too_many");
    f.cleanup().await;
}

#[tokio::test]
async fn finding_contacts() {
    let (f, _, mut c) = workspace().await;
    for (name, phone, email, status) in [
        (
            "Ani Al-Farisi",
            "+6281200000001",
            "ani@toko.example",
            "active",
        ),
        (
            "Budi Santoso",
            "+6281300000002",
            "budi@mail.example",
            "blocked",
        ),
        ("Анна Ани", "+12015550123", "anna@mail.example", "active"),
    ] {
        let body = json!({"name": name, "phone_number": phone, "email": email, "status": status});
        add(&mut c, body).await;
    }
    let (ani, budi, anna) = ("Ani Al-Farisi", "Budi Santoso", "Анна Ани");
    for (query, expected) in [
        ("", vec![anna, budi, ani]),
        ("q=ANI", vec![ani]),
        ("q=an", vec![anna, ani]),
        ("q=farisi%20ani", vec![ani]),
        ("q=%D0%B0%D0%BD%D0%B8", vec![anna]),
        ("q=santoso", vec![budi]),
        // Not in the middle of a word.
        ("q=toso", vec![]),
        ("q=ani%20budi", vec![]),
        ("q=mail.example", vec![anna, budi]),
        ("q=budi@mail", vec![budi]),
        ("q=0812", vec![ani]),
        ("q=%2B62%20813", vec![budi]),
        ("q=0813-0000-0002", vec![budi]),
        ("q=1201555", vec![anna]),
        ("status=blocked", vec![budi]),
        ("status=blocked&q=ani", vec![]),
        // Characters that mean something to LIKE.
        ("q=%25", vec![]),
        ("q=a_i", vec![]),
    ] {
        assert_eq!(names(&mut c, query).await, expected, "{query}");
    }
    for bad in [
        "status=x",
        "q=%00",
        "cursor=x",
        &format!("q={}", "x".repeat(101)),
    ] {
        let reply = c.get(&format!("{URI}?{bad}")).await;
        reply.err(422, "VALIDATION_ERROR");
    }

    let (mut seen, mut cursor) = (Vec::new(), String::new());
    loop {
        let page = c.get(&format!("{URI}?limit=2{cursor}")).await;
        let next = page.body["meta"]["next_cursor"].as_str().map(str::to_owned);
        seen.extend(page.ok().as_array().unwrap().iter().map(id));
        let Some(next) = next else { break };
        cursor = format!("&cursor={next}");
    }
    assert_eq!(seen.len(), 3);
    assert_eq!(seen.iter().collect::<BTreeSet<_>>().len(), 3);

    // The words follow the contact.
    let uri = format!("{URI}/{}", seen[2]);
    c.patch(&uri, json!({"name": "Dewi", "email": null}))
        .await
        .ok();
    assert!(names(&mut c, "q=farisi").await.is_empty());
    assert!(names(&mut c, "q=toko").await.is_empty());
    assert_eq!(names(&mut c, "q=dewi").await, ["Dewi"]);
    f.cleanup().await;
}

#[tokio::test]
async fn notes_are_encrypted_and_never_in_the_way() {
    let (f, _, mut c) = workspace().await;
    let one = json!({"phone_number": PHONE, "notes": "owes 5000"});
    let one = add(&mut c, one).await;
    let two = json!({"phone_number": "+6281200000002", "notes": "pays cash"});
    let two = add(&mut c, two).await;
    let dump: String = sqlx::query_scalar(
        "SELECT string_agg(encode(encrypted_notes, 'escape'), ' ') FROM contacts",
    )
    .fetch_one(f.sql())
    .await
    .unwrap();
    assert!(!dump.contains("owes") && !dump.contains("cash"));

    // Notes of one contact, moved to another.
    sqlx::query(
        "UPDATE contacts SET encrypted_notes = (SELECT encrypted_notes FROM contacts WHERE id = $2)
         WHERE id = $1",
    )
    .bind(uuid(IdPrefix::Contact, &one))
    .bind(uuid(IdPrefix::Contact, &two))
    .execute(f.sql())
    .await
    .unwrap();
    let listed = c.get(URI).await.ok();
    assert_eq!(listed[0]["notes"], "pays cash");
    assert_eq!(listed[1]["notes"], Value::Null);
    assert_eq!(listed[1]["notes_error"], "CONTENTS_UNREADABLE");

    // The same database without a master key.
    let state = AppState::new(
        f.state.pool().clone(),
        std::sync::Arc::new(rustwa_config::Config::default()),
        None,
        BuildInfo::default(),
        None,
        f.providers.clone(),
    );
    let mut bare = c.clone();
    bare.use_app(rustwa_api::router(state));
    let (uri, two) = (format!("{URI}/{}", id(&two)), id(&two));
    let d = bare.patch(&uri, json!({"notes": "new"})).await;
    let d = d.err(422, "CAPABILITY_NOT_SUPPORTED");
    assert_eq!(d["reason"], "master_key_missing");
    let new = json!({"phone_number": "+6281200000003", "notes": "new"});
    bare.post(URI, new)
        .await
        .err(422, "CAPABILITY_NOT_SUPPORTED");
    let listed = bare.get(URI).await.ok();
    assert_eq!(listed[0]["id"], two);
    assert_eq!(listed[0]["notes"], Value::Null);
    assert_eq!(listed[0]["notes_error"], "CAPABILITY_NOT_SUPPORTED");
    // Everything else works, and leaves the notes alone.
    bare.patch(&uri, json!({"name": "Budi"})).await.ok();
    add(&mut bare, json!({"phone_number": "+6281200000003"})).await;
    assert_eq!(c.get(&uri).await.ok()["notes"], "pays cash");
    let none = bare.patch(&uri, json!({"notes": null})).await.ok();
    assert_eq!(none["notes_error"], Value::Null);
    f.cleanup().await;
}

#[tokio::test]
async fn api_keys_confirm_and_read_only_with_permission() {
    let (f, _, mut c) = workspace().await;
    let everything = [
        "contact.read",
        "contact.write",
        "contact.delete",
        "contact.manage",
        "tag.manage",
    ];
    let mut k = key(&f, &mut c, &everything).await;
    let contact = add(&mut k, json!({"phone_number": PHONE, "name": "Ani"})).await;
    assert_eq!(contact["source"], "api");
    let tag = k.post("/v1/tags", json!({"name": "t"})).await.ok();
    let field = json!({"key": "k", "label": "K", "type": "text"});
    let field = k.post("/v1/contact-fields", field).await.ok();
    for (uri, action) in [
        (format!("{URI}/{}", id(&contact)), "contact.delete"),
        (format!("/v1/tags/{}", id(&tag)), "tag.delete"),
        (
            format!("/v1/contact-fields/{}", id(&field)),
            "contact_field.delete",
        ),
    ] {
        let d = k.delete(&uri).await.err(409, "CONFIRMATION_REQUIRED");
        assert_eq!(d["action"], action);
        k.get(&uri).await.ok();
        confirmed(&k, &d).delete(&uri).await.ok();
        k.get(&uri).await.err(404, "NOT_FOUND");
    }

    // A key for a sign-up form can add contacts, but not look at them by changing nothing.
    let mut form = key(&f, &mut c, &["contact.write"]).await;
    let made = add(&mut form, json!({"phone_number": PHONE})).await;
    let uri = format!("{URI}/{}", id(&made));
    form.get(&uri).await.err(403, "FORBIDDEN");
    let tags = format!("{uri}/tags");
    let nowhere = format!("{tags}/{}", PrefixedId::new(IdPrefix::Tag));
    for reply in [
        form.patch(&uri, json!({})).await,
        form.post(&tags, json!({"tag_ids": [tag["id"]]})).await,
        form.delete(&nowhere).await,
    ] {
        let d = reply.err(403, "FORBIDDEN");
        assert_eq!(d["required"], "contact.read");
    }
    f.cleanup().await;
}

#[tokio::test]
async fn another_workspace_sees_and_changes_nothing() {
    let (f, a, mut alice) = workspace().await;
    let b = f.tenant("beta").await;
    f.member(b, "bob@example.com", "owner").await;
    let mut bob = f.login_step_up("bob@example.com").await;
    let contact = json!({"phone_number": PHONE, "name": "Ani", "notes": "secret"});
    let hers = add(&mut alice, contact.clone()).await;
    let tag = alice.post("/v1/tags", json!({"name": "vip"})).await.ok();
    let field = json!({"key": "k", "label": "K", "type": "text"});
    let field_of = alice.post("/v1/contact-fields", field.clone()).await.ok();

    // The same number, tag, and field are not taken there.
    let his = add(&mut bob, contact).await;
    bob.post("/v1/tags", json!({"name": "vip"})).await.ok();
    bob.post("/v1/contact-fields", field).await.ok();
    for query in ["", "?q=ani", &format!("?tag_id={}", id(&tag))] {
        let seen = bob.get(&format!("{URI}{query}")).await.ok();
        assert!(
            seen.as_array()
                .unwrap()
                .iter()
                .all(|c| c["id"] == his["id"])
        );
    }
    let uri = format!("{URI}/{}", id(&hers));
    let tag_uri = format!("/v1/tags/{}", id(&tag));
    let field_uri = format!("/v1/contact-fields/{}", id(&field_of));
    for (method, uri, body) in [
        (Method::GET, uri.clone(), None),
        (Method::PATCH, uri.clone(), Some(json!({"name": "x"}))),
        (Method::DELETE, uri.clone(), None),
        (
            Method::POST,
            format!("{uri}/tags"),
            Some(json!({"tag_ids": [tag["id"]]})),
        ),
        (Method::GET, tag_uri.clone(), None),
        (Method::PATCH, tag_uri.clone(), Some(json!({"name": "x"}))),
        (Method::DELETE, tag_uri, None),
        (
            Method::PATCH,
            field_uri.clone(),
            Some(json!({"label": "x"})),
        ),
        (Method::DELETE, field_uri, None),
    ] {
        bob.send(method, &uri, body).await.err(404, "NOT_FOUND");
    }
    let foreign_tag = json!({"tag_ids": [tag["id"]]});
    let d = bob
        .post(&format!("{URI}/{}/tags", id(&his)), foreign_tag)
        .await;
    assert_eq!(d.err(422, "VALIDATION_ERROR")["tag_ids"], "unknown");
    assert_eq!(alice.get(&uri).await.ok(), hers);

    // Nor can a row point into the other workspace, whoever writes it.
    let his = uuid(IdPrefix::Contact, &his);
    let tag = uuid(IdPrefix::Tag, &tag);
    for sql in [
        "INSERT INTO contact_tags (tenant_id, contact_id, tag_id) VALUES ($1, $2, $3)",
        "INSERT INTO contact_identities (id, tenant_id, contact_id, type, value)
         VALUES ($3, $1, $2, 'wa_id', 'x')",
        "INSERT INTO contact_search_terms (tenant_id, contact_id, term)
         SELECT $1, $2, 'x' WHERE $3::uuid IS NOT NULL",
    ] {
        let result = sqlx::query(sql)
            .bind(a)
            .bind(his)
            .bind(tag)
            .execute(f.sql())
            .await;
        let error = result.unwrap_err();
        let error = error.as_database_error().unwrap();
        assert!(error.is_foreign_key_violation(), "{sql}: {error}");
    }
    f.cleanup().await;
}
