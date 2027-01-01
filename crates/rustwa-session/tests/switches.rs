//! Kill switches in the database, under the application role.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{World, config, tenant};
use rustwa_core::{Error, ErrorCode, new_uuid};
use rustwa_messaging::Content;
use rustwa_messaging::messages::{self, MessageStatus, NewMessage, Priority, Target};
use rustwa_provider::{CapabilitySet, ProviderSwitch, ProviderType, SessionRef, SwitchState};
use rustwa_session::sessions::{self, SessionStatus as S};
use rustwa_session::switches::{self, DatabaseSwitch, MAX_STALENESS, Switch, SwitchChange};
use rustwa_storage::audit::{ActorType, NewAuditEntry};
use rustwa_tenancy::{PlatformAccess, platform_tx, tenant_tx};
use uuid::Uuid;

const SANDBOX: ProviderType = ProviderType::Sandbox;
/// Time for a loaded test machine on top of a documented bound.
const SLACK: Duration = Duration::from_secs(2);

impl World {
    async fn set(&self, tenant_id: Option<Uuid>, enabled: bool) -> Result<Switch, Error> {
        let user: Uuid = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
            .fetch_one(self.db.pool())
            .await
            .unwrap();
        let change = SwitchChange {
            provider: SANDBOX,
            tenant_id,
            enabled,
            reason: "abuse report".into(),
        };
        let audit = NewAuditEntry::new(ActorType::PlatformUser, "");
        let mut tx = platform_tx(&self.app, PlatformAccess::ProviderSwitch).await?;
        let switch = switches::set(&mut tx, &change, user, &audit).await?;
        tx.commit().await?;
        Ok(switch)
    }

    fn session_ref(&self) -> SessionRef {
        SessionRef {
            tenant_id: self.ctx.tenant_id(),
            session_id: new_uuid(),
        }
    }

    async fn audit_log(&self) -> Vec<(Option<Uuid>, String, Option<String>, serde_json::Value)> {
        sqlx::query_as(
            "SELECT tenant_id, action, reason, metadata FROM audit_logs
             WHERE resource_type = 'provider' AND resource_id = 'sandbox'
             ORDER BY created_at",
        )
        .fetch_all(self.db.pool())
        .await
        .unwrap()
    }
}

/// Ask until the answer is `wanted`. Returns how long that took.
async fn until(switch: &DatabaseSwitch, session: SessionRef, wanted: SwitchState) -> Duration {
    let began = Instant::now();
    loop {
        if switch.state(SANDBOX, session).await == wanted {
            return began.elapsed();
        }
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "never {wanted:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn changes_are_stored_once_and_audited() {
    let w = World::new().await;
    let a = w.ctx.tenant_id();
    let conflict = async |tenant, enabled, reason: &str| {
        let err = w.set(tenant, enabled).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::Conflict);
        assert!(format!("{:?}", err.details()).contains(reason), "{err:?}");
    };
    // On without a row.
    conflict(None, true, "already_on").await;
    let global = w.set(None, false).await.unwrap();
    assert_eq!((global.enabled, global.tenant_id), (false, None));
    assert!(global.updated_by.is_some() && global.updated_at.is_some());
    conflict(None, false, "already_off").await;
    // The two scopes are independent of each other.
    conflict(Some(a), true, "already_on").await;
    let own = w.set(Some(a), false).await.unwrap();
    assert_eq!(own.tenant_name.as_deref(), Some("a"));
    w.set(None, true).await.unwrap();
    conflict(Some(a), false, "already_off").await;
    w.set(Some(a), true).await.unwrap();
    w.set(Some(a), false).await.unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM feature_flags")
        .fetch_one(w.db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 2);
    let err = w.set(Some(new_uuid()), false).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::NotFound);

    // Refused changes leave no entry. Those of a tenant are in its own log and in the platform's.
    let log = w.audit_log().await;
    let places: Vec<_> = log.iter().map(|e| (e.0, e.1.as_str())).collect();
    let (on, off) = ("provider.switched_on", "provider.switched_off");
    assert_eq!(
        places,
        [
            (None, off),
            (Some(a), off),
            (None, off),
            (None, on),
            (Some(a), on),
            (None, on),
            (Some(a), off),
            (None, off),
        ]
    );
    assert!(log.iter().all(|e| e.2.as_deref() == Some("abuse report")));
    assert_eq!(log[0].3["scope"], "global");
    assert_eq!(log[2].3["scope"], "tenant");
    assert!(log[2].3["tenant_id"].as_str().unwrap().starts_with("ten_"));
    w.cleanup().await;
}

