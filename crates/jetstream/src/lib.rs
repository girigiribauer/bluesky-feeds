mod app;
mod backoff;
mod cursor;
mod dispatch;
pub mod event;
mod watch;
pub mod ws;

#[cfg(test)]
mod local_jetstream;

pub use app::App;
pub use backoff::migrate_backoff;
pub use cursor::{adopt_legacy_cursor, migrate_cursor};
pub use event::{Event, Operation, PostDelete, PostEvent, PostRecord, SkipStats, POST_COLLECTION};
pub use watch::{migrate_watch, Notifier};
pub use ws::{SessionEnd, SessionOutcome, SkipCounters};

use backoff::{load_wait, save_wait, Backoff};
use dispatch::{Dispatcher, Progress};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use watch::{ConnectionStatus, Watch, WatchRule};

pub const DEFAULT_ENDPOINT: &str = "wss://jetstream1.us-east.bsky.network/subscribe";
const ETA_MIN_LAG_SECS: f64 = 60.0;

#[derive(Debug, Clone)]
pub struct ConsumerConfig {
    pub endpoint: String,
    pub wanted_collections: Vec<String>,
    pub queue_capacity: usize,
    pub app_queue_capacity: usize,
    pub idle_timeout: Duration,
    pub replay_buffer_us: i64,
    pub cursor_save_interval: Duration,
    pub metrics_interval: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    pub backoff_stable_step: Duration,
    pub watch_interval: Duration,
    pub stall_after: Duration,
    pub stall_remind_every: Duration,
}

impl Default for ConsumerConfig {
    fn default() -> Self {
        ConsumerConfig {
            endpoint: String::new(),
            wanted_collections: vec![POST_COLLECTION.to_string()],
            queue_capacity: 2048,
            app_queue_capacity: 1000,
            idle_timeout: Duration::from_secs(30),
            replay_buffer_us: 1_000_000,
            cursor_save_interval: Duration::from_secs(5),
            metrics_interval: Duration::from_secs(60),
            backoff_min: Duration::from_secs(5),
            backoff_max: Duration::from_secs(300),
            backoff_stable_step: Duration::from_secs(300),
            watch_interval: Duration::from_secs(60),
            stall_after: Duration::from_secs(30 * 60),
            stall_remind_every: Duration::from_secs(24 * 3600),
        }
    }
}

impl ConsumerConfig {
    pub fn from_env() -> Self {
        ConsumerConfig {
            endpoint: std::env::var("JETSTREAM_URL")
                .unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string()),
            ..ConsumerConfig::default()
        }
    }
}

fn reconnect_cursor_us(latest_us: i64, replay_buffer_us: i64) -> Option<i64> {
    if latest_us <= 0 {
        None
    } else {
        Some((latest_us - replay_buffer_us).max(1))
    }
}

fn catch_up_rate(first_us: i64, last_us: i64, elapsed: Duration) -> Option<f64> {
    let elapsed_us = elapsed.as_micros() as f64;
    if elapsed_us <= 0.0 || last_us <= first_us {
        return None;
    }
    Some((last_us - first_us) as f64 / elapsed_us)
}

fn lag_secs(last_time_us: Option<i64>, now_us: i64) -> f64 {
    last_time_us
        .map(|last| (now_us - last) as f64 / 1_000_000.0)
        .unwrap_or(0.0)
}

fn eta_secs(lag_secs: f64, catch_up_rate: Option<f64>) -> Option<f64> {
    match catch_up_rate {
        Some(rate) if rate > 1.0 && lag_secs >= ETA_MIN_LAG_SECS => Some(lag_secs / (rate - 1.0)),
        _ => None,
    }
}

struct Metrics {
    interval: Duration,
    window_start: Instant,
    processed: u64,
    first_time_us: Option<i64>,
    last_time_us: Option<i64>,
    reported_skips: SkipStats,
}

impl Metrics {
    fn new(interval: Duration) -> Self {
        Metrics {
            interval,
            window_start: Instant::now(),
            processed: 0,
            first_time_us: None,
            last_time_us: None,
            reported_skips: SkipStats::default(),
        }
    }

    fn record(&mut self, time_us: i64) {
        self.processed += 1;
        self.first_time_us.get_or_insert(time_us);
        self.last_time_us = Some(time_us);
    }

