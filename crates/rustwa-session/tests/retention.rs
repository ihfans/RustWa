//! What tenants no longer keep is removed, and nothing else.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{World, tenant};
use rustwa_core::{ErrorCode, IdPrefix, PrefixedId};
use rustwa_media::{Incoming, Origin};
use rustwa_messaging::messages::{self, NewMessage, Priority, Target};
use rustwa_messaging::retention::{Removed, purge};
use rustwa_messaging::{Content, conversations, queue};
use rustwa_provider::{CapabilitySet, InboundContent, InboundMessage};
use rustwa_storage::MIGRATOR;
use rustwa_storage::test_support::TestDb;
use rustwa_tenancy::{retention, tenant_tx};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

fn text() -> Content {
    Content::Text { body: "hi".into() }
}

fn media(id: Uuid) -> Content {
    Content::Media {
        media_id: PrefixedId::from_uuid(IdPrefix::Media, id).to_string(),
        caption: None,
        send_as: None,
    }
}

impl World {
    /// A message to `n`, in `status` and `days` old.
    async fn sent(&self, session: Uuid, n: u32, content: Content, status: &str, days: i32) -> Uuid {
        let new = NewMessage {
            to: Target::Phone(format!("+62812000{n:05}").parse().unwrap()),
            content,
            reply_to: None,
            priority: Priority::Normal,
            ttl_seconds: 3600,
        };
        let mut tx = tenant_tx(&self.app, &self.ctx).await.unwrap();
        let (keys, all) = (&mut self.keys(), CapabilitySet::all());
        let message = messages::enqueue(&mut tx, keys, session, all, &new)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        self.age(message.id, status, days).await;
        message.id
    }

    async fn age(&self, id: Uuid, status: &str, days: i32) {
        for sql in [
            "UPDATE messages SET status = $2, created_at = now() - make_interval(days => $3)
             WHERE id = $1",
            "UPDATE conversations SET last_message_at = now() - make_interval(days => $3)
             WHERE last_message_id = $1 AND $2::text IS NOT NULL",
        ] {
            let query = sqlx::query(sql).bind(id).bind(status).bind(days);
            query.execute(self.db.pool()).await.unwrap();
        }
    }

    async fn keep(&self, contents: i32, metadata: i32) {
        sqlx::query(
            "INSERT INTO retention_settings (tenant_id, contents_days, metadata_days)
             VALUES ($1, $2, $3) ON CONFLICT (tenant_id)
             DO UPDATE SET contents_days = $2, metadata_days = $3",
        )
        .bind(self.ctx.tenant_id())
        .bind(contents)
        .bind(metadata)
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    /// Messages with contents, without, and all conversations.
    async fn left(&self) -> (i64, i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(encrypted_payload) FROM messages),
                    (SELECT count(contents_removed_at) FROM messages),
                    (SELECT count(*) FROM conversations)",
        )
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    async fn file(&self) -> Uuid {
        let file = Incoming {
            data: Arc::<[u8]>::from(&b"some text"[..]).into(),
            origin: Origin::Upload,
            declared_type: None,
            file_name: Some("a.txt".to_owned().into()),
            kind: None,
        };
        let id = self.media.save(&self.ctx, file).await.unwrap().id;
        self.sql("UPDATE media_files SET created_at = now() - interval '100 days'")
            .await;
        id
    }