/// Nothing stays when the caller gives up, so an approval can wrap the change.
#[tokio::test]
async fn a_change_belongs_to_the_transaction_of_the_caller() {
    let w = World::new().await;
    let user: Uuid = sqlx::query_scalar("SELECT id FROM users")
        .fetch_one(w.db.pool())
        .await
        .unwrap();
    let change = SwitchChange {
        provider: SANDBOX,
        tenant_id: None,
        enabled: false,
        reason: "x".into(),
    };
    let audit = NewAuditEntry::new(ActorType::PlatformUser, "");
    let mut tx = platform_tx(&w.app, PlatformAccess::ProviderSwitch)
        .await
        .unwrap();
    switches::set(&mut tx, &change, user, &audit).await.unwrap();
    drop(tx);
    let switch = DatabaseSwitch::new(w.app.clone());
    assert_eq!(
        switch.state(SANDBOX, w.session_ref()).await,
        SwitchState::On
    );
    assert!(w.audit_log().await.is_empty());
    w.cleanup().await;
}

#[tokio::test]
async fn a_change_reaches_every_process_within_the_bound() {
    let mut w = World::new().await;
    let a = w.session_ref();
    w.ctx = tenant(&w.db, &w.app, "b").await;
    let b = w.session_ref();
    // Each stands for a process.
    let first = DatabaseSwitch::new(w.app.clone());
    let second = DatabaseSwitch::new(w.app.clone());
    for switch in [&first, &second] {
        assert_eq!(switch.state(SANDBOX, a).await, SwitchState::On);
    }
    w.set(Some(a.tenant_id), false).await.unwrap();
    let (x, y) = tokio::join!(
        until(&first, a, SwitchState::Off),
        until(&second, a, SwitchState::Off)
    );
    assert!(x.max(y) < MAX_STALENESS + SLACK, "{x:?} {y:?}");
    // Only for that tenant and that provider.
    assert_eq!(first.state(SANDBOX, b).await, SwitchState::On);
    let other = ProviderType::WebUnofficial;
    assert_eq!(first.state(other, a).await, SwitchState::On);

    w.set(None, false).await.unwrap();
    until(&first, b, SwitchState::Off).await;
    // On again for everybody, which does not lift the switch of one tenant.
    w.set(None, true).await.unwrap();
    let took = until(&first, b, SwitchState::On).await;
    assert!(took < MAX_STALENESS + SLACK, "{took:?}");
    assert_eq!(first.state(SANDBOX, a).await, SwitchState::Off);
    w.cleanup().await;
}

#[tokio::test]
async fn questions_share_one_read() {
    let w = World::new().await;
    let pool = w.db.app_pool().await;
    let switch = DatabaseSwitch::new(pool.clone());
    // Gives up at once. The read it began must not be lost to the others.
    let abandoned = switch.state(SANDBOX, w.session_ref());
    assert!(
        tokio::time::timeout(Duration::ZERO, abandoned)
            .await
            .is_err()
    );
    let many = (0..500).map(|_| switch.state(SANDBOX, w.session_ref()));
    let answers = futures_util::future::join_all(many).await;
    assert!(answers.iter().all(|s| *s == SwitchState::On));
    // Reads of their own would have opened more connections.
    assert_eq!(pool.size(), 1);
    // Without a database the answer is known for a while.
    pool.close().await;
    assert_eq!(
        switch.state(SANDBOX, w.session_ref()).await,
        SwitchState::On
    );
    until(&switch, w.session_ref(), SwitchState::Unreadable).await;
    w.cleanup().await;
}

