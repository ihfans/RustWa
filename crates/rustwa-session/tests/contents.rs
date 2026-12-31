//! Message contents and files at rest: encrypted, bound to their place, and readable from before.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use common::{World, tenant};
use rustwa_core::{Error, ErrorCode, new_uuid};
use rustwa_crypto::{FileKms, KeyManagementProvider, KeyRing, MasterKey};
use rustwa_media::{Incoming, MediaFile, MediaService, Origin, Rejected, Store, files};
use rustwa_messaging::backfill::{self, Progress};
use rustwa_messaging::idempotency::{self, Begin};
use rustwa_messaging::messages::{self, Message, MessageStatus, NewMessage, Priority, Target};
use rustwa_messaging::queue::{self, Next};
use rustwa_messaging::{Content, conversations, view};
use rustwa_provider::{CapabilitySet, InboundContent, InboundMessage};
use rustwa_storage::contents::{ContentKeys, PURPOSE_MEDIA, PURPOSE_MESSAGES, is_unreadable};
use rustwa_storage::test_support::TestDb;
use rustwa_storage::{MIGRATOR, encryption_keys};
use rustwa_tenancy::{PlatformAccess, TenantContext, TenantTx, platform_tx, tenant_tx};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

const SECRET: &str = "the parcel is under the bench";
const NAME: &str = "Siti Rahayu";
const FILE_NAME: &str = "salary-slip.txt";

fn text(body: &str) -> NewMessage {
    NewMessage {
        to: Target::Phone("+628123456789".parse().unwrap()),
        content: Content::Text { body: body.into() },
        reply_to: None,
        priority: Priority::Normal,
        ttl_seconds: 3600,
    }
}

fn kms(b: u8) -> FileKms {
    let encoded = base64::engine::general_purpose::STANDARD.encode([b; 32]);
    FileKms::new(&MasterKey::from_base64(encoded.as_bytes()).unwrap())
}

async fn session_of(w: &World, ctx: &TenantContext) -> Uuid {
    let id = new_uuid();
    for sql in [
        "INSERT INTO provider_accounts (id, tenant_id, provider_type) VALUES ($2, $1, 'sandbox')",
        "INSERT INTO sessions (id, tenant_id, provider_account_id, provider_type, name)
         VALUES ($2, $1, $2, 'sandbox', 's')",
    ] {
        let query = sqlx::query(sql).bind(ctx.tenant_id()).bind(id);
        query.execute(w.db.pool()).await.unwrap();
    }
    id
}

impl World {
    async fn tx(&self) -> TenantTx {
        tenant_tx(&self.app, &self.ctx).await.unwrap()
    }

    async fn queue(&self, ctx: &TenantContext, session: Uuid, body: &str) -> Uuid {
        let mut tx = tenant_tx(&self.app, ctx).await.unwrap();
        let (keys, all) = (&mut self.keys(), CapabilitySet::all());
        let message = messages::enqueue(&mut tx, keys, session, all, &text(body)).await;
        tx.commit().await.unwrap();
        message.unwrap().id
    }