    fn maybe_report(
        &mut self,
        queue_len: usize,
        queue_capacity: usize,
        app_queues: &str,
        counters: &SkipCounters,
    ) {
        let elapsed = self.window_start.elapsed();
        if elapsed < self.interval {
            return;
        }

        let snapshot = counters.snapshot();
        let skips = snapshot.since(&self.reported_skips);
        let rate = self.processed as f64 / elapsed.as_secs_f64();
        let lag_secs = lag_secs(self.last_time_us, chrono::Utc::now().timestamp_micros());
        let rate_of_catch_up = match (self.first_time_us, self.last_time_us) {
            (Some(first), Some(last)) => catch_up_rate(first, last, elapsed),
            _ => None,
        };

        tracing::info!(
            "METRICS [{}s]: processed={} rate={:.1}/s queue={}/{} apps{{{}}} lag={:.1}s advance={} eta={} skip{{json={},non_commit={},other_coll={},unknown_op={},no_record={},loose={},binary={}}}",
            elapsed.as_secs(),
            self.processed,
            rate,
            queue_len,
            queue_capacity,
            app_queues,
            lag_secs,
            rate_of_catch_up
                .map(|rate| format!("{:.1}x", rate))
                .unwrap_or_else(|| "-".to_string()),
            eta_secs(lag_secs, rate_of_catch_up)
                .map(|secs| format!("{:.1}m", secs / 60.0))
                .unwrap_or_else(|| "-".to_string()),
            skips.json_error,
            skips.non_commit,
            skips.other_collection,
            skips.unknown_operation,
            skips.missing_record,
            skips.loose_record,
            skips.binary_frame,
        );

        self.window_start = Instant::now();
        self.processed = 0;
        self.first_time_us = None;
        self.last_time_us = None;
        self.reported_skips = snapshot;
    }
}

pub async fn start_consumer(
    cursor_pool: sqlx::SqlitePool,
    config: ConsumerConfig,
    apps: Vec<Arc<dyn App>>,
    notifier: Option<Arc<dyn Notifier>>,
) {
    let initial_cursor_us: Option<i64> =
        sqlx::query_scalar("SELECT cursor_us FROM jetstream_cursor WHERE id = 1")
            .fetch_optional(&cursor_pool)
            .await
            .unwrap_or(None);
    tracing::info!(
        "Jetstream initial cursor from DB: {:?} us",
        initial_cursor_us
    );

    let progress = Arc::new(Progress::new(initial_cursor_us.unwrap_or(0)));
    let feeds: Vec<&str> = apps.iter().map(|app| app.label()).collect();
    let feeds = feeds.join("、");
    let dispatcher = Dispatcher::start(apps, config.app_queue_capacity, progress.clone());

    {
        let progress_for_save = progress.clone();
        let pool_for_save = cursor_pool.clone();
        let interval = config.cursor_save_interval;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                save_cursor(&pool_for_save, &progress_for_save).await;
            }
        });
    }

    let status = ConnectionStatus::new();
    match notifier {
        Some(notifier) => {
            let watch = Watch {
                pool: cursor_pool.clone(),
                progress: progress.clone(),
                status: status.clone(),
                notifier,
                rule: WatchRule {
                    stall_after: config.stall_after,
                    remind_every: config.stall_remind_every,
                },
                interval: config.watch_interval,
                feeds,
            };
            tokio::spawn(watch.run());
            tracing::info!("Stall notification is on");
        }
        None => tracing::warn!("Stall notification is off"),
    }

    let counters = Arc::new(SkipCounters::default());
    let mut metrics = Metrics::new(config.metrics_interval);
    let mut backoff = Backoff::new(
        config.backoff_min,
        config.backoff_max,
        config.backoff_stable_step,
    );
    if let Some(stored) = load_wait(&cursor_pool).await {
        let wait = backoff.resume(stored);
        tracing::info!("Waiting {:?} before the first Jetstream connection", wait);
        tokio::time::sleep(wait).await;
    }

    loop {
        let mut saved_wait = backoff.wait_after(Duration::ZERO);
        save_wait(&cursor_pool, saved_wait).await;

        let cursor_us = reconnect_cursor_us(progress.dispatched_us(), config.replay_buffer_us);
        let url = ws::build_subscribe_url(&config.endpoint, &config.wanted_collections, cursor_us);
        tracing::info!("Starting Jetstream connection with cursor: {:?}", cursor_us);

        let (tx, mut rx) = mpsc::channel(config.queue_capacity);
        let session = tokio::spawn(ws::run_session(
            url,
            tx,
            config.idle_timeout,
            counters.clone(),
        ));

        let session_start = Instant::now();
        let mut processed = 0u64;
        let mut first_event_at: Option<Instant> = None;
        let mut stable = Duration::ZERO;
        while let Some(event) = rx.recv().await {
            let time_us = event.time_us();
            if first_event_at.is_none() {
                status.receiving();
            }
            stable = first_event_at.get_or_insert_with(Instant::now).elapsed();
            let wait = backoff.wait_after(stable);
            if wait != saved_wait {
                save_wait(&cursor_pool, wait).await;
                saved_wait = wait;
            }
            dispatcher.dispatch(event).await;
            processed += 1;
            metrics.record(time_us);
            metrics.maybe_report(
                rx.len(),
                config.queue_capacity,
                &dispatcher.queue_report(),
                &counters,
            );
        }

        let outcome = session.await;
        save_cursor(&cursor_pool, &progress).await;

        status.disconnected(outcome.as_ref().ok().map(|outcome| &outcome.end));
        let refused = matches!(
            &outcome,
            Ok(SessionOutcome {
                end: SessionEnd::Refused { .. },
                ..
            })
        );
        let wait = if refused {
            backoff.refused()
        } else {
            backoff.disconnected(stable)
        };
        save_wait(&cursor_pool, wait).await;

        match outcome {
            Ok(outcome) => tracing::warn!(
                "Jetstream disconnected: {:?}. processed={}, duration={}s, stable={}s, blocked={}ms, skips={:?}. Reconnecting in {} seconds...",
                outcome.end,
                processed,
                session_start.elapsed().as_secs(),
                stable.as_secs(),
                outcome.send_blocked_ms,
                outcome.skips,
                wait.as_secs()
            ),
            Err(e) => tracing::error!(
                "Jetstream reader task failed: {}. Reconnecting in {} seconds...",
                e,
                wait.as_secs()
            ),
        }
        tokio::time::sleep(wait).await;
    }
}