#[tokio::test]
async fn an_unreadable_database_is_never_on() {
    let w = World::new().await;
    let switch = DatabaseSwitch::new(w.app.clone());
    let session = w.session_ref();
    w.sql("ALTER TABLE feature_flags RENAME TO gone").await;
    for _ in 0..20 {
        let state = switch.state(SANDBOX, session).await;
        assert_eq!(state, SwitchState::Unreadable);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    w.sql("ALTER TABLE gone RENAME TO feature_flags").await;
    until(&switch, session, SwitchState::On).await;

    // A database that does not answer counts as unreadable too, in bounded time.
    let mut tx = w.db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE feature_flags IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    until(&switch, session, SwitchState::Unreadable).await;
    let began = Instant::now();
    assert_eq!(
        switch.state(SANDBOX, session).await,
        SwitchState::Unreadable
    );
    assert!(began.elapsed() < MAX_STALENESS + SLACK);
    tx.rollback().await.unwrap();
    until(&switch, session, SwitchState::On).await;
    w.cleanup().await;
}

#[tokio::test]
async fn only_the_platform_writes_switches() {
    let w = World::new().await;
    w.set(None, false).await.unwrap();
    w.set(Some(w.ctx.tenant_id()), false).await.unwrap();
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    // Its own only, not the global one.
    let seen: Vec<Option<Uuid>> = sqlx::query_scalar("SELECT tenant_id FROM feature_flags")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(seen, [Some(w.ctx.tenant_id())]);
    for sql in [
        "UPDATE feature_flags SET value = 'true'",
        "DELETE FROM feature_flags",
    ] {
        let done = sqlx::query(sql).execute(&mut *tx).await.unwrap();
        assert_eq!(done.rows_affected(), 0, "{sql}");
    }
    drop(tx);
    for (scope, tenant) in [("tenant", Some(w.ctx.tenant_id())), ("global", None)] {
        let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
        let err = sqlx::query(
            "INSERT INTO feature_flags (id, key, scope, tenant_id, value)
             VALUES ($1, 'provider.web_unofficial', $2, $3, 'true')",
        )
        .bind(new_uuid())
        .bind(scope)
        .bind(tenant)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        let code = err.as_database_error().and_then(|e| e.code());
        assert_eq!(code.as_deref(), Some("42501"), "{scope}: {err}");
    }
    w.cleanup().await;
}

/// The whole way: a supervisor that asks the database.
#[tokio::test]
async fn switching_off_pauses_sessions_and_switching_on_resumes_them() {
    let mut w = World::new().await;
    let switch = Arc::new(DatabaseSwitch::new(w.app.clone()));
    let mut settings = config("w1");
    // As long as in production: the switch does not wait for it.
    settings.lease = Duration::from_secs(30);
    let running = w.start_on(switch, settings, w.sandbox.clone());
    let of_a = w.paired().await;
    let b = tenant(&w.db, &w.app, "b").await;
    let a = std::mem::replace(&mut w.ctx, b);
    let of_b = w.paired().await;
    w.ctx = a;

    let began = Instant::now();
    w.set(Some(w.ctx.tenant_id()), false).await.unwrap();
    let session = w.until_status(of_a, S::Disconnected).await;
    let took = began.elapsed();
    // At most the age of an answer and the time between two looks.
    assert!(
        took < MAX_STALENESS + Duration::from_secs(1) + SLACK,
        "{took:?}"
    );
    let fault = session.last_error.unwrap();
    assert_eq!(fault.code, "PROVIDER_DISABLED");
    assert_eq!(fault.reason.as_deref(), Some("switched_off"));
    assert!(w.sandbox.control(of_a).is_none(), "still connected");
    assert!(w.sandbox.control(of_b).is_some(), "another tenant");

    // A message waits without using up attempts, and the session is left alone.
    let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
    sessions::lock_for_sending(&mut tx, of_a).await.unwrap();
    let new = NewMessage {
        to: Target::Phone("+6281200000001".parse().unwrap()),
        content: Content::Text { body: "hi".into() },
        reply_to: None,
        priority: Priority::Normal,
        ttl_seconds: 3600,
    };
    let all = CapabilitySet::all();
    let message = messages::enqueue(&mut tx, &mut w.keys(), of_a, all, &new)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (events, lease) = (w.events(of_a).await, w.lease(of_a).await);
    // A session that is started meanwhile says why it does not connect.
    let late = w.session().await;
    w.connect(late).await;
    let late_session = w.until(late, "told why", |s| s.last_error.is_some()).await;
    assert_eq!(late_session.last_error.unwrap().code, "PROVIDER_DISABLED");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let session = w.get(of_a).await;
    assert_eq!((session.status, session.retry_count), (S::Disconnected, 0));
    assert!(session.wanted);
    assert_eq!(w.lease(of_a).await, lease, "claimed while switched off");
    let seen: Vec<String> = w.events(of_a).await;
    let status_events = |events: &[String]| {
        let of_sessions = events.iter().filter(|e| e.starts_with("session."));
        of_sessions.count()
    };
    assert_eq!(status_events(&seen), status_events(&events));

    w.set(Some(w.ctx.tenant_id()), true).await.unwrap();
    let session = w.until_status(of_a, S::Connected).await;
    assert!(session.last_error.is_none());
    w.until_status(late, S::WaitingForPairing).await;
    for _ in 0..500 {
        let mut tx = tenant_tx(&w.app, &w.ctx).await.unwrap();
        let now = messages::get(&mut tx, &mut w.keys(), message.id)
            .await
            .unwrap();
        drop(tx);
        if !matches!(
            now.status,
            MessageStatus::Queued | MessageStatus::Processing
        ) {
            assert_ne!(now.status, MessageStatus::Failed);
            running.stop().await;
            return w.cleanup().await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the message was not sent after the switch was on again");
}