    async fn receive(&self, session: Uuid, body: &str) {
        let content = InboundContent::Text(body.to_owned().into());
        let from = "+628123456789".parse().unwrap();
        let message = InboundMessage::new("x".into(), from, content, OffsetDateTime::now_utc())
            .with_sender_name(NAME.into());
        let mut tx = self.tx().await;
        queue::receive(&mut tx, &mut self.keys(), session, &message, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn read(&self, id: Uuid) -> Result<Message, Error> {
        messages::get(&mut self.tx().await, &mut self.keys(), id).await
    }

    async fn save(&self) -> MediaFile {
        self.media.save(&self.ctx, file()).await.unwrap()
    }

    async fn file(&self, id: Uuid) -> MediaFile {
        let mut tx = self.tx().await;
        files::get(&mut tx, &mut self.keys(), id).await.unwrap()
    }

    fn object(&self, id: Uuid, suffix: &str) -> PathBuf {
        self.files.path().join(format!(
            "tenants/{}/media/{}{suffix}",
            self.ctx.tenant_id().simple(),
            id.simple()
        ))
    }

    /// Rows of the tables that show `text`, as it is or inside binary data.
    async fn showing(&self, text: &str) -> i64 {
        let mut rows = 0;
        for table in [
            "messages",
            "conversations",
            "idempotency_keys",
            "media_files",
            "events",
        ] {
            let sql = format!(
                "SELECT count(*) FROM {table} t
                 WHERE strpos(t::text, $1) > 0 OR strpos(t::text, encode($1::bytea, 'hex')) > 0"
            );
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(text)
                .fetch_one(self.db.pool())
                .await
                .unwrap();
            rows += count;
        }
        rows
    }

    async fn backfill(&self) -> Progress {
        backfill::encrypt_old(&self.app, &*self.kms, &self.media)
            .await
            .unwrap()
    }
}

fn file() -> Incoming {
    Incoming {
        data: Arc::<[u8]>::from(SECRET.as_bytes()).into(),
        origin: Origin::Upload,
        declared_type: Some("text/plain".into()),
        file_name: Some(FILE_NAME.to_owned().into()),
        kind: None,
    }
}

#[tokio::test]
async fn nothing_is_stored_as_plaintext() {
    let w = World::new().await;
    let session = w.session().await;
    let sent = w.queue(&w.ctx, session, SECRET).await;
    w.receive(session, SECRET).await;
    let saved = w.save().await;
    let mut tx = w.tx().await;
    let hash = idempotency::fingerprint("send", &SECRET).unwrap();
    let begun = idempotency::begin(&mut tx, &mut w.keys(), "k", &hash).await;
    let Begin::New(claim) = begun.unwrap() else {
        panic!("not new");
    };
    let answer = json!([{ "body": SECRET }]);
    idempotency::complete(&mut tx, &mut w.keys(), &claim, &answer)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    for plain in [SECRET, NAME, FILE_NAME] {
        assert_eq!(w.showing(plain).await, 0, "{plain}");
    }
    // Short contents could be guessed from a plain hash of the request.
    let hashes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM idempotency_keys WHERE strpos(idempotency_keys::text, encode($1, 'hex')) > 0",
    )
    .bind(hash.as_slice())
    .fetch_one(w.db.pool())
    .await
    .unwrap();
    assert_eq!(hashes, 0);
    let object = std::fs::read(w.object(saved.id, ".enc")).unwrap();
    assert_eq!(object.len(), SECRET.len() + 58);
    assert!(!object.windows(6).any(|part| part == b"parcel"));
    assert!(!w.object(saved.id, "").exists());

    // And everything reads as before.
    let message = w.read(sent).await.unwrap();
    assert_eq!(*message.content, json!({"type": "text", "body": SECRET}));
    let mut tx = w.tx().await;
    let page = messages::list(&mut tx, &mut w.keys(), &Default::default(), 10, None).await;
    let received = &page.unwrap().items[0];
    assert_eq!(received.sender_name.as_ref().unwrap().as_str(), NAME);
    let chat = conversations::get(&mut tx, &mut w.keys(), received.conversation_id).await;
    assert_eq!(chat.unwrap().display_name.unwrap().as_str(), NAME);
    let replay = idempotency::begin(&mut tx, &mut w.keys(), "k", &hash).await;
    assert!(matches!(replay, Ok(Begin::Replay(found)) if found == answer));
    let other = idempotency::begin(&mut tx, &mut w.keys(), "k", &[0; 32]).await;
    assert_eq!(other.unwrap_err().code(), ErrorCode::Conflict);
    drop(tx);
    assert_eq!(saved.file_name.as_ref().unwrap().as_str(), FILE_NAME);
    // Quotas count the file, not the ciphertext.
    assert_eq!(saved.size_bytes, SECRET.len() as i64);
    let data = w.media.read(&w.ctx, &saved).await.unwrap().unwrap();
    assert_eq!(data, SECRET.as_bytes());

    // Messages and files have keys of their own.
    let purposes: Vec<String> =
        sqlx::query_scalar("SELECT purpose FROM encryption_keys ORDER BY purpose")
            .fetch_all(w.db.pool())
            .await
            .unwrap();
    assert!(purposes.contains(&PURPOSE_MEDIA.to_owned()));
    assert!(purposes.contains(&PURPOSE_MESSAGES.to_owned()));
    w.cleanup().await;
}

#[tokio::test]
async fn ciphertext_works_only_where_it_was_written() {
    let w = World::new().await;
    let session = w.session().await;
    let first = w.queue(&w.ctx, session, "one").await;
    let second = w.queue(&w.ctx, session, "two").await;
    let other = tenant(&w.db, &w.app, "b").await;
    let foreign = session_of(&w, &other).await;
    let foreign = w.queue(&other, foreign, "three").await;

    let copy = async |from: Uuid| {
        sqlx::query(
            "UPDATE messages SET encrypted_payload =
                 (SELECT encrypted_payload FROM messages WHERE id = $2) WHERE id = $1",
        )
        .bind(first)
        .bind(from)
        .execute(w.db.pool())
        .await
        .unwrap();
        w.read(first).await.unwrap()
    };
    for from in [second, foreign] {
        let found = copy(from).await;
        assert!(found.contents_unreadable && found.contents_removed_at.is_none());
        assert_eq!(*found.content, json!({"type": "text"}));
    }
    // The others in the list, on the next page, and in events are not affected.
    let mut tx = w.tx().await;
    let mut keys = w.keys();
    let page = messages::list(&mut tx, &mut keys, &Default::default(), 1, None).await;
    let page = page.unwrap();
    assert_eq!(page.items[0].content["body"], "two");
    assert!(!page.items[0].contents_unreadable);
    let page = messages::list(&mut tx, &mut keys, &Default::default(), 1, page.next).await;
    let page = page.unwrap();
    assert_eq!(
        (page.items[0].id, page.items[0].contents_unreadable),
        (first, true)
    );
    let events = rustwa_events::list_for_session(&mut tx, session, 0, 10);
    let events: Vec<_> = events.await.unwrap();
    let events: Vec<_> = events
        .into_iter()
        .filter(|e| e.is_about_message())
        .collect();
    let envelopes = view::envelopes(&mut tx, &mut keys, &events, true).await;
    let states = envelopes.unwrap();
    let states = states
        .iter()
        .map(|e| &e.data["message"]["contents_unreadable"]);
    assert_eq!(states.collect::<Vec<_>>(), [&json!(true), &json!(false)]);
    // Without the master key it is not the fault of the row.
    let none = &mut ContentKeys::new(None);
    let err = messages::list(&mut tx, none, &Default::default(), 10, None).await;
    assert_eq!(err.unwrap_err().code(), ErrorCode::CapabilityNotSupported);
    drop(tx);
    // Another column of the same row.
    w.sql("UPDATE conversations SET encrypted_display_name = (SELECT encrypted_payload FROM messages LIMIT 1)")
        .await;
    let mut tx = w.tx().await;
    let chats = conversations::list(&mut tx, &mut w.keys(), None, 10, None).await;
    let chats = chats.unwrap().items;
    assert!(chats[0].name_unreadable && chats[0].display_name.is_none());

    // The damaged message fails on its own, and the queue goes on.
    let next = queue::next(&mut tx, &mut w.keys(), session, true).await;
    let Next::Send(out) = next.unwrap() else {
        panic!("nothing to send");
    };
    assert_eq!(out.id, second);
    tx.commit().await.unwrap();
    let failed: (String, String) =
        sqlx::query_as("SELECT status, error_reason FROM messages WHERE id = $1")
            .bind(first)
            .fetch_one(w.db.pool())
            .await
            .unwrap();
    assert_eq!(failed, ("FAILED".into(), "content_unreadable".into()));
    let mut tx = w.tx().await;
    let err = messages::retry(&mut tx, &mut w.keys(), first, false).await;
    let err = err.unwrap_err();
    assert_eq!(err.details().unwrap()["reason"], "contents_unreadable");
    drop(tx);

    let (a, b) = (w.save().await, w.save().await);
    std::fs::copy(w.object(a.id, ".enc"), w.object(b.id, ".enc")).unwrap();
    assert!(is_unreadable(&w.media.read(&w.ctx, &b).await.unwrap_err()));
    w.media.read(&w.ctx, &a).await.unwrap().unwrap();
    w.cleanup().await;
}

#[tokio::test]
async fn older_contents_stay_readable_and_are_encrypted_later() {
    let w = World::new().await;
    let session = w.session().await;
    let (message, media) = (new_uuid(), new_uuid());
    let insert = async |age: &str| {
        let mut tx = w.db.pool().begin().await.unwrap();
        for sql in [
            "INSERT INTO conversations (id, tenant_id, session_id, kind, address, display_name,
                                        last_message_id, last_message_at, created_at)
             SELECT $3, $1, $2, 'person', '+628123456789', 'Siti Rahayu', $3, now(),
                    now() - $5::interval WHERE $4::uuid IS NOT NULL",
            "INSERT INTO messages (id, tenant_id, session_id, conversation_id, direction,
                                   message_type, payload, sender, sender_name,
                                   external_message_id, status, created_at)
             SELECT $3, $1, $2, $3, 'inbound', 'text',
                    '{\"type\": \"text\", \"body\": \"the parcel is under the bench\"}',
                    '+628123456789', 'Siti Rahayu', 'x', 'RECEIVED', now() - $5::interval
             WHERE $4::uuid IS NOT NULL",
            "INSERT INTO idempotency_keys (id, tenant_id, key, request_hash, response,
                                           expires_at, created_at)
             SELECT $3, $1, 'old', sha256('x'::bytea), '[\"the parcel is under the bench\"]',
                    now() + interval '1 hour', now() - $5::interval
             WHERE $2::uuid IS NOT NULL AND $4::uuid IS NOT NULL",
            "INSERT INTO media_files (id, tenant_id, origin, kind, mime_type, size_bytes,
                                      file_name, sha256, status, created_at)
             SELECT $4, $1, 'upload', 'document', 'text/plain', 29, 'salary-slip.txt',
                    sha256('the parcel is under the bench'::bytea), 'READY', now() - $5::interval
             WHERE $2::uuid IS NOT NULL AND $3::uuid IS NOT NULL",
        ] {
            sqlx::query(sql)
                .bind(w.ctx.tenant_id())
                .bind(session)
                .bind(message)
                .bind(media)
                .bind(age)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    };
    // Nothing new may be plaintext, whoever writes it.
    let refused = insert("0").await.unwrap_err().to_string();
    assert!(refused.contains("no_new_plaintext"), "{refused}");
    insert("1 day").await.unwrap();
    let plain = w.object(media, "");
    std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
    std::fs::write(&plain, SECRET).unwrap();

    let check = async || {
        let found = w.read(message).await.unwrap();
        assert_eq!(found.content["body"], SECRET);
        assert_eq!(found.sender_name.unwrap().as_str(), NAME);
        let mut tx = w.tx().await;
        let chat = conversations::get(&mut tx, &mut w.keys(), message).await;
        assert_eq!(chat.unwrap().display_name.unwrap().as_str(), NAME);
        let hash = <[u8; 32]>::try_from(
            sqlx::query_scalar::<_, Vec<u8>>("SELECT sha256('x'::bytea)")
                .fetch_one(&mut *tx)
                .await
                .unwrap(),
        )
        .unwrap();
        let replay = idempotency::begin(&mut tx, &mut w.keys(), "old", &hash).await;
        assert!(matches!(replay, Ok(Begin::Replay(found)) if found == json!([SECRET])));
        drop(tx);
        let file = w.file(media).await;
        assert_eq!(file.file_name.as_ref().unwrap().as_str(), FILE_NAME);
        let data = w.media.read(&w.ctx, &file).await.unwrap().unwrap();
        assert_eq!(data, SECRET.as_bytes());
        file
    };
    let before = check().await;
    // Old rows can still change.
    w.sql("UPDATE messages SET updated_at = now()").await;

    // Another worker has the file; the rest does not wait for it.
    let mut busy = w.app.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('rustwa:media_encryption:' || $1, 0))",
    )
    .bind(media.to_string())
    .execute(&mut *busy)
    .await
    .unwrap();
    assert_eq!(w.backfill().await, Progress { done: 3, failed: 0 });
    check().await;
    busy.rollback().await.unwrap();

    // A worker that stopped after writing the new object: the row still says PLAIN.
    std::fs::write(w.object(media, ".enc"), "half").unwrap();
    assert_eq!(w.backfill().await, Progress { done: 1, failed: 0 });
    assert_eq!(w.backfill().await, Progress::default());
    for text in [SECRET, NAME, FILE_NAME] {
        assert_eq!(w.showing(text).await, 0, "{text}");
    }
    assert!(!plain.exists());
    check().await;
    // Whoever looked the file up before gets it as well.
    let data = w.media.read(&w.ctx, &before).await.unwrap().unwrap();
    assert_eq!(data, SECRET.as_bytes());

    // A worker that stopped before removing the plain object.
    std::fs::write(&plain, SECRET).unwrap();
    w.sql("UPDATE media_files SET object_format = 'REPLACED'")
        .await;
    check().await;
    assert_eq!(w.backfill().await, Progress { done: 1, failed: 0 });
    assert!(!plain.exists());
    check().await;
    w.cleanup().await;
}

