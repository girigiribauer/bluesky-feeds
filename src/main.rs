use bluesky_feeds::app;
use bluesky_feeds::state::AppState;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!("Starting Rust Bluesky Feed Generator...");

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    tracing::info!("Log initialized");

    let handle = std::env::var("APP_HANDLE").unwrap_or_else(|_| "girigiribauer.com".to_string());
    let password = std::env::var("APP_PASSWORD").unwrap_or_default();

    if password.is_empty() {
        println!("Error: APP_PASSWORD environment variable is not set.");
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
        panic!("APP_PASSWORD is missing");
    }

    let database_url = std::env::var("HELLOWORLD_DB_URL")
        .unwrap_or_else(|_| "sqlite:data/helloworld.db".to_string());
    tracing::info!("Connecting to database: {}", database_url);

    let helloworld_db = bsky_core::database::connect_database(&database_url).await?;

    let realfakebluesky_db_url = std::env::var("REALFAKEBLUESKY_DB_URL")
        .unwrap_or_else(|_| "sqlite:data/fakebluesky.db".to_string());
    tracing::info!(
        "Connecting to realfakebluesky database: {}",
        realfakebluesky_db_url
    );
    let realfakebluesky_db = bsky_core::database::connect_database(&realfakebluesky_db_url).await?;

    let oneyearago_db_url = std::env::var("ONEYEARAGO_DB_URL")
        .unwrap_or_else(|_| "sqlite:data/oneyearago.db".to_string());
    tracing::info!(
        "Connecting to oneyearago cache database: {}",
        oneyearago_db_url
    );
    let oneyearago_db = bsky_core::database::connect_database(&oneyearago_db_url).await?;
    oneyearago::cache::migrate(&oneyearago_db).await?;

    let silentviews_db_url = std::env::var("SILENTVIEWS_DB_URL")
        .unwrap_or_else(|_| "sqlite:data/silentviews.db".to_string());
    tracing::info!("Connecting to silentviews database: {}", silentviews_db_url);
    let silentviews_db = bsky_core::database::connect_database(&silentviews_db_url).await?;

    let selfreference_ja_db_url = std::env::var("SELFREFERENCE_JA_DB_URL")
        .unwrap_or_else(|_| "sqlite:data/selfreference-ja.db".to_string());
    tracing::info!(
        "Connecting to selfreference-ja database: {}",
        selfreference_ja_db_url
    );
    let selfreference_ja_db =
        bsky_core::database::connect_database(&selfreference_ja_db_url).await?;

    let http_client = reqwest::Client::builder()
        .user_agent("BlueskyFeedGenerator/1.0 (girigiribauer.com)")
        .build()
        .expect("Failed to build HTTP client");

    let (initial_token, initial_did) = if !handle.is_empty() && !password.is_empty() {
        match todoapp::authenticate(&http_client, &handle, &password).await {
            Ok((token, did)) => {
                tracing::info!("Initial authentication successful (DID: {})", did);
                (Some(token), Some(did))
            }
            Err(e) => {
                tracing::warn!("Initial authentication failed: {}. Feeds requiring auth will fail until first request triggers re-auth.", e);
                (None, None)
            }
        }
    } else {
        tracing::warn!("No credentials provided. Feeds requiring auth will fail.");
        (None, None)
    };

    let umami = bluesky_feeds::analytics::UmamiClient::from_settings(
        std::env::var("UMAMI_HOST").ok(),
        std::env::var("UMAMI_WEBSITE_ID").ok(),
        Some(
            std::env::var("APP_HOSTNAME")
                .unwrap_or_else(|_| "feeds.bsky.girigiribauer.com".to_string()),
        ),
    );
    if umami.is_none() {
        tracing::info!("Analytics disabled: UMAMI_HOST or UMAMI_WEBSITE_ID is not set");
    }

    let app_state = AppState {
        http_client,
        bluesky_api_base: "https://api.bsky.app".to_string(),
        service_auth: Arc::new(RwLock::new(bluesky_feeds::state::ServiceAuth {
            token: initial_token,
            did: initial_did,
        })),
        auth_handle: handle,
        auth_password: password,
        helloworld_db,
        realfakebluesky_db,
        oneyearago_db,
        silentviews_db,
        selfreference_ja_db,
        umami,
    };

    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    println!("Attempting to bind/listen on {}", addr);
    tracing::info!("Rust feed server listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;

    println!("Server started successfully");
    let router = app(app_state);
    axum::serve(listener, router).await?;

    Ok(())
}
