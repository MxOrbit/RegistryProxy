use std::{env, time::Duration};

use axum::http::HeaderValue;
use tokio::{
    sync::Barrier,
    time::{Instant, sleep, sleep_until, timeout_at},
};
use uuid::Uuid;

use super::{
    coordination::{Claim, Object},
    db::{Db, MAX_CONNECTIONS},
};
use crate::cache::{CacheKey, Kind};

const OWNER: &str = "10.0.0.1:5000";
const LEASE: Duration = Duration::from_secs(10);
const SHORT_LEASE: Duration = Duration::from_secs(1);

pub(super) fn urls() -> [String; 2] {
    ["HA_TEST_DIRECT_URL", "HA_TEST_POOL_URL"].map(|name| env::var(name).expect(name))
}

pub(super) async fn database(url: &str) -> Db {
    let db = Db::new(url).unwrap();
    db.begin().await.unwrap().commit().await.unwrap();
    db
}

fn object(kind: Kind) -> Object {
    let digest = Uuid::new_v4().simple().to_string().repeat(2);
    Object {
        key: CacheKey::new(kind, &digest).unwrap(),
        id: Uuid::new_v4(),
        len: 42,
        content_type: HeaderValue::from_static("application/octet-stream"),
    }
}

async fn acquire(db: &Db, object: &Object, duration: Duration) -> Instant {
    let claim = db
        .claim(&object.key, object.id, OWNER, duration)
        .await
        .unwrap();
    match claim {
        Claim::Owned(deadline) => deadline,
        claim => panic!("expected lease ownership, got {claim:?}"),
    }
}

async fn assert_versions(db: &Db, current: &Object, marked: Option<Uuid>) {
    let hit = db.lookup(&current.key).await.unwrap().unwrap();
    assert_eq!(hit.id, current.id);
    let mut tx = db.begin().await.unwrap();
    let versions = sqlx::query_as::<_, (Uuid, bool)>(
        "SELECT object_id, delete_after IS NOT NULL AS marked FROM registryproxy.objects
         WHERE kind = $1 AND digest = $2 ORDER BY marked",
    )
    .persistent(false)
    .bind(current.key.kind.as_str())
    .bind(&current.key.hex)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut expected = vec![(current.id, false)];
    if let Some(id) = marked {
        expected.push((id, true));
    }
    assert_eq!(versions, expected);
}

#[tokio::test]
async fn competing_claims_elect_one_owner_and_recheck_published_blob() {
    for url in urls() {
        let left = database(&url).await;
        let right = database(&url).await;
        let mut blob = object(Kind::Blob);
        let other_id = Uuid::new_v4();
        let other_owner = "10.0.0.2:5000";
        let (first, second) = tokio::join!(
            left.claim(&blob.key, blob.id, OWNER, LEASE),
            right.claim(&blob.key, other_id, other_owner, LEASE)
        );
        let (publisher, reader) = match (first.unwrap(), second.unwrap()) {
            (Claim::Owned(_), Claim::Peer { owner, id }) => {
                assert_eq!(owner, OWNER);
                assert_eq!(id, blob.id);
                (&left, &right)
            }
            (Claim::Peer { owner, id }, Claim::Owned(_)) => {
                assert_eq!(owner, other_owner);
                assert_eq!(id, other_id);
                blob.id = other_id;
                (&right, &left)
            }
            claims => panic!("expected one owner and one peer, got {claims:?}"),
        };
        assert!(publisher.publish(&blob).await.unwrap());
        let claim = reader
            .claim(&blob.key, Uuid::new_v4(), OWNER, LEASE)
            .await
            .unwrap();
        assert!(matches!(claim, Claim::Hit(hit) if hit.id == blob.id));
        let mut tx = left.begin().await.unwrap();
        let remaining = sqlx::query_scalar::<_, Uuid>(
            "SELECT object_id FROM registryproxy.download_leases WHERE digest = $1",
        )
        .persistent(false)
        .bind(&blob.key.hex)
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(remaining, None);
    }
}

#[tokio::test]
async fn same_address_takeover_fences_the_old_uuid() {
    for url in urls() {
        let db = database(&url).await;
        let restarted = database(&url).await;
        let old = object(Kind::Blob);
        let current = Object {
            id: Uuid::new_v4(),
            ..old.clone()
        };
        let deadline = acquire(&db, &old, SHORT_LEASE).await;
        sleep(SHORT_LEASE).await;
        assert!(Instant::now() >= deadline);
        let next = acquire(&restarted, &current, LEASE).await;
        assert_eq!(db.renew_until(&old.key, old.id, next, LEASE).await, None);
        assert!(!db.release(&old.key, old.id).await.unwrap());
        assert!(!db.publish(&old).await.unwrap());
        assert!(restarted.publish(&current).await.unwrap());
        assert_versions(&db, &current, None).await;
    }
}