#[tokio::test]
async fn deleting_an_old_file_removes_both_objects() {
    let w = World::new().await;
    let saved = w.save().await;
    std::fs::write(w.object(saved.id, ""), SECRET).unwrap();
    w.sql("UPDATE media_files SET object_format = 'REPLACED'")
        .await;
    let mut tx = w.tx().await;
    files::delete(&mut tx, saved.id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(w.media.tidy().await.unwrap(), 1);
    assert!(!w.object(saved.id, "").exists());
    assert!(!w.object(saved.id, ".enc").exists());
    w.cleanup().await;
}

#[tokio::test]
async fn keys_can_be_rotated_rewrapped_and_destroyed() {
    let w = World::new().await;
    let session = w.session().await;
    let old = w.queue(&w.ctx, session, "old").await;
    let file = w.save().await;
    let tenant_id = Some(w.ctx.tenant_id());
    let mut tx = w.tx().await;
    for purpose in [PURPOSE_MESSAGES, PURPOSE_MEDIA] {
        encryption_keys::rotate(&mut tx, &*w.kms, tenant_id, purpose)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let new = w.queue(&w.ctx, session, "new").await;
    // Both keys in one list.
    let mut tx = w.tx().await;
    let page = messages::list(&mut tx, &mut w.keys(), &Default::default(), 10, None).await;
    let bodies: Vec<_> = page.unwrap().items;
    assert_eq!(bodies[0].content["body"], "new");
    assert_eq!(bodies[1].content["body"], "old");
    drop(tx);
    w.media.read(&w.ctx, &file).await.unwrap().unwrap();

    // Another master key.
    let ring = KeyRing::new(kms(8), kms(7));
    let mut tx = platform_tx(&w.app, PlatformAccess::Maintenance)
        .await
        .unwrap();
    let batch = encryption_keys::rewrap_batch(&mut tx, &ring, &[], 100)
        .await
        .unwrap();
    assert!(batch.failed.is_empty() && batch.rewrapped >= 4);
    tx.commit().await.unwrap();
    let newer = kms(8);
    let mut tx = w.tx().await;
    for (id, body) in [(old, "old"), (new, "new")] {
        let mut keys = ContentKeys::new(Some(&newer));
        let found = messages::get(&mut tx, &mut keys, id).await.unwrap();
        assert_eq!(found.content["body"], body);
    }
    drop(tx);
    // The wrong master key is a problem of the instance, not of the message: nothing fails for
    // good because of it.
    let err = w.read(old).await.unwrap_err();
    assert!(!is_unreadable(&err), "{err}");
    let mut tx = w.tx().await;
    let next = queue::next(&mut tx, &mut w.keys(), session, true).await;
    assert!(next.is_err());
    drop(tx);

    let mut tx = w.tx().await;
    encryption_keys::destroy_tenant_keys(&mut tx, w.ctx.tenant_id())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = w.tx().await;
    let mut keys = ContentKeys::new(Some(&newer));
    let found = messages::get(&mut tx, &mut keys, old).await.unwrap();
    assert!(found.contents_unreadable);
    let all = CapabilitySet::all();
    let refused = messages::enqueue(&mut tx, &mut keys, session, all, &text("x")).await;
    assert!(refused.is_err());
    // Closing the pool waits for it.
    drop(tx);
    w.cleanup().await;
}

#[tokio::test]
async fn without_a_master_key_nothing_is_written_or_read() {
    let w = World::new().await;
    let session = w.session().await;
    let id = w.queue(&w.ctx, session, SECRET).await;
    let saved = w.save().await;
    let check = |err: Error| {
        assert_eq!(err.code(), ErrorCode::CapabilityNotSupported);
        assert_eq!(err.details().unwrap()["reason"], "master_key_missing");
    };
    let mut tx = w.tx().await;
    let mut none = ContentKeys::new(None);
    check(messages::get(&mut tx, &mut none, id).await.unwrap_err());
    let all = CapabilitySet::all();
    let refused = messages::enqueue(&mut tx, &mut none, session, all, &text("x")).await;
    check(refused.unwrap_err());
    let next = queue::next(&mut tx, &mut none, session, true).await;
    check(next.unwrap_err());
    drop(tx);

    let store = Store::Local(w.files.path().to_owned());
    let media = MediaService::new(w.app.clone(), store, None, 1024, None);
    let Err(Rejected::Unavailable(err)) = media.save(&w.ctx, file()).await else {
        panic!("stored");
    };
    check(err);
    check(media.read(&w.ctx, &saved).await.unwrap_err());
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM media_files)",
    )
    .fetch_one(w.db.pool())
    .await
    .unwrap();
    assert_eq!(rows, (1, 1));
    let status = w.read(id).await.unwrap().status;
    assert_eq!(status, MessageStatus::Queued);
    w.cleanup().await;
}