    async fn file_status(&self, id: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT status FROM media_files WHERE id = $1")
            .bind(id)
            .fetch_optional(self.db.pool())
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn contents_go_first_and_messages_later() {
    let w = World::new().await;
    let session = w.session().await;
    let kept = w.sent(session, 1, text(), "READ", 89).await;
    let old = w.sent(session, 2, text(), "FAILED", 91).await;
    let ancient = w.sent(session, 3, text(), "READ", 731).await;
    for (n, status) in [(4, "QUEUED"), (5, "PROCESSING")] {
        w.sent(session, n, text(), status, 5000).await;
    }
    assert_eq!(w.left().await, (5, 0, 5));
    let removed = purge(&w.app).await.unwrap();
    let expected = Removed {
        contents: 2,
        messages: 1,
        conversations: 1,
        ..Removed::default()
    };
    assert_eq!(removed, expected);
    assert_eq!(purge(&w.app).await.unwrap(), Removed::default());
    assert_eq!(w.left().await, (3, 1, 4));

    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    let mut keys = w.keys();
    let found = messages::get(&mut tx, &mut keys, kept).await.unwrap();
    assert_eq!(found.content["body"], "hi");
    assert_eq!(found.contents_removed_at, None);
    let found = messages::get(&mut tx, &mut keys, old).await.unwrap();
    assert_eq!(*found.content, json!({"type": "text"}));
    assert!(found.contents_removed_at.is_some());
    let gone = messages::get(&mut tx, &mut keys, ancient).await;
    assert_eq!(gone.unwrap_err().code(), ErrorCode::NotFound);

    // There is nothing left to send again, but it can still be answered.
    let err = messages::retry(&mut tx, &mut keys, old, true).await;
    let err = err.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.details().unwrap()["reason"], "contents_removed");
    drop(tx);
    w.sql("UPDATE messages SET external_message_id = 'ext' WHERE contents_removed_at IS NOT NULL")
        .await;
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    let reply = NewMessage {
        to: Target::Conversation(found.conversation_id),
        content: text(),
        reply_to: Some(old),
        priority: Priority::Normal,
        ttl_seconds: 60,
    };
    let all = CapabilitySet::all();
    let reply = messages::enqueue(&mut tx, &mut keys, session, all, &reply).await;
    assert_eq!(reply.unwrap().reply_to, Some(old));
    drop(tx);
    w.cleanup().await;
}

#[tokio::test]
async fn each_tenant_has_its_own_periods() {
    let mut w = World::new().await;
    let session = w.session().await;
    w.sent(session, 1, text(), "READ", 10).await;
    w.keep(7, 30).await;
    let first = w.ctx.clone();
    w.ctx = tenant(&w.db, &w.app, "b").await;
    let session = w.session().await;
    let theirs = w.sent(session, 1, text(), "READ", 10).await;
    assert_eq!(purge(&w.app).await.unwrap().contents, 1);
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    let found = messages::get(&mut tx, &mut w.keys(), theirs).await.unwrap();
    assert_eq!(found.contents_removed_at, None);
    drop(tx);

    // The other one follows as soon as it wants the same.
    w.keep(10, 10).await;
    let removed = purge(&w.app).await.unwrap();
    assert_eq!((removed.contents, removed.messages), (1, 1));
    w.ctx = first;
    assert_eq!(w.left().await, (0, 1, 1));
    w.cleanup().await;
}

#[tokio::test]
async fn a_file_stays_while_a_message_with_contents_uses_it() {
    let w = World::new().await;
    let session = w.session().await;
    let (shared, alone) = (w.file().await, w.file().await);
    w.sent(session, 1, media(shared), "READ", 91).await;
    let newer = w.sent(session, 2, media(shared), "READ", 80).await;
    w.sent(session, 3, media(alone), "READ", 91).await;
    assert_eq!(w.media.tidy().await.unwrap(), 0);
    assert_eq!(purge(&w.app).await.unwrap().contents, 2);
    assert_eq!(w.media.tidy().await.unwrap(), 1);
    assert_eq!(w.file_status(shared).await.as_deref(), Some("READY"));
    assert_eq!(w.file_status(alone).await.as_deref(), Some("DELETED"));

    // Somebody has the file locked: it is found later.
    w.age(newer, "READ", 91).await;
    let mut busy = w.db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM media_files FOR SHARE")
        .execute(&mut *busy)
        .await
        .unwrap();
    assert_eq!(purge(&w.app).await.unwrap().contents, 1);
    busy.rollback().await.unwrap();
    assert_eq!(w.media.tidy().await.unwrap(), 0);
    w.sql("UPDATE media_files SET kept_at = kept_at - interval '8 days'")
        .await;
    assert_eq!(w.media.tidy().await.unwrap(), 1);

    // What is known about the files goes with the metadata.
    w.sql("UPDATE media_files SET created_at = now() - interval '731 days'")
        .await;
    assert_eq!(purge(&w.app).await.unwrap().files, 2);
    assert_eq!(w.file_status(shared).await, None);
    w.cleanup().await;
}

#[tokio::test]
async fn names_of_contacts_go_with_the_contents() {
    let w = World::new().await;
    let session = w.session().await;
    let from = "+628123456789".parse().unwrap();
    let content = InboundContent::Text("hi".to_owned().into());
    let message = InboundMessage::new("x".into(), from, content, OffsetDateTime::now_utc())
        .with_sender_name("Siti".into());
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    queue::receive(&mut tx, &mut w.keys(), session, &message, None)
        .await
        .unwrap();
    let mut keys = w.keys();
    let chat = conversations::list(&mut tx, &mut keys, None, 10, None).await;
    let chat = chat.unwrap().items.remove(0);
    assert!(chat.display_name.is_some());
    tx.commit().await.unwrap();
    w.age(chat.last_message_id, "RECEIVED", 91).await;
    w.sql("UPDATE conversations SET display_name_at = now() - interval '89 days'")
        .await;
    assert_eq!(purge(&w.app).await.unwrap().names, 0);
    w.sql("UPDATE conversations SET display_name_at = now() - interval '91 days'")
        .await;
    // Writing to the person does not renew the name.
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    let new = NewMessage {
        to: Target::Conversation(chat.id),
        content: text(),
        reply_to: None,
        priority: Priority::Normal,
        ttl_seconds: 60,
    };
    messages::enqueue(&mut tx, &mut keys, session, CapabilitySet::all(), &new)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let removed = purge(&w.app).await.unwrap();
    assert_eq!((removed.contents, removed.names), (0, 1));
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    let chat = conversations::get(&mut tx, &mut keys, chat.id).await;
    assert_eq!(chat.unwrap().display_name, None);
    let page = messages::list(&mut tx, &mut keys, &Default::default(), 10, None).await;
    assert_eq!(page.unwrap().items[1].sender_name, None);
    drop(tx);
    w.cleanup().await;
}

#[tokio::test]
async fn several_workers_share_the_work_and_wait_for_nobody() {
    let w = World::new().await;
    let session = w.session().await;
    let busy = w.sent(session, 0, text(), "FAILED", 1000).await;
    for n in 1..20 {
        w.sent(session, n, text(), "FAILED", 1000).await;
    }
    // Somebody is retrying this one.
    let mut tx = w.db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM messages WHERE id = $1 FOR UPDATE")
        .bind(busy)
        .execute(&mut *tx)
        .await
        .unwrap();
    let (a, b) = tokio::join!(purge(&w.app), purge(&w.app));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.contents + b.contents, 19);
    tx.rollback().await.unwrap();
    assert_eq!(purge(&w.app).await.unwrap().contents, 1);
    // What one worker left to the other is removed now at the latest.
    purge(&w.app).await.unwrap();
    assert_eq!(w.left().await, (0, 0, 0));
    w.cleanup().await;
}

