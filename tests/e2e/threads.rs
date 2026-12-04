//! Section 12 thread-subscription integration tests: root resolution,
//! chain matching/re-keying, home fan-out, notifications, visibility
//! and the subscribed-thread listing marker.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use redis::AsyncCommands;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{JobContext, JobHandler},
    timelines::jobs::TimelineFanOutJob,
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(mut config: Config) -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    for bucket in [
        &mut config.rate_limit.authentication,
        &mut config.rate_limit.account_creation,
        &mut config.rate_limit.relation,
        &mut config.rate_limit.status,
        &mut config.rate_limit.timeline,
    ] {
        *bucket = RateLimit {
            limit: 10_000,
            period_seconds: 60,
            authenticated_limit: None,
        };
    }
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-threads-test-{}", uuid::Uuid::new_v4()))
        .display()
        .to_string();

    let dispatcher = yonder::jobs::Dispatcher::new(&redis_handle, &config.jobs);
    let mut state = AppState::new(config, pool, redis_handle);
    let ap = activitypub::build(
        state.config().as_ref(),
        &state.db,
        &state.redis,
        &dispatcher,
        &state.bus,
    )
    .await
    .unwrap();
    state.ap = Some(ap);
    let state = Arc::new(state);
    Some(Env {
        app: build_router(state.clone()),
        state,
    })
}