async fn save_cursor(pool: &sqlx::SqlitePool, progress: &Progress) {
    let cursor = progress.safe_cursor_us();
    if cursor <= 0 {
        return;
    }
    if let Err(e) =
        sqlx::query("INSERT OR REPLACE INTO jetstream_cursor (id, cursor_us) VALUES (1, ?)")
            .bind(cursor)
            .execute(pool)
            .await
    {
        tracing::warn!("Failed to save Jetstream cursor: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_jetstream::{post_json, LocalJetstream, RefusingServer, Script};
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::SqlitePool;

    async fn cursor_pool(initial_us: Option<i64>) -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS jetstream_cursor (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                cursor_us INTEGER NOT NULL
            );
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        migrate_backoff(&pool).await.unwrap();
        migrate_watch(&pool).await.unwrap();
        if let Some(cursor) = initial_us {
            sqlx::query("INSERT INTO jetstream_cursor (id, cursor_us) VALUES (1, ?)")
                .bind(cursor)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn stored_cursor(pool: &SqlitePool) -> Option<i64> {
        sqlx::query_scalar("SELECT cursor_us FROM jetstream_cursor WHERE id = 1")
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    fn test_config(endpoint: String) -> ConsumerConfig {
        ConsumerConfig {
            endpoint,
            queue_capacity: 8,
            idle_timeout: Duration::from_millis(300),
            cursor_save_interval: Duration::from_millis(20),
            metrics_interval: Duration::from_millis(50),
            backoff_min: Duration::from_millis(10),
            backoff_max: Duration::from_secs(1),
            ..ConsumerConfig::default()
        }
    }

    /// 待ち時間は最短5秒・最長5分で、5分安定するごとに減り、30秒投稿が来なければ切る設定になっていること
    #[test]
    fn test_default_reconnect_settings() {
        let config = ConsumerConfig::default();

        assert_eq!(config.backoff_min, Duration::from_secs(5));
        assert_eq!(config.backoff_max, Duration::from_secs(300));
        assert_eq!(config.backoff_stable_step, Duration::from_secs(300));
        assert_eq!(config.idle_timeout, Duration::from_secs(30));
    }

    /// 30分進まなければ知らせ、止まったままなら1日ごとに知らせ直す設定になっていること
    #[test]
    fn test_default_stall_notification_settings() {
        let config = ConsumerConfig::default();

        assert_eq!(config.stall_after, Duration::from_secs(1800));
        assert_eq!(config.stall_remind_every, Duration::from_secs(86400));
    }

    /// 再接続時は、カーソルを巻き戻してから繋ぐこと
    #[test]
    fn test_reconnect_cursor_rewinds_by_replay_buffer() {
        assert_eq!(
            reconnect_cursor_us(1_700_000_000_000_000, 1_000_000),
            Some(1_699_999_999_000_000)
        );
    }

    /// カーソルが未取得のときは、指定なし（ライブ追従）で繋ぐこと
    #[test]
    fn test_reconnect_cursor_is_none_when_unknown() {
        assert_eq!(reconnect_cursor_us(0, 1_000_000), None);
        assert_eq!(reconnect_cursor_us(-1, 1_000_000), None);
    }

    /// 巻き戻してもカーソルが1を下回らないこと
    #[test]
    fn test_reconnect_cursor_never_goes_below_one() {
        assert_eq!(reconnect_cursor_us(10, 1_000_000), Some(1));
    }

    /// 追いつき倍率が「進んだ時間 ÷ 実時間」になること
    #[test]
    fn test_catch_up_rate_is_ratio_of_stream_time_to_real_time() {
        let rate = catch_up_rate(0, 10_000_000, Duration::from_secs(1)).unwrap();
        assert!((rate - 10.0).abs() < f64::EPSILON);

        assert_eq!(catch_up_rate(10, 10, Duration::from_secs(1)), None);
        assert_eq!(catch_up_rate(0, 10, Duration::ZERO), None);
    }

    /// 遅れが十分大きく、かつ追いついているときだけ、完了見込みを出すこと
    #[test]
    fn test_eta_is_only_known_while_catching_up() {
        assert_eq!(eta_secs(100.0, Some(11.0)), Some(10.0));
        assert_eq!(eta_secs(100.0, Some(1.0)), None);
        assert_eq!(eta_secs(100.0, None), None);
        assert_eq!(eta_secs(0.0, Some(10.0)), None);
        assert_eq!(eta_secs(0.1, Some(1.000001)), None);
        assert_eq!(eta_secs(59.9, Some(2.0)), None);
    }

    /// 遅れが「今の時刻 − 最後に処理したイベントの時刻」になること
    #[test]
    fn test_lag_is_distance_from_now_to_last_event() {
        let now = 1_700_000_000_000_000;

        assert_eq!(lag_secs(Some(now - 5_000_000), now), 5.0);
        assert_eq!(lag_secs(Some(now), now), 0.0);
        assert_eq!(lag_secs(None, now), 0.0);
    }

    /// 出力の間隔が来るまでは、集計を持ち越すこと
    #[test]
    fn test_metrics_keeps_counting_until_interval_passes() {
        let mut metrics = Metrics::new(Duration::from_secs(3600));
        let counters = SkipCounters::default();

        metrics.record(1_700_000_000_000_000);
        metrics.record(1_700_000_000_000_500);
        metrics.maybe_report(0, 2048, "", &counters);

        assert_eq!(metrics.processed, 2);
        assert_eq!(metrics.first_time_us, Some(1_700_000_000_000_000));
        assert_eq!(metrics.last_time_us, Some(1_700_000_000_000_500));
    }

    /// 出力したら集計をリセットすること
    #[test]
    fn test_metrics_resets_counting_after_report() {
        let mut metrics = Metrics::new(Duration::ZERO);
        let counters = SkipCounters::default();

        metrics.record(1_700_000_000_000_000);
        metrics.maybe_report(0, 2048, "", &counters);

        assert_eq!(metrics.processed, 0);
        assert_eq!(metrics.first_time_us, None);
        assert_eq!(metrics.last_time_us, None);
    }

    /// 読み飛ばし件数は、前回の出力からの差分で数えること
    #[test]
    fn test_metrics_reports_skips_since_last_report() {
        let mut metrics = Metrics::new(Duration::ZERO);
        let counters = SkipCounters::default();

        counters.add(&SkipStats {
            non_commit: 3,
            ..SkipStats::default()
        });
        metrics.maybe_report(0, 2048, "", &counters);
        assert_eq!(metrics.reported_skips.non_commit, 3);

        counters.add(&SkipStats {
            non_commit: 2,
            ..SkipStats::default()
        });
        let before = metrics.reported_skips;
        metrics.maybe_report(0, 2048, "", &counters);

        assert_eq!(counters.snapshot().since(&before).non_commit, 2);
        assert_eq!(metrics.reported_skips.non_commit, 5);
    }

    struct RecordingApp {
        gate: Option<Arc<tokio::sync::Semaphore>>,
        received: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl App for RecordingApp {
        fn name(&self) -> &'static str {
            "recording"
        }

        async fn migrate(&self) -> anyhow::Result<()> {
            Ok(())
        }

        fn sieve(&self, _post: &PostEvent) -> bool {
            true
        }

        async fn process(&self, post: &PostEvent) {
            if let Some(gate) = &self.gate {
                gate.acquire().await.unwrap().forget();
            }
            self.received.lock().unwrap().push(post.record.text.clone());
        }
    }

    type Received = Arc<std::sync::Mutex<Vec<String>>>;

    fn recording_app(gate: Option<Arc<tokio::sync::Semaphore>>) -> (Vec<Arc<dyn App>>, Received) {
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = RecordingApp {
            gate,
            received: received.clone(),
        };
        (vec![Arc::new(app)], received)
    }

    /// 処理した分だけカーソルが進み、DB に保存されること
    #[tokio::test]
    async fn test_start_consumer_advances_cursor_after_processing() {
        let server = LocalJetstream::start(vec![
            Script::Text(post_json("first", 1_700_000_000_000_000)),
            Script::Text(post_json("second", 1_700_000_000_000_500)),
            Script::Sleep(Duration::from_secs(5)),
        ])
        .await;
        let pool = cursor_pool(None).await;

        let (apps, received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));

        let mut stored = None;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stored = stored_cursor(&pool).await;
            if stored == Some(1_700_000_000_000_500) {
                break;
            }
        }
        consumer.abort();

        assert_eq!(stored, Some(1_700_000_000_000_500));
        assert_eq!(*received.lock().unwrap(), vec!["first", "second"]);
    }

    /// 処理が終わるまで、その投稿より先にカーソルを進めないこと（途中で落ちても取りこぼさない）
    #[tokio::test]
    async fn test_start_consumer_holds_cursor_until_processing_finishes() {
        let server = LocalJetstream::start(vec![
            Script::Text(post_json("first", 1_700_000_000_000_000)),
            Script::Text(post_json("second", 1_700_000_000_000_500)),
            Script::Sleep(Duration::from_secs(5)),
        ])
        .await;
        let pool = cursor_pool(Some(1_000_000)).await;

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (apps, _received) = recording_app(Some(gate.clone()));
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));

        tokio::time::sleep(Duration::from_millis(200)).await;
        let held = stored_cursor(&pool).await.unwrap();
        assert!(held < 1_700_000_000_000_000, "{held}");

        gate.add_permits(2);
        let mut stored = None;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stored = stored_cursor(&pool).await;
            if stored == Some(1_700_000_000_000_500) {
                break;
            }
        }
        consumer.abort();

        assert_eq!(stored, Some(1_700_000_000_000_500));
    }

    /// 接続に失敗しても、保存済みのカーソルを壊さないこと
    #[tokio::test]
    async fn test_start_consumer_keeps_cursor_when_connection_fails() {
        let pool = cursor_pool(Some(1_700_000_000_000_000)).await;
        let config = test_config("ws://127.0.0.1:1/subscribe".to_string());

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(pool.clone(), config, apps, None));
        tokio::time::sleep(Duration::from_millis(200)).await;
        consumer.abort();

        assert_eq!(stored_cursor(&pool).await, Some(1_700_000_000_000_000));
    }

    /// DB に保存されたカーソルから遡って接続すること
    #[tokio::test]
    async fn test_start_consumer_reconnects_from_stored_cursor() {
        let server = LocalJetstream::start(vec![Script::Sleep(Duration::from_secs(5))]).await;
        let pool = cursor_pool(Some(1_700_000_000_000_000)).await;

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        consumer.abort();

        let requested = server.requested_uri().expect("接続要求が記録されていない");
        assert!(requested.contains("cursor=1699999999000000"), "{requested}");
    }

    /// 接続が切れても、最後に振り分けた投稿の続きから繋ぎ直し、すべての投稿を受け取ること
    #[tokio::test]
    async fn test_start_consumer_resumes_from_last_event_after_connection_drop() {
        let server = LocalJetstream::start_sessions(vec![
            vec![
                Script::Text(post_json("first", 1_700_000_000_000_000)),
                Script::Text(post_json("second", 1_700_000_000_000_500)),
                Script::Drop,
            ],
            vec![
                Script::Text(post_json("third", 1_700_000_000_001_000)),
                Script::Text(post_json("fourth", 1_700_000_000_001_500)),
                Script::Sleep(Duration::from_secs(5)),
            ],
        ])
        .await;
        let pool = cursor_pool(None).await;

        let (apps, received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));

        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if received.lock().unwrap().len() >= 4 {
                break;
            }
        }
        consumer.abort();

        assert_eq!(
            *received.lock().unwrap(),
            vec!["first", "second", "third", "fourth"]
        );
        let requested = server.requested_uris();
        assert_eq!(requested.len(), 2, "{requested:?}");
        assert!(!requested[0].contains("cursor="), "{}", requested[0]);
        assert!(
            requested[1].contains("cursor=1699999999000500"),
            "{}",
            requested[1]
        );
    }

    /// 処理中の投稿が残ったまま接続が切れても、処理済みの位置ではなく振り分け済みの位置から繋ぎ直すこと（同じ投稿を二重に待ち行列へ入れない）
    #[tokio::test]
    async fn test_start_consumer_reconnects_from_dispatched_position_while_processing() {
        let server = LocalJetstream::start_sessions(vec![
            vec![
                Script::Text(post_json("first", 1_700_000_000_000_000)),
                Script::Text(post_json("second", 1_700_000_000_000_500)),
                Script::Drop,
            ],
            vec![Script::Sleep(Duration::from_secs(5))],
        ])
        .await;
        let pool = cursor_pool(None).await;

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (apps, received) = recording_app(Some(gate.clone()));
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));

        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if server.requested_uris().len() >= 2 {
                break;
            }
        }
        let still_processing = received.lock().unwrap().is_empty();
        gate.add_permits(2);
        consumer.abort();

        assert!(still_processing);
        let requested = server.requested_uris();
        assert_eq!(requested.len(), 2, "{requested:?}");
        assert!(
            requested[1].contains("cursor=1699999999000500"),
            "{}",
            requested[1]
        );
    }

    /// 保存済みのカーソルが古くても、最新に飛ばずにそこから遡って接続すること
    #[tokio::test]
    async fn test_start_consumer_keeps_old_cursor_instead_of_jumping_to_live() {
        let an_hour_ago_us = chrono::Utc::now().timestamp_micros() - 3_600_000_000;
        let server = LocalJetstream::start(vec![Script::Sleep(Duration::from_secs(5))]).await;
        let pool = cursor_pool(Some(an_hour_ago_us)).await;

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        consumer.abort();

        let requested = server.requested_uri().expect("接続要求が記録されていない");
        let expected = format!("cursor={}", an_hour_ago_us - 1_000_000);
        assert!(requested.contains(&expected), "{requested}");
    }

    /// たくさん受け取れた直後に切られることが続いても、短い間隔で繋ぎ直し続けないこと
    #[tokio::test]
    async fn test_start_consumer_slows_down_when_cut_right_after_many_posts() {
        let mut script: Vec<Script> = (0..150)
            .map(|i| Script::Text(post_json("post", 1_700_000_000_000_000 + i)))
            .collect();
        script.push(Script::Drop);
        let server = LocalJetstream::start(script).await;
        let pool = cursor_pool(None).await;

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(pool, test_config(server.url()), apps, None));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        consumer.abort();

        let connections = server.requested_uris().len();
        assert!((3..=9).contains(&connections), "{connections}");
    }

    /// 断られたら、1回で最長の待ち時間に入り、続けて繋ぎに行かないこと
    #[tokio::test]
    async fn test_start_consumer_waits_longest_after_refusal() {
        let server = RefusingServer::start(429).await;
        let pool = cursor_pool(None).await;

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(
            pool.clone(),
            test_config(server.url()),
            apps,
            None,
        ));
        tokio::time::sleep(Duration::from_millis(600)).await;
        consumer.abort();

        assert_eq!(server.refused(), 1);
        assert_eq!(load_wait(&pool).await, Some(Duration::from_secs(1)));
    }

    /// 起動し直しても、保存した待ち時間が過ぎるまで繋ぎに行かないこと
    #[tokio::test]
    async fn test_start_consumer_waits_stored_time_before_first_connection() {
        let server = LocalJetstream::start(vec![Script::Sleep(Duration::from_secs(5))]).await;
        let pool = cursor_pool(None).await;
        save_wait(&pool, Duration::from_millis(500)).await;

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(pool, test_config(server.url()), apps, None));
        tokio::time::sleep(Duration::from_millis(250)).await;
        let before = server.requested_uris().len();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = server.requested_uris().len();
        consumer.abort();

        assert_eq!((before, after), (0, 1));
    }

    /// 繋いだ直後に落ちて起動し直すことを繰り返すと、待ち時間が延びていくこと
    #[tokio::test]
    async fn test_start_consumer_wait_grows_across_restarts() {
        let server = LocalJetstream::start(vec![Script::Sleep(Duration::from_secs(5))]).await;
        let pool = cursor_pool(None).await;

        let mut waits = Vec::new();
        for _ in 0..3 {
            let (apps, _received) = recording_app(None);
            let consumer = tokio::spawn(start_consumer(
                pool.clone(),
                test_config(server.url()),
                apps,
                None,
            ));
            tokio::time::sleep(Duration::from_millis(150)).await;
            consumer.abort();
            waits.push(load_wait(&pool).await.unwrap().as_millis());
        }

        assert_eq!(waits, vec![10, 20, 40]);
    }

    /// 安定して受け取れているあいだに、保存した待ち時間が減っていくこと
    #[tokio::test]
    async fn test_start_consumer_reduces_stored_wait_while_stable() {
        let mut script = Vec::new();
        for i in 0..100 {
            script.push(Script::Text(post_json("post", 1_700_000_000_000_000 + i)));
            script.push(Script::Sleep(Duration::from_millis(20)));
        }
        let server = LocalJetstream::start(script).await;
        let pool = cursor_pool(None).await;
        save_wait(&pool, Duration::from_millis(80)).await;
        let config = ConsumerConfig {
            backoff_stable_step: Duration::from_millis(50),
            ..test_config(server.url())
        };

        let (apps, _received) = recording_app(None);
        let consumer = tokio::spawn(start_consumer(pool.clone(), config, apps, None));
        tokio::time::sleep(Duration::from_millis(800)).await;
        consumer.abort();

        assert_eq!(load_wait(&pool).await, Some(Duration::from_millis(10)));
    }

    #[derive(Default)]
    struct RecordingNotifier(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Notifier for RecordingNotifier {
        async fn notify(&self, text: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    async fn notices_from(
        endpoint: String,
        gate: Option<Arc<tokio::sync::Semaphore>>,
        open_gate_after: Duration,
    ) -> Vec<String> {
        let notifier = Arc::new(RecordingNotifier::default());
        let config = ConsumerConfig {
            watch_interval: Duration::from_millis(20),
            stall_after: Duration::from_millis(200),
            ..test_config(endpoint)
        };
        let (apps, _received) = recording_app(gate.clone());
        let consumer = tokio::spawn(start_consumer(
            cursor_pool(None).await,
            config,
            apps,
            Some(notifier.clone()),
        ));
        tokio::time::sleep(open_gate_after).await;
        if let Some(gate) = gate {
            gate.add_permits(100);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        consumer.abort();
        let notices = notifier.0.lock().unwrap().clone();
        notices
    }

    /// 接続を断られて進まないときに、その状況と影響する feed を知らせること
    #[tokio::test]
    async fn test_start_consumer_notifies_when_refused_and_stalled() {
        let server = RefusingServer::start(429).await;

        let notices = notices_from(server.url(), None, Duration::from_millis(400)).await;

        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("接続を断られた（429）"), "{notices:?}");
        assert!(notices[0].contains("影響：recording"), "{notices:?}");
    }

    /// 投稿は届いているのに本処理が詰まったときも知らせ、直ったら再開を知らせること
    #[tokio::test]
    async fn test_start_consumer_notifies_stuck_processing_and_recovery() {
        let server = LocalJetstream::start(vec![
            Script::Text(post_json("stuck", 1_700_000_000_000_000)),
            Script::Sleep(Duration::from_secs(5)),
        ])
        .await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let notices = notices_from(server.url(), Some(gate), Duration::from_millis(280)).await;

        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[0].contains("投稿は届いているが、処理が進んでいない"),
            "{notices:?}"
        );
        assert!(notices[1].contains("再開しました"), "{notices:?}");
    }
}
