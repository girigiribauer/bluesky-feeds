use super::fake_bluesky_api::FakeBlueskyApi;
use super::fake_umami::FakeUmami;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use bluesky_feeds::{
    app,
    state::{AppState, SharedState},
};
use std::sync::Arc;
use tokio::sync::RwLock;
use tower::ServiceExt;

pub struct TestClient {
    pub router: Router,
    pub state: SharedState,
    pub bluesky_api: FakeBlueskyApi,
    pub umami: FakeUmami,
}

impl TestClient {
    pub async fn new() -> Self {
        let bluesky_api = FakeBlueskyApi::start().await;
        let umami = FakeUmami::start().await;
        let state = create_test_state(&bluesky_api.url, &umami.url).await;
        let router = app(state.clone());
        Self {
            router,
            state,
            bluesky_api,
            umami,
        }
    }

    pub async fn get_feed_skeleton(
        &self,
        feed_uri: &str,
        auth_header: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req_builder = Request::builder()
            .uri(format!(
                "/xrpc/app.bsky.feed.getFeedSkeleton?feed={}",
                feed_uri
            ))
            .header("Host", "feeds.localhost")
            .method("GET");

        if let Some(token) = auth_header {
            req_builder = req_builder.header("Authorization", token);
        }

        let request = req_builder.body(Body::empty()).unwrap();

        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("Request failed");

        let status = response.status();
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();

        let body_json: serde_json::Value = if body_bytes.is_empty() {
            serde_json::json!(null)
        } else {
            serde_json::from_slice(&body_bytes).unwrap_or_else(
                |_| serde_json::json!({ "raw": String::from_utf8_lossy(&body_bytes) }),
            )
        };

        (status, body_json)
    }

    pub async fn get_health(&self) -> (StatusCode, String) {
        let request = Request::builder()
            .uri("/health")
            .method("GET")
            .header("Host", "feeds.localhost")
            .body(Body::empty())
            .unwrap();

        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("Request failed");
        let status = response.status();
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();

        (status, String::from_utf8_lossy(&body_bytes).to_string())
    }

    pub async fn get_did_json(&self) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .uri("/.well-known/did.json")
            .method("GET")
            .header("Host", "feeds.localhost")
            .body(Body::empty())
            .unwrap();

        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("Request failed");
        let status = response.status();
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();

        let body_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        (status, body_json)
    }
}

async fn create_test_state(bluesky_api_base: &str, umami_url: &str) -> SharedState {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS helloworld_posts (
            uri TEXT PRIMARY KEY,
            cid TEXT NOT NULL,
            indexed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS fake_bluesky_posts (
            uri TEXT PRIMARY KEY,
            cid TEXT NOT NULL,
            indexed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS real_bluesky_posts (
            uri TEXT PRIMARY KEY,
            cid TEXT NOT NULL,
            indexed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS silentviews_posts (
            uri TEXT PRIMARY KEY,
            cid TEXT NOT NULL,
            indexed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS selfreference_ja_posts (
            uri TEXT PRIMARY KEY,
            cid TEXT NOT NULL,
            indexed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS cache (
            key        TEXT    PRIMARY KEY,
            value      TEXT    NOT NULL,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_cache_expires_at ON cache(expires_at);
        "#,
    )
    .execute(&db)
    .await
    .unwrap();

    AppState {
        http_client: reqwest::Client::new(),
        bluesky_api_base: bluesky_api_base.to_string(),
        service_auth: Arc::new(RwLock::new(bluesky_feeds::state::ServiceAuth {
            token: Some("mock_service_token_for_testing".to_string()),
            did: Some("did:plc:test123456789".to_string()),
        })),
        auth_handle: "test.example.com".to_string(),
        auth_password: "dummy".to_string(),
        helloworld_db: db.clone(),
        realfakebluesky_db: db.clone(),
        oneyearago_db: db.clone(),
        silentviews_db: db.clone(),
        selfreference_ja_db: db,
        umami: Some(bluesky_feeds::analytics::UmamiClient::new(
            umami_url.to_string(),
            "dummy_website_id".to_string(),
            Some("localhost".to_string()),
        )),
    }
}