/// The first messages of a tenant create its key. Those of different sessions, and a file at the
/// same time, must not wait for each other in a circle.
#[tokio::test]
async fn first_contents_can_arrive_at_the_same_time() {
    let w = World::new().await;
    let kms: Arc<dyn KeyManagementProvider> = w.kms.clone();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..3 {
        let session = session_of(&w, &w.ctx).await;
        let (pool, ctx, kms) = (w.app.clone(), w.ctx.clone(), kms.clone());
        tasks.spawn(async move {
            let mut keys = ContentKeys::new(Some(&*kms));
            let mut tx = rustwa_tenancy::content_tx(&pool, &ctx, &mut keys, PURPOSE_MESSAGES)
                .await
                .unwrap();
            let all = CapabilitySet::all();
            messages::enqueue(&mut tx, &mut keys, session, all, &text("x"))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.commit().await.unwrap();
        });
    }
    let (media, ctx) = (w.media.clone(), w.ctx.clone());
    tasks.spawn(async move {
        media.save(&ctx, file()).await.unwrap();
    });
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
    let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM encryption_keys")
        .fetch_one(w.db.pool())
        .await
        .unwrap();
    assert_eq!(keys, 2);
    w.cleanup().await;
}

impl World {
    /// A file from before files were encrypted, whose object has these contents.
    async fn old_file(&self, object: &str) -> Uuid {
        let id = new_uuid();
        sqlx::query(
            "INSERT INTO media_files (id, tenant_id, origin, kind, mime_type, size_bytes, file_name,
                                      sha256, status, created_at)
             VALUES ($1, $2, 'upload', 'document', 'text/plain', $3, 'x.txt',
                     sha256($4::text::bytea), 'READY', now() - interval '1 hour')",
        )
        .bind(id)
        .bind(self.ctx.tenant_id())
        .bind(SECRET.len() as i64)
        .bind(SECRET)
        .execute(self.db.pool())
        .await
        .unwrap();
        let path = self.object(id, "");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, object).unwrap();
        id
    }
}