async fn register(app: &Router, username: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/accounts")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username,
                        "email": format!("{username}@example.test"),
                        "password": "hunter2-password",
                        "agreement": true,
                        "locale": "en",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(body.unwrap_or(json!({})).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

async fn form_request(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/x-www-form-urlencoded")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

async fn post(app: &Router, token: &str, body: Value) -> i64 {
    let (status, entity) = request(app, "POST", "/api/v1/statuses", Some(token), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "post failed: {entity}");
    entity["id"].as_str().unwrap().parse().unwrap()
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

fn activity_with_addressing(
    ty: &str,
    actor: &str,
    object: Value,
    to: Vec<String>,
    cc: Vec<String>,
) -> (pubby_sdk::Activity, Value) {
    let activity = pubby_sdk::Activity {
        id: format!(
            "{}/activities/{}",
            actor.trim_end_matches('/'),
            uuid::Uuid::new_v4()
        ),
        activity_type: ty.to_string(),
        actor: actor.to_string(),
        object: object.clone(),
        to: to.clone(),
        cc: cc.clone(),
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    let raw = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": activity.id,
        "type": ty,
        "actor": actor,
        "object": object,
        "to": to,
        "cc": cc,
    });
    (activity, raw)
}

/// A remote Group actor with enough actor_data for the group detector.
async fn insert_remote_group(db: &PgPool, username: &str, actor_id: &str, followers: &str) -> i64 {
    let domain = "remote.example";
    sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type, actor_data)          VALUES ($1,$2,$3,$3,$4,'Group',$5) RETURNING id",
    )
    .bind(domain)
    .bind(username)
    .bind(actor_id)
    .bind(format!("{}/inbox", actor_id.trim_end_matches('/')))
    .bind(json!({
        "id": actor_id,
        "type": "Group",
        "preferredUsername": username,
        "inbox": format!("{}/inbox", actor_id.trim_end_matches('/')),
        "followers": followers,
    }))
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_remote_account(db: &PgPool, username: &str) -> i64 {
    let domain = "remote.example";
    sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'') RETURNING id",
    )
    .bind(domain)
    .bind(username)
    .bind(format!("https://{domain}/users/{username}"))
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_remote_status(
    db: &PgPool,
    account_id: i64,
    content: &str,
    uri: &str,
    parent_id: Option<i64>,
    parent_uri: Option<&str>,
) -> i64 {
    let parent_account = match parent_id {
        Some(parent) => Some(
            sqlx::query_scalar::<_, i64>("SELECT account_id FROM statuses WHERE id=$1")
                .bind(parent)
                .fetch_one(db)
                .await
                .unwrap(),
        ),
        None => None,
    };
    sqlx::query_scalar(
        "INSERT INTO statuses \
             (account_id, content, visibility, local, uri, in_reply_to_id, in_reply_to_account_id, in_reply_to_uri) \
         VALUES ($1,$2,'public',false,$3,$4,$5,$6) RETURNING id",
    )
    .bind(account_id)
    .bind(content)
    .bind(uri)
    .bind(parent_id)
    .bind(parent_account)
    .bind(parent_uri)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn run_fanout(state: &AppState, status_id: i64, thread_notify: bool) {
    let ctx = JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    };
    TimelineFanOutJob
        .run(
            &ctx,
            &json!({ "status_id": status_id, "thread_notify": thread_notify }),
        )
        .await
        .unwrap();
}

/// `(type, recipient account)` notification events queued for fan-out.
async fn notification_events(env: &Env) -> Vec<(String, i64)> {
    queued_jobs(env, yonder::jobs::Queue::Notifications)
        .await
        .into_iter()
        .filter(|env| env["kind"] == "notification_fanout")
        .filter_map(|env| {
            Some((
                env["payload"]["type"].as_str()?.to_string(),
                env["payload"]["account_id"].as_i64()?,
            ))
        })
        .collect()
}

/// Raw envelopes on one job queue.
async fn queued_jobs(env: &Env, queue: yonder::jobs::Queue) -> Vec<Value> {
    let mut conn = env
        .state
        .redis
        .client()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let key = yonder::jobs::queue::stream_key(&env.state.redis, queue);
    let raw: Vec<(String, Vec<String>)> = redis::cmd("XRANGE")
        .arg(&key)
        .arg("-")
        .arg("+")
        .query_async(&mut conn)
        .await
        .unwrap();
    raw.iter()
        .flat_map(|(_, fields)| {
            fields
                .chunks(2)
                .filter(|pair| pair[0] == "job")
                .map(|pair| pair[1].clone())
                .collect::<Vec<_>>()
        })
        .filter_map(|job| serde_json::from_str::<Value>(&job).ok())
        .collect()
}

async fn home_ids(env: &Env, token: &str) -> Vec<i64> {
    let (status, body) =
        request(&env.app, "GET", "/api/v1/timelines/home", Some(token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str()?.parse::<i64>().ok())
        .collect()
}

async fn zscore(env: &Env, account_id: i64, status_id: i64) -> Option<f64> {
    let mut conn = env.state.redis.conn().await.unwrap();
    conn.zscore(
        yonder::timelines::fanout::home_key(&env.state.redis, account_id),
        status_id,
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_root_cte_handles_complete_orphan_cap_and_cycle_chains() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "cteauthor").await;
    let root = post(&env.app, &author, json!({"status": "root"})).await;
    let middle = post(
        &env.app,
        &author,
        json!({"status": "middle", "in_reply_to_id": root}),
    )
    .await;
    let leaf = post(
        &env.app,
        &author,
        json!({"status": "leaf", "in_reply_to_id": middle}),
    )
    .await;

    assert_eq!(
        yonder::groups::threads::root_of(&env.state.db, leaf, 20)
            .await
            .unwrap(),
        Some(root),
        "complete chain resolves to the real root"
    );
    assert_eq!(
        yonder::groups::threads::root_of(&env.state.db, leaf, 1)
            .await
            .unwrap(),
        Some(middle),
        "a capped chain resolves to the cap-th materialized ancestor"
    );

    let remote = insert_remote_account(&env.state.db, "cteremote").await;
    let orphan = insert_remote_status(
        &env.state.db,
        remote,
        "orphan",
        "https://remote.example/statuses/orphan",
        None,
        Some("https://remote.example/statuses/missing-parent"),
    )
    .await;
    assert_eq!(
        yonder::groups::threads::root_of(&env.state.db, orphan, 20)
            .await
            .unwrap(),
        Some(orphan),
        "an orphan reply resolves to itself"
    );

    // Cycles are degenerate but possible in federated data; the depth
    // cap is the termination guard. cap=5 yields depths 0..=5.
    sqlx::query("UPDATE statuses SET in_reply_to_id=$2 WHERE id=$1")
        .bind(root)
        .bind(leaf)
        .execute(&env.state.db)
        .await
        .unwrap();
    let chain = yonder::groups::threads::chain_of(&env.state.db, leaf, 5)
        .await
        .unwrap();
    assert_eq!(chain.len(), 6, "cycle walk must stop at the cap");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orphan_subscription_rekeys_when_late_parent_arrives() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let subscriber = register(&env.app, "rekeysub").await;
    let subscriber_id = account_id(&env.state.db, "rekeysub").await;
    let remote = insert_remote_account(&env.state.db, "rekeyremote").await;
    let parent_uri = "https://remote.example/statuses/parent";
    let orphan = insert_remote_status(
        &env.state.db,
        remote,
        "orphan child",
        "https://remote.example/statuses/orphan-child",
        None,
        Some(parent_uri),
    )
    .await;
    let subscription =
        yonder::groups::threads::subscribe(&env.state.db, subscriber_id, orphan, true, true, 20)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(subscription.root_status_id, orphan);

    // Subscribing through the API to another orphan chains upward as
    // far as possible, stores the default flags, and enqueues an
    // expansion for the unresolved chain top.
    let api_orphan = insert_remote_status(
        &env.state.db,
        remote,
        "api orphan child",
        "https://remote.example/statuses/api-orphan-child",
        None,
        Some("https://remote.example/statuses/api-missing-parent"),
    )
    .await;
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{api_orphan}/thread_subscription"),
        Some(&subscriber),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["root_id"].as_str().unwrap(), api_orphan.to_string());
    assert_eq!(body["in_timeline"], true);
    assert_eq!(body["notify"], true);
    // Repeating the subscribe while the expansion is inside its grace
    // window must not amplify the job queue.
    let (status, repeat) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{api_orphan}/thread_subscription"),
        Some(&subscriber),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeat}");
    let expansion_enqueues = queued_jobs(&env, yonder::jobs::Queue::Bulk)
        .await
        .into_iter()
        .filter(|job| {
            job["kind"] == "thread_expand"
                && job["payload"]["status_id"].as_i64() == Some(api_orphan)
        })
        .count();
    assert_eq!(
        expansion_enqueues, 1,
        "subscribe expansion enqueue was not deduplicated"
    );

    // The orphan reply is itself a reply (`in_reply_to_uri` set), so
    // the home read path must admit the same self-keyed chain that the
    // fan-out writer indexed.
    run_fanout(&env.state, orphan, true).await;
    assert!(zscore(&env, subscriber_id, orphan).await.is_some());
    assert!(
        home_ids(&env, &subscriber).await.contains(&orphan),
        "home revalidation dropped a self-keyed orphan reply"
    );

    // Even before the parent exists, a newer descendant's ancestor
    // chain contains the orphan key, so the subscription still fans
    // out. This is the chain matching that makes asynchronous
    // re-keying safe rather than load-bearing.
    let early_reply = insert_remote_status(
        &env.state.db,
        remote,
        "reply before parent arrival",
        "https://remote.example/statuses/early-reply",
        Some(orphan),
        None,
    )
    .await;
    run_fanout(&env.state, early_reply, true).await;
    assert!(
        zscore(&env, subscriber_id, early_reply).await.is_some(),
        "orphan-keyed subscription did not match a descendant chain"
    );

    let parent =
        insert_remote_status(&env.state.db, remote, "late parent", parent_uri, None, None).await;
    sqlx::query("UPDATE statuses SET in_reply_to_id=$2, in_reply_to_account_id=$3 WHERE id=$1")
        .bind(orphan)
        .bind(parent)
        .bind(remote)
        .execute(&env.state.db)
        .await
        .unwrap();
    let moved = yonder::groups::threads::rekey_subscriptions_for_tree(&env.state.db, parent, 20)
        .await
        .unwrap();
    assert_eq!(moved, 1);
    let state = yonder::groups::threads::state(&env.state.db, subscriber_id, parent)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.root_status_id, parent);
    assert!(
        yonder::groups::threads::state(&env.state.db, subscriber_id, orphan)
            .await
            .unwrap()
            .is_none(),
        "orphan-keyed row remains after re-keying"
    );
    let late_reply = insert_remote_status(
        &env.state.db,
        remote,
        "reply after rekey",
        "https://remote.example/statuses/late-reply",
        Some(orphan),
        None,
    )
    .await;
    run_fanout(&env.state, late_reply, true).await;
    assert!(
        zscore(&env, subscriber_id, late_reply).await.is_some(),
        "re-keyed subscription stopped matching the thread"
    );

    // The optional sweep itself only fans out ordinary expansion jobs;
    // run it inline and verify the re-keyed remote root is selected.
    let job = yonder::activitypub::thread::ThreadRefreshJob::new(env.state.ap.clone().unwrap());
    let ctx = JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    };
    job.run(&ctx, &json!({})).await.unwrap();
    assert!(
        queued_jobs(&env, yonder::jobs::Queue::Bulk)
            .await
            .iter()
            .any(|job| job["kind"] == "thread_expand"
                && job["payload"]["status_id"].as_i64() == Some(parent)),
        "thread refresh did not enqueue the subscribed remote root"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_local_reply_appears_in_home_notifies_lists_and_unsubscribe_stops() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "threadauthor").await;
    let replier = register(&env.app, "threadreplier").await;
    let subscriber = register(&env.app, "threadsub").await;
    let timeline_only = register(&env.app, "threadtimelineonly").await;
    let timeline_only_id = account_id(&env.state.db, "threadtimelineonly").await;
    let notify_only = register(&env.app, "threadnotifyonly").await;
    let notify_only_id = account_id(&env.state.db, "threadnotifyonly").await;
    let subscriber_id = account_id(&env.state.db, "threadsub").await;

    let (status, group) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&author),
        Some(json!({"username": "threadgroup", "display_name": "Thread group"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{group}");
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let root = post(
        &env.app,
        &author,
        json!({"status": "group thread root", "group_id": group_id}),
    )
    .await;

    let path = format!("/api/v1/yonder/statuses/{root}/thread_subscription");
    let (status, state) = request(
        &env.app,
        "POST",
        &path,
        Some(&subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["root_id"].as_str().unwrap(), root.to_string());
    assert_eq!(state["following"], true);
    let (status, state) = request(&env.app, "GET", &path, Some(&subscriber), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["in_timeline"], true);
    assert_eq!(state["notify"], true);

    for (token, in_timeline, notify) in [(&timeline_only, true, false), (&notify_only, false, true)]
    {
        let (status, state) = request(
            &env.app,
            "POST",
            &path,
            Some(token),
            Some(json!({"in_timeline": in_timeline, "notify": notify})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{state}");
    }

    let reply = post(
        &env.app,
        &author,
        json!({"status": "first update", "in_reply_to_id": root}),
    )
    .await;
    run_fanout(&env.state, reply, true).await;
    assert!(
        zscore(&env, subscriber_id, reply).await.is_some(),
        "subscriber home index missed the thread reply"
    );
    assert!(
        home_ids(&env, &subscriber).await.contains(&reply),
        "home revalidation dropped the thread reply"
    );
    assert!(
        notification_events(&env)
            .await
            .contains(&("status".to_string(), subscriber_id)),
        "thread reply did not enqueue a status notification"
    );
    assert!(
        zscore(&env, timeline_only_id, reply).await.is_some(),
        "in_timeline subscription missed the reply"
    );
    assert!(
        !notification_events(&env)
            .await
            .contains(&("status".to_string(), timeline_only_id)),
        "notify=false still enqueued a thread notification"
    );
    assert!(
        zscore(&env, notify_only_id, reply).await.is_none(),
        "in_timeline=false still indexed the reply"
    );
    assert!(
        notification_events(&env)
            .await
            .contains(&("status".to_string(), notify_only_id)),
        "notify-only subscription missed the notification"
    );

    // The ordinary home reply rule only admits replies to the viewer,
    // self-replies and replies to followed accounts. A thread
    // subscription is its own admission path: a third-party reply in
    // the subscribed thread must survive SQL revalidation too.
    let third_party_reply = post(
        &env.app,
        &replier,
        json!({"status": "third-party update", "in_reply_to_id": root}),
    )
    .await;
    run_fanout(&env.state, third_party_reply, true).await;
    assert!(
        zscore(&env, subscriber_id, third_party_reply)
            .await
            .is_some(),
        "subscriber home index missed a third-party thread reply"
    );
    assert!(
        home_ids(&env, &subscriber)
            .await
            .contains(&third_party_reply),
        "home revalidation dropped a third-party thread reply"
    );

    let (status, threads) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/threads?scope=subscribed",
        Some(&subscriber),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{threads}");
    let item = threads
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["root_id"].as_str().unwrap() == root.to_string())
        .expect("subscribed thread missing from listing");
    assert_eq!(item["root"]["id"].as_str().unwrap(), root.to_string());
    assert_eq!(item["group"]["id"].as_str().unwrap(), group_id.to_string());
    assert!(
        item["replies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(reply) }),
        "listing missed the unread reply: {item}"
    );
    let marker: Option<i64> = sqlx::query_scalar(
        "SELECT last_seen_status_id FROM thread_subscriptions WHERE account_id=$1 AND root_status_id=$2",
    )
    .bind(subscriber_id)
    .bind(root)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        marker,
        Some(third_party_reply),
        "read did not advance the marker to the newest scanned reply"
    );
    let (_, threads) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/threads?scope=subscribed",
        Some(&subscriber),
        None,
    )
    .await;
    let item = threads
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["root_id"].as_str().unwrap() == root.to_string())
        .unwrap();
    assert!(
        item["replies"].as_array().unwrap().is_empty(),
        "second read repeated the marked reply: {item}"
    );

    let events_before = notification_events(&env)
        .await
        .iter()
        .filter(|event| *event == &("status".to_string(), subscriber_id))
        .count();
    let (status, state) = request(&env.app, "DELETE", &path, Some(&subscriber), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["following"], false);
    let second = post(
        &env.app,
        &author,
        json!({"status": "after unsubscribe", "in_reply_to_id": root}),
    )
    .await;
    run_fanout(&env.state, second, true).await;
    assert!(zscore(&env, subscriber_id, second).await.is_none());
    assert!(
        !home_ids(&env, &subscriber).await.contains(&second),
        "home revalidation still admitted a reply after unsubscribe"
    );
    let status_events = || async {
        notification_events(&env)
            .await
            .iter()
            .filter(|event| *event == &("status".to_string(), subscriber_id))
            .count()
    };
    assert_eq!(
        status_events().await,
        events_before,
        "unsubscribe did not stop thread notifications"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn visibility_and_mute_gates_block_indexing_and_notifications() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "privateauthor").await;
    let subscriber = register(&env.app, "privatesub").await;
    let subscriber_id = account_id(&env.state.db, "privatesub").await;
    let muted_subscriber = register(&env.app, "mutedsub").await;
    let muted_subscriber_id = account_id(&env.state.db, "mutedsub").await;
    let blocking_subscriber = register(&env.app, "blockingsub").await;
    let blocking_subscriber_id = account_id(&env.state.db, "blockingsub").await;
    let timeline_mute_subscriber = register(&env.app, "timelinemutesub").await;
    let timeline_mute_subscriber_id = account_id(&env.state.db, "timelinemutesub").await;
    let author_id = account_id(&env.state.db, "privateauthor").await;
    let root = post(&env.app, &author, json!({"status": "public root"})).await;
    let path = format!("/api/v1/yonder/statuses/{root}/thread_subscription");
    let (status, body) = request(
        &env.app,
        "POST",
        &path,
        Some(&subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(
        &env.app,
        "POST",
        &path,
        Some(&muted_subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(
        &env.app,
        "POST",
        &path,
        Some(&blocking_subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(
        &env.app,
        "POST",
        &path,
        Some(&timeline_mute_subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query("INSERT INTO mutes (account_id, target_account_id) VALUES ($1, $2)")
        .bind(muted_subscriber_id)
        .bind(author_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO mutes (account_id, target_account_id, hide_notifications) VALUES ($1, $2, false)",
    )
    .bind(timeline_mute_subscriber_id)
    .bind(author_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2)")
        .bind(blocking_subscriber_id)
        .bind(author_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let reply = post(
        &env.app,
        &author,
        json!({
            "status": "followers-only update",
            "visibility": "private",
            "in_reply_to_id": root,
        }),
    )
    .await;
    run_fanout(&env.state, reply, true).await;
    assert!(zscore(&env, subscriber_id, reply).await.is_none());
    assert!(!home_ids(&env, &subscriber).await.contains(&reply));
    assert!(
        !notification_events(&env)
            .await
            .contains(&("status".to_string(), subscriber_id)),
        "invisible reply enqueued a notification"
    );

    // Mutes do not make a public reply invisible, so the subscriber may
    // still receive the timeline side effect according to their flags;
    // the notification side is explicitly suppressed before enqueueing.
    let public_reply = post(
        &env.app,
        &author,
        json!({"status": "public update", "in_reply_to_id": root}),
    )
    .await;
    run_fanout(&env.state, public_reply, true).await;
    assert!(
        notification_events(&env)
            .await
            .contains(&("status".to_string(), subscriber_id)),
        "visible public reply did not notify the unmuted subscriber"
    );
    assert!(
        !notification_events(&env)
            .await
            .contains(&("status".to_string(), muted_subscriber_id)),
        "hide-notifications mute enqueued a thread notification"
    );
    assert!(
        notification_events(&env)
            .await
            .contains(&("status".to_string(), timeline_mute_subscriber_id)),
        "a timeline-only mute suppressed a notification it does not hide"
    );
    assert!(zscore(&env, blocking_subscriber_id, public_reply)
        .await
        .is_none());
    assert!(
        !notification_events(&env)
            .await
            .contains(&("status".to_string(), blocking_subscriber_id)),
        "blocked author enqueued a thread notification"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announce_origin_reply_notifies_even_when_published_long_ago() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let subscriber = register(&env.app, "announcesub").await;
    let subscriber_id = account_id(&env.state.db, "announcesub").await;
    let author = insert_remote_account(&env.state.db, "announceauthor").await;
    let author_actor = "https://remote.example/users/announceauthor";
    let group_actor = "https://remote.example/c/announcegroup";
    let followers = "https://remote.example/c/announcegroup/followers";
    insert_remote_group(&env.state.db, "announcegroup", group_actor, followers).await;

    let root_uri = "https://remote.example/statuses/announce-root";
    let root = insert_remote_status(
        &env.state.db,
        author,
        "announced thread root",
        root_uri,
        None,
        None,
    )
    .await;
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{root}/thread_subscription"),
        Some(&subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A verified same-origin group redistributes the author's reply.
    // The object is deliberately old: Announce provenance, not the
    // object timestamp, is the delivery signal for thread subscribers.
    let reply_uri = "https://remote.example/statuses/announce-reply";
    let object = json!({
        "id": reply_uri,
        "type": "Page",
        "name": "reply title",
        "content": "<p>announced reply</p>",
        "attributedTo": author_actor,
        "inReplyTo": root_uri,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers],
        "published": "2024-01-01T00:00:00Z"
    });
    let create = json!({
        "id": format!("{author_actor}/activities/create-announce-reply"),
        "type": "Create",
        "actor": author_actor,
        "object": object,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        create,
        vec![group_actor.to_string()],
        vec![followers.to_string()],
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let reply: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(reply_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    let timeline_job = queued_jobs(&env, yonder::jobs::Queue::Timeline)
        .await
        .into_iter()
        .find(|job| {
            job["kind"] == "timeline_fan_out" && job["payload"]["status_id"].as_i64() == Some(reply)
        })
        .expect("Announce materialization did not enqueue timeline fan-out");
    assert_eq!(
        timeline_job["payload"]["thread_notify"].as_bool(),
        Some(true),
        "Announce-origin materialization was marked as a backfill"
    );

    let ctx = JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    };
    TimelineFanOutJob
        .run(&ctx, &timeline_job["payload"])
        .await
        .unwrap();
    assert!(
        notification_events(&env)
            .await
            .contains(&("status".to_string(), subscriber_id)),
        "Announce-origin reply did not notify the thread subscriber"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetched_backfill_indexes_without_notifying() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let subscriber = register(&env.app, "backfillsub").await;
    let subscriber_id = account_id(&env.state.db, "backfillsub").await;
    let remote = insert_remote_account(&env.state.db, "backfillremote").await;
    let root = insert_remote_status(
        &env.state.db,
        remote,
        "remote root",
        "https://remote.example/statuses/backfill-root",
        None,
        None,
    )
    .await;
    let reply = insert_remote_status(
        &env.state.db,
        remote,
        "backfilled reply",
        "https://remote.example/statuses/backfill-reply",
        Some(root),
        None,
    )
    .await;
    let path = format!("/api/v1/yonder/statuses/{root}/thread_subscription");
    let (status, body) = request(
        &env.app,
        "POST",
        &path,
        Some(&subscriber),
        Some(json!({"in_timeline": true, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // `thread_notify=false` is the provenance flag written for
    // IngestOrigin::Fetch materialization. The reply still belongs in
    // the opted-in home index, but the backfill must not notify.
    run_fanout(&env.state, reply, false).await;
    assert!(zscore(&env, subscriber_id, reply).await.is_some());
    assert!(home_ids(&env, &subscriber).await.contains(&reply));
    assert!(
        !notification_events(&env)
            .await
            .contains(&("status".to_string(), subscriber_id)),
        "backfilled reply enqueued a notification"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_subscription_accepts_any_status_and_preserves_omitted_flags() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "thread_contract_author").await;
    let root = post(
        &env.app,
        &author,
        json!({"status": "contract root", "visibility": "public"}),
    )
    .await;
    let child = post(
        &env.app,
        &author,
        json!({"status": "contract child", "in_reply_to_id": root}),
    )
    .await;

    // The endpoint accepts any visible status in the thread and keys
    // the subscription to the currently resolved root.
    let child_path = format!("/api/v1/yonder/statuses/{child}/thread_subscription");
    let (status, body) = request(
        &env.app,
        "POST",
        &child_path,
        Some(&author),
        Some(json!({"in_timeline": false, "notify": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["root_id"], root.to_string());
    assert_eq!(body["following"], true);
    assert_eq!(body["in_timeline"], false);
    assert_eq!(body["notify"], true);

    // Omitted flags preserve the effective state rather than resetting
    // it to the table defaults.
    let root_path = format!("/api/v1/yonder/statuses/{root}/thread_subscription");
    let (status, body) = request(&env.app, "POST", &root_path, Some(&author), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["in_timeline"], false);
    assert_eq!(body["notify"], true);

    let (status, body) = request(&env.app, "GET", &child_path, Some(&author), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["root_id"], root.to_string());
    assert_eq!(body["following"], true);

    let (status, body) = request(&env.app, "DELETE", &child_path, Some(&author), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["following"], false);
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM thread_subscriptions WHERE root_status_id=$1")
            .bind(root)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_entity_renders_thread_root_and_subscription_state() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "entitythreadauthor").await;
    let subscriber = register(&env.app, "entitythreadsub").await;
    let root = post(
        &env.app,
        &author,
        json!({"status": "entity thread root", "visibility": "public"}),
    )
    .await;
    let standalone = post(
        &env.app,
        &author,
        json!({"status": "entity standalone", "visibility": "public"}),
    )
    .await;
    let reply = post(
        &env.app,
        &author,
        json!({"status": "entity thread reply", "in_reply_to_id": root}),
    )
    .await;

    let subscribe_path = format!("/api/v1/yonder/statuses/{reply}/thread_subscription");
    let (status, body) = request(
        &env.app,
        "POST",
        &subscribe_path,
        Some(&subscriber),
        Some(json!({"in_timeline": false, "notify": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for id in [root, reply] {
        let (status, entity) = request(
            &env.app,
            "GET",
            &format!("/api/v1/statuses/{id}"),
            Some(&subscriber),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{entity}");
        assert_eq!(entity["yonder"]["thread"]["root_id"], root.to_string());
        assert_eq!(entity["yonder"]["thread"]["following"], true);
        assert_eq!(entity["yonder"]["thread"]["notifying"], false);
    }

    let (status, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{root}"),
        Some(&author),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entity}");
    assert_eq!(entity["yonder"]["thread"]["root_id"], root.to_string());
    assert_eq!(entity["yonder"]["thread"]["following"], false);
    assert_eq!(entity["yonder"]["thread"]["notifying"], false);

    let (status, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{standalone}"),
        Some(&subscriber),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entity}");
    assert!(entity["yonder"]["group"].is_null(), "{entity}");
    assert!(entity["yonder"]["thread"].is_null(), "{entity}");
    assert!(entity["yonder"].get("votes").is_none(), "{entity}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_collision_merges_flags_with_existing_canonical_row() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let _subscriber = register(&env.app, "rekeymergesub").await;
    let subscriber_id = account_id(&env.state.db, "rekeymergesub").await;
    let remote = insert_remote_account(&env.state.db, "rekeymergeauthor").await;
    let root_uri = "https://remote.example/statuses/rekey-merge-root";
    let root = insert_remote_status(
        &env.state.db,
        remote,
        "rekey merge root",
        root_uri,
        None,
        None,
    )
    .await;
    let orphan = insert_remote_status(
        &env.state.db,
        remote,
        "rekey merge orphan",
        "https://remote.example/statuses/rekey-merge-orphan",
        None,
        Some(root_uri),
    )
    .await;

    // The canonical subscription is deliberately the restrictive one:
    // if the re-key pass dropped the orphan row's flags on collision,
    // notify would silently flip from true to false.
    yonder::groups::threads::subscribe(&env.state.db, subscriber_id, root, false, false, 20)
        .await
        .unwrap()
        .unwrap();
    yonder::groups::threads::subscribe(&env.state.db, subscriber_id, orphan, true, true, 20)
        .await
        .unwrap()
        .unwrap();

    sqlx::query("UPDATE statuses SET in_reply_to_id=$2, in_reply_to_account_id=$3 WHERE id=$1")
        .bind(orphan)
        .bind(root)
        .bind(remote)
        .execute(&env.state.db)
        .await
        .unwrap();
    let moved = yonder::groups::threads::rekey_subscriptions_for_tree(&env.state.db, root, 20)
        .await
        .unwrap();
    assert_eq!(moved, 1);
    let state = yonder::groups::threads::state(&env.state.db, subscriber_id, root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.root_status_id, root);
    assert!(
        state.notify,
        "re-key collision dropped the orphan row's notify flag"
    );
    assert!(
        state.in_timeline,
        "re-key collision dropped the orphan row's in_timeline flag"
    );
    assert!(
        yonder::groups::threads::state(&env.state.db, subscriber_id, orphan)
            .await
            .unwrap()
            .is_none(),
        "orphan-keyed row remains after re-keying"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announce_origin_does_not_claim_thread_path_but_still_notifies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let _subscriber = register(&env.app, "announcepathsub").await;
    let subscriber_id = account_id(&env.state.db, "announcepathsub").await;
    let author = insert_remote_account(&env.state.db, "announcepathauthor").await;
    let author_actor = "https://remote.example/users/announcepathauthor";
    let group_actor = "https://remote.example/c/announcepathgroup";
    let followers = "https://remote.example/c/announcepathgroup/followers";
    insert_remote_group(&env.state.db, "announcepathgroup", group_actor, followers).await;
    // The author is followed locally, so the ThreadPath audience gate
    // would pass — only the origin gate may keep the walk lazy.
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(subscriber_id)
        .bind(author)
        .execute(&env.state.db)
        .await
        .unwrap();

    // The reply's parent is not materialized locally, so the reply is
    // an orphan with an unresolved `in_reply_to_uri` — the exact shape
    // `reply_needs_path` matches.
    let missing_parent_uri = "https://remote.example/statuses/announcepath-missing-parent";
    let reply_uri = "https://remote.example/statuses/announcepath-reply";
    let object = json!({
        "id": reply_uri,
        "type": "Note",
        "content": "<p>announced orphan reply</p>",
        "attributedTo": author_actor,
        "inReplyTo": missing_parent_uri,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers],
        "published": "2024-01-01T00:00:00Z"
    });
    let create = json!({
        "id": format!("{author_actor}/activities/create-announce-path-reply"),
        "type": "Create",
        "actor": author_actor,
        "object": object,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        create,
        vec![group_actor.to_string()],
        vec![followers.to_string()],
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let reply: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(reply_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    assert!(
        !queued_jobs(&env, yonder::jobs::Queue::RemoteBulk)
            .await
            .iter()
            .any(|job| job["kind"] == "thread_path"
                && job["payload"]["status_id"].as_i64() == Some(reply)),
        "group Announce redistribution claimed a ThreadPath walk"
    );
    let timeline_job = queued_jobs(&env, yonder::jobs::Queue::Timeline)
        .await
        .into_iter()
        .find(|job| {
            job["kind"] == "timeline_fan_out" && job["payload"]["status_id"].as_i64() == Some(reply)
        })
        .expect("Announce materialization did not enqueue timeline fan-out");
    assert_eq!(
        timeline_job["payload"]["thread_notify"].as_bool(),
        Some(true),
        "Announce-origin materialization was marked as a backfill"
    );

    yonder::groups::threads::subscribe(&env.state.db, subscriber_id, reply, true, true, 20)
        .await
        .unwrap()
        .unwrap();
    run_fanout(&env.state, reply, true).await;
    assert!(
        notification_events(&env)
            .await
            .contains(&("status".to_string(), subscriber_id)),
        "Announce-origin orphan reply did not notify the thread subscriber"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribed_listing_pages_backlog_without_skipping_visible_replies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let subscriber = register(&env.app, "backlogsub").await;
    let subscriber_id = account_id(&env.state.db, "backlogsub").await;
    let remote = insert_remote_account(&env.state.db, "backlogauthor").await;
    let root = insert_remote_status(
        &env.state.db,
        remote,
        "backlog root",
        "https://remote.example/statuses/backlog-root",
        None,
        None,
    )
    .await;
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{root}/thread_subscription"),
        Some(&subscriber),
        Some(json!({"in_timeline": false, "notify": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut created = Vec::new();
    for index in 0..25 {
        created.push(
            insert_remote_status(
                &env.state.db,
                remote,
                &format!("backlog reply {index}"),
                &format!("https://remote.example/statuses/backlog-reply-{index}"),
                Some(root),
                None,
            )
            .await,
        );
    }

    async fn read_page(env: &Env, subscriber: &str, root: i64) -> Vec<i64> {
        let (status, threads) = request(
            &env.app,
            "GET",
            "/api/v1/yonder/threads?scope=subscribed",
            Some(subscriber),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{threads}");
        let item = threads
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["root_id"].as_str().unwrap() == root.to_string())
            .expect("backlog thread missing")
            .clone();
        item["replies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["id"].as_str()?.parse::<i64>().ok())
            .collect::<Vec<_>>()
    }

    let first = read_page(&env, &subscriber, root).await;
    assert_eq!(first, created[..20], "first page was not the oldest twenty");
    let marker: Option<i64> = sqlx::query_scalar(
        "SELECT last_seen_status_id FROM thread_subscriptions WHERE account_id=$1 AND root_status_id=$2",
    )
    .bind(subscriber_id)
    .bind(root)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        marker,
        Some(created[19]),
        "full visible page advanced past unreturned replies"
    );

    let second = read_page(&env, &subscriber, root).await;
    assert_eq!(
        second,
        created[20..],
        "second page skipped or repeated replies"
    );
    let marker: Option<i64> = sqlx::query_scalar(
        "SELECT last_seen_status_id FROM thread_subscriptions WHERE account_id=$1 AND root_status_id=$2",
    )
    .bind(subscriber_id)
    .bind(root)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(marker, Some(created[24]));
    assert!(
        read_page(&env, &subscriber, root).await.is_empty(),
        "third read repeated drained backlog replies"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_subscription_form_body_validates_booleans() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "formthreadauthor").await;
    let root = post(
        &env.app,
        &author,
        json!({"status": "form root", "visibility": "public"}),
    )
    .await;
    let path = format!("/api/v1/yonder/statuses/{root}/thread_subscription");

    let (status, body) = form_request(
        &env.app,
        "POST",
        &path,
        &author,
        "in_timeline=false&notify=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["in_timeline"], false);
    assert_eq!(body["notify"], true);

    for body in ["in_timeline=maybe", "notify=perhaps"] {
        let (status, response) = form_request(&env.app, "POST", &path, &author, body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {response}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_inverted_search_finds_orphans_below_a_relinked_gap() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let _subscriber = register(&env.app, "deeprekeysub").await;
    let subscriber_id = account_id(&env.state.db, "deeprekeysub").await;
    let remote = insert_remote_account(&env.state.db, "deeprekeyauthor").await;
    let root_uri = "https://remote.example/statuses/deep-rekey-root";
    let middle_uri = "https://remote.example/statuses/deep-rekey-middle";
    let root = insert_remote_status(
        &env.state.db,
        remote,
        "deep rekey root",
        root_uri,
        None,
        None,
    )
    .await;
    let orphan = insert_remote_status(
        &env.state.db,
        remote,
        "deep rekey orphan",
        "https://remote.example/statuses/deep-rekey-orphan",
        None,
        Some(middle_uri),
    )
    .await;
    let subscription =
        yonder::groups::threads::subscribe(&env.state.db, subscriber_id, orphan, true, true, 20)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(subscription.root_status_id, orphan);

    // The pivot is two ancestor steps above the orphan key once the
    // missing middle row materializes and the orphan relinks to it.
    let middle = insert_remote_status(
        &env.state.db,
        remote,
        "deep rekey middle",
        middle_uri,
        Some(root),
        None,
    )
    .await;
    sqlx::query("UPDATE statuses SET in_reply_to_id=$2, in_reply_to_account_id=$3 WHERE id=$1")
        .bind(orphan)
        .bind(middle)
        .bind(remote)
        .execute(&env.state.db)
        .await
        .unwrap();
    let moved = yonder::groups::threads::rekey_subscriptions_for_tree(&env.state.db, root, 20)
        .await
        .unwrap();
    assert_eq!(moved, 1, "inverted re-key missed a depth-two descendant");
    assert!(
        yonder::groups::threads::state(&env.state.db, subscriber_id, root)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        yonder::groups::threads::state(&env.state.db, subscriber_id, orphan)
            .await
            .unwrap()
            .is_none()
    );
}

/// Insert a status with an explicit visibility/local pair. The parity
/// test bypasses the posting API because it only exercises the
/// read-side visibility primitives.
async fn insert_visibility_status(
    db: &PgPool,
    account_id: i64,
    visibility: &str,
    local: bool,
    uri: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, visibility, local, uri) \
         VALUES ($1,$2,$3,$4,$5) RETURNING id",
    )
    .bind(account_id)
    .bind(format!("parity {visibility} status"))
    .bind(visibility)
    .bind(local)
    .bind(uri)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_visibility_helpers_match_can_see_across_the_matrix() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let db = env.state.db.clone();

    register(&env.app, "vbauthor").await;
    let local_author = account_id(&db, "vbauthor").await;
    let remote_author = insert_remote_account(&db, "vbauthorremote").await;
    register(&env.app, "vbplain").await;
    let plain = account_id(&db, "vbplain").await;
    register(&env.app, "vbfollower").await;
    let follower = account_id(&db, "vbfollower").await;
    register(&env.app, "vbmentioned").await;
    let mentioned = account_id(&db, "vbmentioned").await;
    register(&env.app, "vbblocker").await;
    let blocker = account_id(&db, "vbblocker").await;
    register(&env.app, "vbblocked").await;
    let blocked = account_id(&db, "vbblocked").await;
    register(&env.app, "vbdomainblock").await;
    let domain_blocker = account_id(&db, "vbdomainblock").await;
    register(&env.app, "vbgroupfollower").await;
    let group_follower = account_id(&db, "vbgroupfollower").await;
    let remote_viewer = insert_remote_account(&db, "vbviewerremote").await;

    // Follower-of-author, blocks in both directions and a per-user
    // domain block on the remote author's domain.
    for author in [local_author, remote_author] {
        sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
            .bind(follower)
            .bind(author)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2)")
            .bind(blocker)
            .bind(author)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2)")
            .bind(author)
            .bind(blocked)
            .execute(&db)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO account_domain_blocks (account_id, domain) VALUES ($1, 'remote.example')",
    )
    .bind(domain_blocker)
    .execute(&db)
    .await
    .unwrap();

    // A verified group post: followers of the group see the
    // followers-only object when its followers collection was
    // addressed. The gate SQL is shared, but the batch composition
    // must still include it.
    let group_actor = "https://remote.example/c/vbgroup";
    let group = insert_remote_group(
        &db,
        "vbgroup",
        group_actor,
        "https://remote.example/c/vbgroup/followers",
    )
    .await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(group_follower)
        .bind(group)
        .execute(&db)
        .await
        .unwrap();

    // Every visibility level for both a local and a remote author,
    // each with and without a mention of the `mentioned` viewer.
    let mut matrix: Vec<i64> = Vec::new();
    for (author, local, prefix) in [
        (local_author, true, "http://127.0.0.1:4000/statuses/vb"),
        (remote_author, false, "https://remote.example/statuses/vb"),
    ] {
        for visibility in [
            "public",
            "unlisted",
            "local",
            "followers_only",
            "private",
            "direct",
        ] {
            for with_mention in [false, true] {
                let uri = format!("{prefix}-{visibility}-{with_mention}");
                let id = insert_visibility_status(&db, author, visibility, local, &uri).await;
                if with_mention {
                    sqlx::query(
                        "INSERT INTO status_mentions (status_id, account_id) VALUES ($1,$2)",
                    )
                    .bind(id)
                    .bind(mentioned)
                    .execute(&db)
                    .await
                    .unwrap();
                }
                matrix.push(id);
            }
        }
    }
    let group_status = insert_visibility_status(
        &db,
        remote_author,
        "followers_only",
        false,
        "https://remote.example/statuses/vb-group-post",
    )
    .await;
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source, followers_addressed) \
         VALUES ($1, $2, 'announce', true)",
    )
    .bind(group_status)
    .bind(group)
    .execute(&db)
    .await
    .unwrap();
    matrix.push(group_status);

    let viewers: Vec<(&str, i64)> = vec![
        ("local author", local_author),
        ("remote author", remote_author),
        ("plain", plain),
        ("follower", follower),
        ("mentioned", mentioned),
        ("blocker", blocker),
        ("blocked", blocked),
        ("domain blocker", domain_blocker),
        ("group follower", group_follower),
        ("remote viewer", remote_viewer),
    ];
    let viewer_ids: Vec<i64> = viewers.iter().map(|(_, id)| *id).collect();

    // The batch inversion must agree with `can_see` for every
    // (status, viewer) pair — this is the parity contract W-6 guards.
    for status_id in &matrix {
        let row = yonder::posts::load(&db, *status_id)
            .await
            .unwrap()
            .expect("inserted status must load");
        let batch = yonder::posts::viewers_who_can_see(&db, &row, &viewer_ids)
            .await
            .unwrap();
        for (name, viewer) in &viewers {
            let single = yonder::posts::can_see(&db, &row, Some(*viewer))
                .await
                .unwrap();
            assert_eq!(
                batch.contains(viewer),
                single,
                "visibility parity mismatch: status {status_id} ({}), viewer {name}",
                row.visibility
            );
        }
    }

    // The batch author-hiding inversion must agree with
    // `author_hidden` for every viewer in both block directions and
    // for domain blocks.
    for author in [local_author, remote_author] {
        let batch_hidden =
            yonder::social::visibility::hidden_author_viewers(&db, &viewer_ids, author)
                .await
                .unwrap();
        for (name, viewer) in &viewers {
            let single = yonder::social::visibility::author_hidden(&db, *viewer, author)
                .await
                .unwrap();
            assert_eq!(
                batch_hidden.contains(viewer),
                single,
                "author-hidden parity mismatch: author {author}, viewer {name}"
            );
        }
    }

    // Notification-mute parity: an active hide-notifications mute, a
    // timeline-only mute and an expired mute all behave identically in
    // the single and batch forms.
    register(&env.app, "vbmutenotif").await;
    let mute_notif = account_id(&db, "vbmutenotif").await;
    register(&env.app, "vbmutetimeline").await;
    let mute_timeline = account_id(&db, "vbmutetimeline").await;
    register(&env.app, "vbmuteexpired").await;
    let mute_expired = account_id(&db, "vbmuteexpired").await;
    sqlx::query("INSERT INTO mutes (account_id, target_account_id) VALUES ($1, $2)")
        .bind(mute_notif)
        .bind(local_author)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mutes (account_id, target_account_id, hide_notifications) VALUES ($1, $2, false)")
        .bind(mute_timeline)
        .bind(local_author)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mutes (account_id, target_account_id, expires_at) VALUES ($1, $2, now() - interval '1 hour')")
        .bind(mute_expired)
        .bind(local_author)
        .execute(&db)
        .await
        .unwrap();
    let mute_viewers: Vec<i64> = viewer_ids
        .iter()
        .copied()
        .chain([mute_notif, mute_timeline, mute_expired])
        .collect();
    let batch_muted =
        yonder::social::visibility::notification_muted_viewers(&db, &mute_viewers, local_author)
            .await
            .unwrap();
    assert!(batch_muted.contains(&mute_notif));
    assert!(!batch_muted.contains(&mute_timeline));
    assert!(!batch_muted.contains(&mute_expired));
    for viewer in &mute_viewers {
        let single = yonder::social::visibility::notification_muted(&db, *viewer, local_author)
            .await
            .unwrap();
        assert_eq!(
            batch_muted.contains(viewer),
            single,
            "notification-mute parity mismatch: viewer {viewer}"
        );
    }
}
