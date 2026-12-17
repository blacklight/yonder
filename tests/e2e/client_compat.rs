//! Epic-26 client-API compatibility tests — the Mastodon/Pleroma
//! endpoints mobile apps (Moshidon, official Mastodon) hit on every
//! session: markers, announcements, v1 filters, push subscriptions,
//! status source/history/batch, trends, notification policy,
//! featured tags, familiar followers, domain-block preview,
//! conversation mutes, suggestions.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    Router,
};
use redis::AsyncCommands;
use serde_json::{json, Value};
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{Dispatcher, JobHandler},
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    #[allow(dead_code)]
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
        &mut config.rate_limit.media,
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
        .join(format!("yonder-cc-{}", uuid::Uuid::new_v4()))
        .display()
        .to_string();

    let dispatcher = Dispatcher::new(&redis_handle, &config.jobs);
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

async fn register(app: &Router, username: &str, email: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/accounts")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username, "email": email,
                        "password": "hunter2-password", "agreement": true, "locale": "en",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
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
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(json!(null));
    (status, headers, body)
}

async fn post_status(app: &Router, token: &str, text: &str) -> Value {
    let (code, _, body) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(json!({"status": text})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    body
}

#[tokio::test(flavor = "multi_thread")]
async fn markers_round_trip() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "marker", "m@x.test").await;
    let status = post_status(&env.app, &token, "hello").await;

    // Empty before first save.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/markers?timeline[]=home&timeline[]=notifications",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body, json!({}));

    // Form-encoded save, like the apps send.
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::post("/api/v1/markers")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(format!(
                    "home[last_read_id]={}&notifications[last_read_id]={}",
                    status["id"].as_str().unwrap(),
                    status["id"].as_str().unwrap()
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/markers?timeline[]=home",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["home"]["last_read_id"], status["id"]);
    assert_eq!(body["home"]["version"], 1);
    // Unrequested timelines stay absent.
    assert!(body.get("notifications").is_none());

    // Second save bumps the version.
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/markers",
        Some(&token),
        Some(json!({"home": {"last_read_id": status["id"].as_str().unwrap()}})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["home"]["version"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn announcements_empty_and_dismiss_404() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "ann", "a@x.test").await;
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/announcements?with_dismissed=false",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body, json!([]));
    let (code, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/announcements/1/dismiss",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn v1_filters_crud() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "filt", "f@x.test").await;

    // Create via the v1 phrase shape.
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/filters",
        Some(&token),
        Some(json!({
            "phrase": "spoiler",
            "context": ["home", "public"],
            "irreversible": true,
            "whole_word": true,
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["phrase"], "spoiler");
    assert_eq!(body["context"], json!(["home", "public"]));
    assert_eq!(body["irreversible"], true);
    assert_eq!(body["whole_word"], true);
    let id = body["id"].as_str().unwrap().to_string();

    // The v2 list sees the same row (keyword view).
    let (code, _, body) = request(&env.app, "GET", "/api/v2/filters", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["keywords"][0]["keyword"], "spoiler");

    // v1 list + show + update + delete.
    let (code, _, body) = request(&env.app, "GET", "/api/v1/filters", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body.as_array().unwrap().len(), 1);
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/filters/{id}"),
        Some(&token),
        Some(json!({"phrase": "cw: spoiler"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["phrase"], "cw: spoiler");
    let (code, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/filters/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (_, _, body) = request(&env.app, "GET", "/api/v1/filters", Some(&token), None).await;
    assert_eq!(body, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn status_source_history_batch_and_mute() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "src", "s@x.test").await;
    let status = post_status(&env.app, &token, "**bold** markdown?").await;
    let id = status["id"].as_str().unwrap();

    // Source returns raw text.
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}/source"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["text"], "**bold** markdown?");

    // History starts with just the live version.
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}/history"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["content"].as_str().unwrap(), status["content"]);

    // An edit makes it two versions, oldest first.
    let (code, _, _) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{id}"),
        Some(&token),
        Some(json!({"status": "edited text"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (_, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}/history"),
        Some(&token),
        None,
    )
    .await;
    let versions = body.as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0]["content"].as_str().unwrap(), status["content"]);
    assert!(versions[1]["content"]
        .as_str()
        .unwrap()
        .contains("edited text"));

    // Batch fetch by id[].
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses?id[]={id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["id"], id);

    // Mute → muted=true on the entity; unmute → false.
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/mute"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["muted"], true);
    let (_, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/unmute"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["muted"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_mute_hides_notifications() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.test").await;
    let bob = register(&env.app, "bob", "b@x.test").await;
    let status = post_status(&env.app, &alice, "root of thread").await;
    let id = status["id"].as_str().unwrap();

    // Bob replies, mentioning Alice — the reply generates her
    // `mention` notification.
    let (code, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "@alice reply", "in_reply_to_id": id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    // Notifications generate via the `NotificationFanout` job — no
    // worker runs in the test env, so drain the streams manually
    // (fan-out rides `notifications`, its products `default`).
    let mut conn = env.state.redis.conn().await.unwrap();
    for name in ["notifications", "default"] {
        let key = env.state.redis.key(&format!("queue:{name}"));
        let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
        for entry in reply.ids {
            if let Some(v) = entry.map.get("job") {
                let body: String = redis::from_redis_value(v).unwrap();
                let envelope = yonder::jobs::queue::decode(&body).unwrap();
                if envelope.kind == yonder::jobs::JobKind::NotificationFanout {
                    yonder::notifications::fanout::NotificationFanoutJob
                        .run(
                            &yonder::jobs::JobContext {
                                db: env.state.db.clone(),
                                redis: env.state.redis.clone(),
                                config: env.state.config().clone(),
                                media: env.state.media.clone(),
                            },
                            &envelope.payload,
                        )
                        .await
                        .unwrap();
                }
            }
            let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
        }
    }
    let (_, _, body) = request(&env.app, "GET", "/api/v1/notifications", Some(&alice), None).await;
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");

    // Muting the *root* hides the reply notification.
    request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/mute"),
        Some(&alice),
        None,
    )
    .await;
    let (_, _, body) = request(&env.app, "GET", "/api/v1/notifications", Some(&alice), None).await;
    assert_eq!(body, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn trends_endpoints() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "tr", "t@x.test").await;
    let fan = register(&env.app, "trfan", "trf@x.test").await;
    let status = post_status(&env.app, &token, "trending #trendtest").await;
    // Another account's favourite makes it trend (self-approval doesn't).
    let (code, _, _) = request(
        &env.app,
        "POST",
        &format!(
            "/api/v1/statuses/{}/favourite",
            status["id"].as_str().unwrap()
        ),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    for path in [
        "/api/v1/trends",
        "/api/v1/trends/statuses",
        "/api/v1/trends/links",
    ] {
        let (code, _, _) = request(&env.app, "GET", path, Some(&token), None).await;
        assert_eq!(code, StatusCode::OK, "{path}");
    }
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/trends/statuses",
        Some(&token),
        None,
    )
    .await;
    let ids: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(ids.contains(&status["id"].as_str().unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn trending_statuses_window_ranking_remote_and_pagination() {
    let mut config = Config::default();
    config.timelines.trending_posts_window_hours = 6;
    // The test mutates interaction timestamps after the first read —
    // disable the snapshot cache so every request ranks the current rows.
    config.timelines.trends_cache_seconds = 0;
    let Some(env) = test_env(config).await else {
        return;
    };
    let author = register(&env.app, "trwa", "trwa@x.test").await;
    let fan1 = register(&env.app, "trwf1", "trwf1@x.test").await;
    let fan2 = register(&env.app, "trwf2", "trwf2@x.test").await;
    let hot = post_status(&env.app, &author, "hot post").await;
    let cold = post_status(&env.app, &author, "cold post").await;
    let hot_id = hot["id"].as_str().unwrap();
    let cold_id = cold["id"].as_str().unwrap();

    // Two kinds of engagement outrank one; likes on a materialized
    // remote post count toward the same chart as local posts.
    for (token, path) in [
        (&fan1, format!("/api/v1/statuses/{hot_id}/favourite")),
        (&fan2, format!("/api/v1/statuses/{hot_id}/reblog")),
        (&fan1, format!("/api/v1/statuses/{cold_id}/favourite")),
    ] {
        let (code, _, body) = request(&env.app, "POST", &path, Some(token), None).await;
        assert_eq!(code, StatusCode::OK, "{path}: {body}");
    }
    let remote_account: i64 = sqlx::query_scalar(concat!(
        "INSERT INTO accounts (username, domain, actor_id) ",
        "VALUES ('remote_trw', 'remote.example', 'https://remote.example/users/remote_trw') ",
        "RETURNING id"
    ))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let remote_status: i64 = sqlx::query_scalar(concat!(
        "INSERT INTO statuses (account_id, content, visibility, local, uri) ",
        "VALUES ($1, 'remote hot post', 'public', false, ",
        "'https://remote.example/statuses/trw-remote') RETURNING id"
    ))
    .bind(remote_account)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{remote_status}/favourite"),
        Some(&fan2),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let (code, headers, body) = request(
        &env.app,
        "GET",
        "/api/v1/trends/statuses?limit=2",
        Some(&fan1),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert_eq!(ids.first(), Some(&hot_id), "{ids:?}");
    assert_eq!(ids.len(), 2, "{ids:?}");
    let link = headers
        .get(axum::http::header::LINK)
        .expect("full ranked page emits a pagination Link")
        .to_str()
        .unwrap();
    assert!(link.contains("rel=\"next\""), "{link}");
    assert!(link.contains("offset=2"), "{link}");

    let (code, _, page2) = request(
        &env.app,
        "GET",
        "/api/v1/trends/statuses?limit=2&offset=2",
        Some(&fan1),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{page2}");
    assert_eq!(page2.as_array().unwrap().len(), 1, "{page2}");
    let mut all_ids: Vec<String> = ids.iter().map(|id| (*id).to_string()).collect();
    all_ids.extend(
        page2
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str().map(str::to_string)),
    );
    let remote_id = remote_status.to_string();
    assert!(all_ids.contains(&cold_id.to_string()), "{all_ids:?}");
    assert!(all_ids.contains(&remote_id), "{all_ids:?}");

    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/trends/statuses?offset=9223372036854775807",
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 0, "{body}");

    // The rest of the interaction ledgers join the score as distinct
    // kinds: one favourite (above) + reaction + reply + quote + vote.
    let cold_db_id: i64 = cold_id.parse().unwrap();
    let fan1_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'trwf1' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let fan2_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'trwf2' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    sqlx::query(concat!(
        "INSERT INTO emoji_reactions (account_id, status_id, emoji) ",
        "VALUES ($1, $2, '🔥')"
    ))
    .bind(fan1_id)
    .bind(cold_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    // A second reaction of the same kind from the same account is
    // engagement noise, not another point.
    sqlx::query(concat!(
        "INSERT INTO emoji_reactions (account_id, status_id, emoji) ",
        "VALUES ($1, $2, '🚀')"
    ))
    .bind(fan1_id)
    .bind(cold_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let reply_candidate_id: i64 = sqlx::query_scalar(concat!(
        "INSERT INTO statuses (account_id, content, visibility, local, in_reply_to_id, ",
        "in_reply_to_account_id) VALUES ($1, 'a reply', 'public', true, $2, ",
        "(SELECT account_id FROM statuses WHERE id = $2)) RETURNING id"
    ))
    .bind(fan2_id)
    .bind(cold_db_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // A private reply is conversation traffic, not a public trend
    // signal; it must not add fan1's missing reply kind.
    sqlx::query(concat!(
        "INSERT INTO statuses (account_id, content, visibility, local, in_reply_to_id, ",
        "in_reply_to_account_id) VALUES ($1, 'a private reply', 'private', true, $2, ",
        "(SELECT account_id FROM statuses WHERE id = $2))"
    ))
    .bind(fan1_id)
    .bind(cold_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(concat!(
        "INSERT INTO statuses (account_id, content, visibility, local, quote_of_id) ",
        "VALUES ($1, 'a quote', 'public', true, $2)"
    ))
    .bind(fan1_id)
    .bind(cold_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let poll_id: i64 = sqlx::query_scalar("INSERT INTO polls (status_id) VALUES ($1) RETURNING id")
        .bind(cold_db_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO poll_options (poll_id, idx, title) VALUES ($1, 0, 'yes')")
        .bind(poll_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE statuses SET poll_id = $1 WHERE id = $2")
        .bind(poll_id)
        .bind(cold_db_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO poll_votes (poll_id, account_id, option_idx) VALUES ($1, $2, 0)")
        .bind(poll_id)
        .bind(fan2_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // Even an interacted-with boost wrapper is not itself a trending
    // post; engagement belongs on the original it points at.
    let boost_wrapper_id: i64 =
        sqlx::query_scalar("SELECT id FROM statuses WHERE reblog_of_id = $1")
            .bind(hot_id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    sqlx::query("INSERT INTO favourites (account_id, status_id) VALUES ($1, $2)")
        .bind(fan1_id)
        .bind(boost_wrapper_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    // A reply can be engaging, but the reply itself is not a
    // top-level trending post.
    sqlx::query("INSERT INTO favourites (account_id, status_id) VALUES ($1, $2)")
        .bind(fan1_id)
        .bind(reply_candidate_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let cfg = env.state.config();
    let ranked =
        yonder::timelines::trending::trending(&env.state.db, &env.state.cache, &cfg.timelines, 6)
            .await
            .unwrap();
    let cold_score = ranked
        .iter()
        .find(|row| row.status_id == cold_db_id)
        .map(|row| row.score);
    assert_eq!(cold_score, Some(5), "{ranked:?}");
    assert!(
        !ranked.iter().any(|row| row.status_id == boost_wrapper_id),
        "{ranked:?}"
    );
    assert!(
        !ranked.iter().any(|row| row.status_id == reply_candidate_id),
        "{ranked:?}"
    );

    // Discovery amplification is consent- and context-sensitive:
    // sensitive posts and discovery opt-outs drop out of the chart.
    sqlx::query("UPDATE statuses SET sensitive = true WHERE id = $1")
        .bind(cold_db_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let ranked =
        yonder::timelines::trending::trending(&env.state.db, &env.state.cache, &cfg.timelines, 6)
            .await
            .unwrap();
    assert!(
        !ranked.iter().any(|row| row.status_id == cold_db_id),
        "{ranked:?}"
    );
    sqlx::query("UPDATE statuses SET sensitive = false WHERE id = $1")
        .bind(cold_db_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query(concat!(
        "UPDATE accounts SET discoverable = false ",
        "WHERE id = (SELECT account_id FROM statuses WHERE id = $1)"
    ))
    .bind(cold_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let ranked =
        yonder::timelines::trending::trending(&env.state.db, &env.state.cache, &cfg.timelines, 6)
            .await
            .unwrap();
    assert!(
        !ranked.iter().any(|row| row.status_id == cold_db_id),
        "{ranked:?}"
    );
    sqlx::query(concat!(
        "UPDATE accounts SET discoverable = true ",
        "WHERE id = (SELECT account_id FROM statuses WHERE id = $1)"
    ))
    .bind(cold_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    // Suspended actors stop contributing to the aggregate without
    // erasing the legitimate engagement that remains.
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE id = $1")
        .bind(fan2_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let ranked =
        yonder::timelines::trending::trending(&env.state.db, &env.state.cache, &cfg.timelines, 6)
            .await
            .unwrap();
    let cold_score = ranked
        .iter()
        .find(|row| row.status_id == cold_db_id)
        .map(|row| row.score);
    assert_eq!(cold_score, Some(3), "{ranked:?}");
    sqlx::query("UPDATE accounts SET suspended_at = NULL WHERE id = $1")
        .bind(fan2_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // The configured six-hour window is driven by interaction time,
    // not by the post's own age: aging hot's like and boost drops it.
    let hot_db_id: i64 = hot_id.parse().unwrap();
    sqlx::query(concat!(
        "UPDATE favourites SET created_at = now() - interval '7 hours' ",
        "WHERE status_id = $1"
    ))
    .bind(hot_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(concat!(
        "UPDATE statuses SET created_at = now() - interval '7 hours' ",
        "WHERE reblog_of_id = $1"
    ))
    .bind(hot_db_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (code, _, body) = request(&env.app, "GET", "/api/v1/trends/statuses", None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(!ids.contains(&hot_id), "{ids:?}");
    assert!(ids.contains(&cold_id), "{ids:?}");

    // The API's explicit period remains an override for clients that
    // deliberately ask for a wider window.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/trends/statuses?period=month",
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(ids.contains(&hot_id), "{ids:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn notification_policy_and_requests() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "pol", "p@x.test").await;

    // `policy` no longer falls into `{id}` → 400; it returns defaults.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/notifications/policy",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["filter_not_followers"], false);
    assert_eq!(body["summary"]["pending_requests_count"], 0);

    let (code, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/notifications/policy",
        Some(&token),
        Some(json!({"filter_not_followers": true})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["filter_not_followers"], true);
    // Persisted.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/notifications/policy",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["filter_not_followers"], true);

    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/notifications/requests",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body, json!([]));
    let (code, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/notifications/requests/1/accept",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn push_subscription_crud() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "push", "pu@x.test").await;
    // The `push` scope is a distinct base scope — registration issues
    // `read write`; grant it like an OAuth authorize would.
    sqlx::query("UPDATE oauth_access_tokens SET scopes = scopes || ' push'")
        .execute(&env.state.db)
        .await
        .unwrap();

    let (code, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/push/subscription",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/push/subscription",
        Some(&token),
        Some(json!({
            "subscription": {"endpoint": "https://push.example/sub/1", "keys": {"p256dh": "k1", "auth": "a1"}},
            "data": {"alerts": {"favourite": false}},
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["endpoint"], "https://push.example/sub/1");
    assert_eq!(body["alerts"]["favourite"], false);
    assert_eq!(body["alerts"]["mention"], true);

    // Update alerts.
    let (code, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/push/subscription",
        Some(&token),
        Some(json!({"data": {"alerts": {"favourite": true}}})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["alerts"]["favourite"], true);

    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/push/subscription",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(body.get("server_key").is_some());

    let (code, _, _) = request(
        &env.app,
        "DELETE",
        "/api/v1/push/subscription",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/push/subscription",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn featured_tags_flow() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "ft", "ft@x.test").await;
    post_status(&env.app, &token, "post about #rust and #fediverse").await;

    // Suggestions surface used tags.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/featured_tags/suggestions",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(!body.as_array().unwrap().is_empty());

    // Feature one, read own + per-account lists.
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/featured_tags",
        Some(&token),
        Some(json!({"name": "#rust"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "rust");
    assert_eq!(body["statuses_count"], 1);
    let ft_id = body["id"].as_str().unwrap().to_string();

    let (_, _, creds) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&token),
        None,
    )
    .await;
    let account_id = creds["id"].as_str().unwrap();
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/accounts/{account_id}/featured_tags"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["name"], "rust");

    let (code, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/featured_tags/{ft_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn accounts_search_and_familiar_followers() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alicex", "ax@x.test").await;
    let bob = register(&env.app, "bobx", "bx@x.test").await;
    let carol = register(&env.app, "carolx", "cx@x.test").await;
    let (_, _, creds) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&carol),
        None,
    )
    .await;
    let carol_id = creds["id"].as_str().unwrap();

    // accounts/search hits local users.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/search?q=carolx",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["acct"], "carolx");

    // alice follows bob; bob follows carol → bob is a familiar
    // follower of carol for alice.
    let (_, _, bob_creds) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&bob),
        None,
    )
    .await;
    let bob_id = bob_creds["id"].as_str().unwrap().to_string();
    for (token, target_id) in [(&alice, &bob_id), (&bob, &carol_id.to_string())] {
        let (code, _, body) = request(
            &env.app,
            "POST",
            &format!("/api/v1/accounts/{target_id}/follow"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/accounts/familiar_followers?id[]={carol_id}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["id"], carol_id);
    assert_eq!(body[0]["accounts"][0]["acct"], "bobx");
}

#[tokio::test(flavor = "multi_thread")]
async fn domain_preview_suggestions_extended_desc() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "dp", "dp@x.test").await;

    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/domain_blocks/preview?domain=example.com",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["followingCount"], 0);

    let (code, _, body) = request(&env.app, "GET", "/api/v2/suggestions", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body, json!([]));

    // No extended description configured → 404 (Mastodon semantics).
    let (code, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/instance/extended_description",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn media_get_v1() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "med", "md@x.test").await;
    // Unknown id → 404 under v1 too (route exists).
    let (code, _, _) = request(&env.app, "GET", "/api/v1/media/999999", Some(&token), None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

/// `/about` data surface — branding assets served from the
/// `instance.*_path` config, `{id,text}` rule entities, a resolved
/// `contact.account`, `usage.users.active_month` and `source_url`.
#[tokio::test(flavor = "multi_thread")]
async fn instance_about_surface() {
    let dir = std::env::temp_dir().join(format!("yonder-about-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let logo = dir.join("logo.png");
    let banner = dir.join("banner.png");
    std::fs::write(&logo, b"\x89PNG fake").unwrap();
    std::fs::write(&banner, b"\x89PNG fake").unwrap();

    let mut config = Config::default();
    config.instance.logo_path = Some(logo.display().to_string());
    config.instance.banner_path = Some(banner.display().to_string());
    config.instance.rules = vec!["Be kind".into(), "No spam".into()];
    config.instance.contact_name = Some("The Admin".into());
    config.instance.contact_email = Some("admin@x.test".into());
    config.instance.contact_url = Some(format!("{BASE}/@carol"));
    let Some(env) = test_env(config).await else {
        return;
    };
    let token = register(&env.app, "carol", "carol@x.test").await;
    post_status(&env.app, &token, "hello about").await;

    // Branding assets serve from the configured paths.
    for (path, mime) in [
        ("/api/v1/instance/logo", "image/png"),
        ("/api/v1/instance/banner", "image/png"),
    ] {
        let (status, headers, _) = request(&env.app, "GET", path, None, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(headers["content-type"], mime, "{path}");
        assert!(
            headers["cache-control"]
                .to_str()
                .unwrap()
                .contains("public"),
            "{path}"
        );
    }

    // v2 entity: Mastodon shapes plus Yonder contact extensions.
    let (status, _, body) = request(&env.app, "GET", "/api/v2/instance", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["thumbnail"]["url"],
        format!("{BASE}/api/v1/instance/banner")
    );
    assert_eq!(
        body["icon"][0]["src"],
        format!("{BASE}/api/v1/instance/logo")
    );
    assert_eq!(body["rules"][0], json!({"id": "1", "text": "Be kind"}));
    assert_eq!(body["rules"][1], json!({"id": "2", "text": "No spam"}));
    assert_eq!(body["contact"]["name"], "The Admin");
    assert_eq!(body["contact"]["email"], "admin@x.test");
    assert_eq!(body["contact"]["account"]["username"], "carol");
    assert_eq!(body["usage"]["users"]["active_month"], 1);
    assert_eq!(body["source_url"], env!("CARGO_PKG_REPOSITORY"));
    // The v2 entity carries the same Akkoma-style `pleroma` block —
    // `fields_limits` drives the profile-edit caps regardless of which
    // entity shape a client reads.
    assert_eq!(
        body["pleroma"]["metadata"]["fields_limits"],
        json!({
            "max_fields": 10,
            "max_remote_fields": 10,
            "name_length": 250,
            "value_length": 2000,
        })
    );

    // v1 entity: `thumbnail` is a URL string, `contact_account` the
    // resolved entity, `rules` the same {id, text} shape.
    let (status, _, body) = request(&env.app, "GET", "/api/v1/instance", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["thumbnail"], format!("{BASE}/api/v1/instance/banner"));
    assert_eq!(body["contact_account"]["username"], "carol");
    assert_eq!(body["rules"][1]["text"], "No spam");
}

/// Unconfigured branding stays absent — 404s on the asset routes,
/// null thumbnail, empty icon list, null contact account.
#[tokio::test(flavor = "multi_thread")]
async fn instance_about_unconfigured() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    for path in ["/api/v1/instance/logo", "/api/v1/instance/banner"] {
        let (status, _, _) = request(&env.app, "GET", path, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (_, _, body) = request(&env.app, "GET", "/api/v2/instance", None, None).await;
    assert!(body["thumbnail"].is_null());
    assert_eq!(body["icon"], json!([]));
    assert_eq!(body["rules"], json!([]));
    assert!(body["contact"]["account"].is_null());
    assert_eq!(body["usage"]["users"]["active_month"], 0);

    // A remote contact_url never resolves to a local account.
    let mut config = Config::default();
    config.instance.contact_url = Some("https://remote.example/@admin".into());
    let Some(env) = test_env(config).await else {
        return;
    };
    let (_, _, body) = request(&env.app, "GET", "/api/v2/instance", None, None).await;
    assert!(body["contact"]["account"].is_null());
    assert_eq!(body["contact"]["url"], "https://remote.example/@admin");
}