#[tokio::test]
async fn files_that_cannot_be_encrypted_do_not_stop_the_others() {
    let w = World::new().await;
    let too_large = SECRET.repeat(2);
    let mut bad = Vec::new();
    for _ in 0..4 {
        bad.push(w.old_file(&too_large).await);
    }
    let good = w.old_file(SECRET).await;
    // Three failures in a row end the round. The next one goes on behind them.
    assert_eq!(w.backfill().await, Progress { done: 0, failed: 3 });
    assert_eq!(w.backfill().await, Progress { done: 1, failed: 1 });
    assert!(!w.object(good, "").exists());
    assert!(w.object(good, ".enc").exists());
    // And then from the start again, once the cause is gone.
    for id in bad {
        std::fs::write(w.object(id, ""), SECRET).unwrap();
    }
    assert_eq!(w.backfill().await, Progress { done: 4, failed: 0 });
    assert_eq!(w.backfill().await, Progress::default());
    w.cleanup().await;
}

#[tokio::test]
async fn rows_that_cannot_be_encrypted_do_not_stop_the_others() {
    let w = World::new().await;
    let session = w.session().await;
    for n in 0..3 {
        w.queue(&w.ctx, session, &format!("{n}")).await;
    }
    w.sql(
        "UPDATE messages SET created_at = now() - interval '1 hour', encrypted_payload = NULL,
           payload = '{\"type\": \"text\", \"body\": \"old\"}'",
    )
    .await;
    let first: Uuid = sqlx::query_scalar("SELECT id FROM messages ORDER BY id LIMIT 1")
        .fetch_one(w.db.pool())
        .await
        .unwrap();
    let refuse = format!(
        "ALTER TABLE messages ADD CONSTRAINT no CHECK (id <> '{first}' OR encrypted_payload IS NULL)"
    );
    sqlx::query(sqlx::AssertSqlSafe(refuse))
        .execute(w.db.pool())
        .await
        .unwrap();
    assert_eq!(w.backfill().await, Progress { done: 2, failed: 1 });
    assert_eq!(w.backfill().await, Progress { done: 0, failed: 1 });
    assert_eq!(w.read(first).await.unwrap().content["body"], "old");
    w.sql("ALTER TABLE messages DROP CONSTRAINT no").await;
    assert_eq!(w.backfill().await, Progress { done: 1, failed: 0 });
    w.cleanup().await;
}

