use axum::{routing::get, Json, Router};
use serde_json::{json, Value};
use sqlx::PgPool;

mod api;
mod federation;
mod follows;
mod ingest;
mod outbound;
mod store;
mod transitions;

/// A mock remote instance: serves the JSON documents `docs` maps on
/// an ephemeral loopback port for the lifetime of the test.
async fn serve_docs(build: impl FnOnce(&str) -> Vec<(&'static str, Value)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    for (path, doc) in build(&base) {
        app = app.route(
            path,
            get(move || {
                let doc = doc.clone();
                async move { Json(doc) }
            }),
        );
    }
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn collection_doc(base: &str, total_items: usize) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{base}/collections/picks"),
        "type": "OrderedCollection",
        "attributedTo": format!("{base}/users/owner"),
        "name": "Picks",
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "totalItems": total_items,
        "first": format!("{base}/collections/picks/pages/1"),
    })
}

fn collection_page(base: &str, page: usize, items: Vec<String>, next: bool) -> Value {
    let mut doc = json!({
        "id": format!("{base}/collections/picks/pages/{page}"),
        "type": "OrderedCollectionPage",
        "partOf": format!("{base}/collections/picks"),
        "orderedItems": items,
    });
    if next {
        doc["next"] = json!(format!("{base}/collections/picks/pages/{}", page + 1));
    }
    doc
}

/// Items spread across three hosts so the per-author cap (100 per
/// host for string items) does not fire before the total cap.
fn spread_items(start: usize, count: usize) -> Vec<String> {
    (start..start + count)
        .map(|n| format!("https://h{}.example/objects/{}", n % 3, n))
        .collect()
}

async fn seed_pull_owner(db: &PgPool, base: &str) -> i64 {
    let actor_id = format!("{base}/users/owner");
    let inbox = format!("{actor_id}/inbox");
    // Several isolated document servers can exist in one test database;
    // their owners share the fixed remote domain, so key the username on
    // the ephemeral port rather than colliding on `(username, domain)`.
    let username = format!("pullowner{}", base.rsplit(':').next().unwrap_or("x"));
    sqlx::query_scalar(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, actor_data) \
         VALUES ('remote.example', $3, $1, $1, $2, $4) \
         ON CONFLICT (actor_id) DO UPDATE SET actor_id = EXCLUDED.actor_id \
         RETURNING id",
    )
    .bind(&actor_id)
    .bind(&inbox)
    .bind(&username)
    .bind(json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": username,
        "inbox": inbox,
    }))
    .fetch_one(db)
    .await
    .unwrap()
}