/// The database itself refuses to remove the contents of a message that is still to be sent.
#[tokio::test]
async fn pending_messages_cannot_lose_their_contents() {
    let w = World::new().await;
    let session = w.session().await;
    w.sent(session, 1, text(), "QUEUED", 0).await;
    let refused =
        sqlx::query("UPDATE messages SET encrypted_payload = NULL, contents_removed_at = now()")
            .execute(w.db.pool())
            .await;
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("messages_contents")
    );
    w.cleanup().await;
}

/// Tenants that existed before anything was removed have 30 days to choose their periods.
#[tokio::test]
async fn an_upgrade_removes_nothing_for_thirty_days() {
    let db = TestDb::migrated_to(20270101000030).await;
    let mut w = World::on(db, Duration::ZERO).await;
    MIGRATOR.run(w.db.pool()).await.unwrap();
    // With the rights on the new table.
    w.app.close().await;
    w.app = w.db.app_pool().await;
    let session = w.session().await;
    let ancient = w.sent(session, 1, text(), "READ", 1000).await;
    w.keep(1, 1).await;
    assert_eq!(purge(&w.app).await.unwrap(), Removed::default());
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    let found = messages::get(&mut tx, &mut w.keys(), ancient)
        .await
        .unwrap();
    assert_eq!(found.contents_removed_at, None);
    let settings = retention::get(&mut tx).await.unwrap();
    let left = settings.deletion_starts_at.unwrap() - OffsetDateTime::now_utc();
    assert!((29..=30).contains(&left.whole_days()), "{left}");
    drop(tx);

    // A tenant from after the upgrade does not wait for anything.
    let older = std::mem::replace(&mut w.ctx, tenant(&w.db, &w.app, "b").await);
    let session = w.session().await;
    w.sent(session, 1, text(), "READ", 1000).await;
    assert_eq!(purge(&w.app).await.unwrap().messages, 1);
    w.ctx = older;
    w.sql("UPDATE retention_settings SET deletion_starts_at = now()")
        .await;
    assert_eq!(purge(&w.app).await.unwrap().messages, 1);
    w.cleanup().await;
}

/// The provider ID of a message is needed until what refers to it was sent.
#[tokio::test]
async fn targets_of_pending_messages_stay() {
    let w = World::new().await;
    let session = w.session().await;
    let mut pending = Vec::new();
    for n in 0..2 {
        let target = w.sent(session, n, text(), "READ", 1000).await;
        sqlx::query("UPDATE messages SET external_message_id = 'x' WHERE id = $1")
            .bind(target)
            .execute(w.db.pool())
            .await
            .unwrap();
        let message_id = PrefixedId::from_uuid(IdPrefix::Message, target).to_string();
        let new = NewMessage {
            to: Target::Phone(format!("+62812000{n:05}").parse().unwrap()),
            content: match n {
                0 => text(),
                _ => Content::Reaction {
                    message_id,
                    emoji: "x".into(),
                },
            },
            reply_to: (n == 0).then_some(target),
            priority: Priority::Normal,
            ttl_seconds: 3600,
        };
        let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
        let (keys, all) = (&mut w.keys(), CapabilitySet::all());
        let message = messages::enqueue(&mut tx, keys, session, all, &new).await;
        // Not visible yet, but the target is safe already.
        assert_eq!(purge(&w.app).await.unwrap().messages, 0);
        tx.commit().await.unwrap();
        pending.push((message.unwrap().id, target));
    }
    let removed = purge(&w.app).await.unwrap();
    assert_eq!((removed.contents, removed.messages), (1, 0));
    // Both can still be sent.
    for _ in 0..2 {
        let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
        let next = queue::next(&mut tx, &mut w.keys(), session, true).await;
        assert!(matches!(next, Ok(queue::Next::Send(_))));
        tx.commit().await.unwrap();
    }
    assert_eq!(purge(&w.app).await.unwrap().messages, 0);
    w.sql("UPDATE messages SET status = 'SENT' WHERE status = 'PROCESSING'")
        .await;
    assert_eq!(purge(&w.app).await.unwrap().messages, 2);
    w.cleanup().await;
}