async fn congested_renewal(db: &Db, endpoint: &str, recover: bool) {
    assert_eq!(MAX_CONNECTIONS, 8);
    let mut held = Vec::new();
    for _ in 1..MAX_CONNECTIONS {
        held.push(db.begin().await.unwrap());
    }
    let blob = object(Kind::Blob);
    let deadline = acquire(db, &blob, SHORT_LEASE).await;
    held.push(db.begin().await.unwrap());
    let barrier = Barrier::new(3);
    let renew = async {
        barrier.wait().await;
        let start = Instant::now();
        let result = timeout_at(
            deadline + Duration::from_millis(100),
            db.renew_until(&blob.key, blob.id, deadline, LEASE),
        )
        .await
        .expect("renewal exceeded the lease deadline while the pool was full");
        let end = Instant::now();
        eprintln!(
            "F07 {endpoint} recover={recover} renewal={:?} remaining={:?}",
            end - start,
            deadline.saturating_duration_since(end)
        );
        assert!(end - start >= Duration::from_millis(100));
        if recover {
            assert!(end < deadline);
        } else {
            assert!(deadline.saturating_duration_since(end) <= Duration::from_millis(200));
        }
        result
    };
    let probe = async {
        barrier.wait().await;
        let start = Instant::now();
        let tx = db.begin().await.unwrap();
        let acquired = Instant::now();
        eprintln!(
            "F07 {endpoint} recover={recover} probe_acquire={:?} remaining={:?}",
            acquired - start,
            deadline.saturating_duration_since(acquired)
        );
        assert!(acquired - start >= Duration::from_millis(100));
        assert_eq!(acquired < deadline, recover);
        tx.commit().await.unwrap();
    };
    let release = async {
        barrier.wait().await;
        if recover {
            sleep(Duration::from_millis(200)).await;
        } else {
            sleep_until(deadline + Duration::from_millis(250)).await;
        }
        for tx in held {
            tx.commit().await.unwrap();
        }
    };
    let (renewed, (), ()) = tokio::join!(renew, probe, release);
    if recover {
        assert!(renewed.unwrap() > deadline);
        sleep_until(deadline + Duration::from_millis(100)).await;
        assert!(db.publish(&blob).await.unwrap());
        assert_versions(db, &blob, None).await;
    } else {
        assert_eq!(renewed, None);
        let mut tx = db.begin().await.unwrap();
        let lease = sqlx::query_as::<_, (Uuid, bool)>(
            "SELECT object_id, lease_until <= clock_timestamp()
             FROM registryproxy.download_leases WHERE digest = $1",
        )
        .persistent(false)
        .bind(&blob.key.hex)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(lease, (blob.id, true));
        let retry = db
            .renew_until(&blob.key, blob.id, Instant::now() + LEASE, LEASE)
            .await;
        assert_eq!(retry, None);
        assert!(!db.publish(&blob).await.unwrap());
        assert!(db.lookup(&blob.key).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn renewal_with_a_full_pool_recovers_or_expires_without_takeover() {
    for (url, endpoint) in urls().into_iter().zip(["direct", "pool"]) {
        let db = database(&url).await;
        congested_renewal(&db, endpoint, true).await;
        congested_renewal(&db, endpoint, false).await;
    }
}

#[tokio::test]
async fn concurrent_manifest_publication_allows_refill_after_marking() {
    for url in urls() {
        let left = database(&url).await;
        let right = database(&url).await;
        let first = object(Kind::Manifest);
        let second = Object {
            id: Uuid::new_v4(),
            ..first.clone()
        };
        let (one, two) = tokio::join!(left.publish(&first), right.publish(&second));
        let winner = match (one.unwrap(), two.unwrap()) {
            (true, false) => first,
            (false, true) => second,
            results => panic!("expected one manifest publisher, got {results:?}"),
        };
        assert_versions(&left, &winner, None).await;
        let mut tx = left.begin().await.unwrap();
        let marked = sqlx::query(
            "UPDATE registryproxy.objects SET delete_after = clock_timestamp() + interval '1 hour'
             WHERE object_id = $1 AND delete_after IS NULL",
        )
        .persistent(false)
        .bind(winner.id)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(marked.rows_affected(), 1);
        tx.commit().await.unwrap();
        assert!(right.lookup(&winner.key).await.unwrap().is_none());
        let refill = Object {
            id: Uuid::new_v4(),
            ..winner.clone()
        };
        assert!(right.publish(&refill).await.unwrap());
        assert_versions(&left, &refill, Some(winner.id)).await;
        left.invalidate(winner.id).await.unwrap();
        assert!(left.referenced(winner.id).await.unwrap());
        assert_versions(&right, &refill, Some(winner.id)).await;
        left.invalidate(refill.id).await.unwrap();
        assert!(!right.referenced(refill.id).await.unwrap());
    }
}