/// Otherwise the worker could write an encrypted object after everything was removed, and stop
/// before it notices.
#[tokio::test]
async fn a_file_that_is_being_encrypted_is_removed_afterwards() {
    let w = World::new().await;
    let id = w.old_file(SECRET).await;
    let mut busy = w.app.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('rustwa:media_encryption:' || $1, 0))",
    )
    .bind(id.to_string())
    .execute(&mut *busy)
    .await
    .unwrap();
    let mut tx = w.tx().await;
    files::delete(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(w.media.tidy().await.unwrap(), 0);
    std::fs::write(w.object(id, ".enc"), "late").unwrap();
    busy.rollback().await.unwrap();
    assert_eq!(w.media.tidy().await.unwrap(), 1);
    assert!(!w.object(id, "").exists() && !w.object(id, ".enc").exists());
    w.cleanup().await;
}

#[tokio::test]
async fn a_failed_upload_leaves_no_name() {
    let w = World::new().await;
    std::fs::write(w.files.path().join("tenants"), "in the way").unwrap();
    assert!(w.media.save(&w.ctx, file()).await.is_err());
    let left: (String, bool) =
        sqlx::query_as("SELECT status, encrypted_file_name IS NULL FROM media_files")
            .fetch_one(w.db.pool())
            .await
            .unwrap();
    assert_eq!(left, ("DELETING".into(), true));
    w.cleanup().await;
}

#[tokio::test]
async fn the_migration_removes_names_of_deleted_files() {
    let db = TestDb::migrated_to(20270101000020).await;
    let app = db.app_pool().await;
    let ctx = tenant(&db, &app, "a").await;
    for status in ["DELETING", "DELETED", "READY"] {
        sqlx::query(
            "INSERT INTO media_files (id, tenant_id, origin, kind, mime_type, size_bytes, file_name,
                                      sha256, status)
             VALUES ($1, $2, 'upload', 'document', 'text/plain', 1, $3, sha256('x'), $3)",
        )
        .bind(new_uuid())
        .bind(ctx.tenant_id())
        .bind(status)
        .execute(db.pool())
        .await
        .unwrap();
    }
    MIGRATOR.run(db.pool()).await.unwrap();
    let names: Vec<String> =
        sqlx::query_scalar("SELECT file_name FROM media_files WHERE file_name IS NOT NULL")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(names, ["READY"]);
    app.close().await;
    db.cleanup().await;
}
