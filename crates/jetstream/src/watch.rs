use crate::dispatch::Progress;
use crate::ws::SessionEnd;
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[async_trait::async_trait]
pub trait Notifier: Send + Sync + 'static {
    async fn notify(&self, text: &str) -> anyhow::Result<()>;
}

#[derive(Clone)]
pub(crate) struct ConnectionStatus(Arc<Mutex<String>>);

impl ConnectionStatus {
    pub(crate) fn new() -> Self {
        ConnectionStatus(Arc::new(Mutex::new(
            "起動してから、まだ投稿が届いていない".to_string(),
        )))
    }

    pub(crate) fn receiving(&self) {
        self.set("投稿は届いているが、処理が進んでいない".to_string());
    }

    pub(crate) fn disconnected(&self, end: Option<&SessionEnd>) {
        self.set(match end {
            Some(SessionEnd::ConnectFailed(_)) => "つなぎに行ったが、失敗した".to_string(),
            Some(SessionEnd::ConnectTimeout { .. }) => "つなぎ直しの返事がない".to_string(),
            Some(SessionEnd::Refused { status }) => format!("接続を断られた（{status}）"),
            Some(SessionEnd::ServerClosed { .. }) => "相手に接続を切られた".to_string(),
            Some(SessionEnd::StreamEnded | SessionEnd::WebSocketError(_)) => {
                "通信が途切れた".to_string()
            }
            Some(SessionEnd::IdleTimeout { .. }) => {
                "つながったが、投稿が届かなくなった".to_string()
            }
            Some(SessionEnd::ConsumerGone) | None => "受け取りの処理が異常終了した".to_string(),
        });
    }

    fn set(&self, text: String) {
        *self.0.lock().unwrap() = text;
    }

    fn text(&self) -> String {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchState {
    cursor_us: i64,
    progressed_at_ms: i64,
    notified_at_ms: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
enum Notice {
    Stalled(Duration),
    Recovered(Duration),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WatchRule {
    pub(crate) stall_after: Duration,
    pub(crate) remind_every: Duration,
}

impl WatchRule {
    fn judge(
        &self,
        state: WatchState,
        cursor_us: i64,
        now_ms: i64,
    ) -> (WatchState, Option<Notice>) {
        let stalled = millis_between(state.progressed_at_ms, now_ms);

        if cursor_us != state.cursor_us {
            let next = WatchState {
                cursor_us,
                progressed_at_ms: now_ms,
                notified_at_ms: None,
            };
            let notice = state.notified_at_ms.map(|_| Notice::Recovered(stalled));
            return (next, notice);
        }

        let due = match state.notified_at_ms {
            None => stalled >= self.stall_after,
            Some(at) => millis_between(at, now_ms) >= self.remind_every,
        };
        if !due {
            return (state, None);
        }
        let next = WatchState {
            notified_at_ms: Some(now_ms),
            ..state
        };
        (next, Some(Notice::Stalled(stalled)))
    }
}

pub(crate) struct Watch {
    pub(crate) pool: SqlitePool,
    pub(crate) progress: Arc<Progress>,
    pub(crate) status: ConnectionStatus,
    pub(crate) notifier: Arc<dyn Notifier>,
    pub(crate) rule: WatchRule,
    pub(crate) interval: Duration,
    pub(crate) feeds: String,
}

impl Watch {
    pub(crate) async fn run(self) {
        let mut state = self.start().await;
        loop {
            tokio::time::sleep(self.interval).await;
            state = self.check(state).await;
        }
    }

    async fn start(&self) -> WatchState {
        if let Some(state) = load_state(&self.pool).await {
            return state;
        }
        let state = WatchState {
            cursor_us: self.progress.safe_cursor_us(),
            progressed_at_ms: now_ms(),
            notified_at_ms: None,
        };
        save_state(&self.pool, state).await;
        state
    }

    async fn check(&self, state: WatchState) -> WatchState {
        let cursor_us = self.progress.safe_cursor_us();
        let (next, notice) = self.rule.judge(state, cursor_us, now_ms());
        if let Some(notice) = notice {
            let text = message(&notice, cursor_us, &self.status.text(), &self.feeds);
            if let Err(e) = self.notifier.notify(&text).await {
                tracing::warn!("Failed to send stall notification, will retry: {}", e);
                return state;
            }
            tracing::info!("Sent stall notification: {:?}", notice);
        }
        if next != state {
            save_state(&self.pool, next).await;
        }
        next
    }
}

fn message(notice: &Notice, cursor_us: i64, status: &str, feeds: &str) -> String {
    match notice {
        Notice::Stalled(stalled) => format!(
            "🔴 feeds の受け取りが止まっています（{}、進んでいません）\n最後に処理した投稿：{}\n直前の状況：{}\n影響：{}",
            duration_text(*stalled),
            time_text(cursor_us),
            status,
            feeds
        ),
        Notice::Recovered(stalled) => format!(
            "🟢 feeds の受け取りが再開しました（止まっていた時間：{}）",
            duration_text(*stalled)
        ),
    }
}

fn duration_text(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}分"),
        (0, _) => format!("{hours}時間{minutes}分"),
        _ => format!("{days}日{hours}時間"),
    }
}

fn time_text(time_us: i64) -> String {
    let japan = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
    match chrono::DateTime::from_timestamp_micros(time_us) {
        Some(time) if time_us > 0 => time
            .with_timezone(&japan)
            .format("%-m/%-d %H:%M")
            .to_string(),
        _ => "まだない".to_string(),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn millis_between(from_ms: i64, to_ms: i64) -> Duration {
    Duration::from_millis((to_ms - from_ms).max(0) as u64)
}

pub async fn migrate_watch(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS jetstream_watch (
            id               INTEGER PRIMARY KEY CHECK (id = 1),
            cursor_us        INTEGER NOT NULL,
            progressed_at_ms INTEGER NOT NULL,
            notified_at_ms   INTEGER
        );
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn load_state(pool: &SqlitePool) -> Option<WatchState> {
    let row: Result<Option<(i64, i64, Option<i64>)>, sqlx::Error> = sqlx::query_as(
        "SELECT cursor_us, progressed_at_ms, notified_at_ms FROM jetstream_watch WHERE id = 1",
    )
    .fetch_optional(pool)
    .await;
    match row {
        Ok(row) => row.map(|(cursor_us, progressed_at_ms, notified_at_ms)| WatchState {
            cursor_us,
            progressed_at_ms,
            notified_at_ms,
        }),
        Err(e) => {
            tracing::warn!("Failed to load stall watch state: {}", e);
            None
        }
    }
}

async fn save_state(pool: &SqlitePool, state: WatchState) {
    if let Err(e) = sqlx::query(
        "INSERT OR REPLACE INTO jetstream_watch (id, cursor_us, progressed_at_ms, notified_at_ms) VALUES (1, ?, ?, ?)",
    )
    .bind(state.cursor_us)
    .bind(state.progressed_at_ms)
    .bind(state.notified_at_ms)
    .execute(pool)
    .await
    {
        tracing::warn!("Failed to save stall watch state: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;
    const DAY: i64 = 24 * 60 * MINUTE;

    fn rule() -> WatchRule {
        WatchRule {
            stall_after: Duration::from_secs(30 * 60),
            remind_every: Duration::from_secs(24 * 3600),
        }
    }

    fn minutes(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    fn state() -> WatchState {
        WatchState {
            cursor_us: 100,
            progressed_at_ms: 0,
            notified_at_ms: None,
        }
    }

    /// 30分進まなかったときに初めて知らせること
    #[test]
    fn test_notifies_only_after_no_progress_for_thirty_minutes() {
        assert_eq!(rule().judge(state(), 100, 29 * MINUTE), (state(), None));

        let (_, notice) = rule().judge(state(), 100, 30 * MINUTE);
        assert_eq!(notice, Some(Notice::Stalled(minutes(30))));
    }

    /// 遅れていても、少しでも進んでいれば知らせないこと
    #[test]
    fn test_does_not_notify_while_progressing_slowly() {
        let mut state = state();
        for i in 1..100 {
            let (next, notice) = rule().judge(state, 100 + i, i * 29 * MINUTE);
            assert_eq!(notice, None);
            state = next;
        }
    }

    /// 止まったままなら、1日たつごとにもう一度知らせること
    #[test]
    fn test_reminds_once_a_day_while_stalled() {
        let mut state = state();
        let mut notified_at = Vec::new();
        for minute in 0..(3 * 24 * 60) {
            let (next, notice) = rule().judge(state, 100, minute * MINUTE);
            if notice.is_some() {
                notified_at.push(minute);
            }
            state = next;
        }

        assert_eq!(notified_at, vec![30, 30 + 1440, 30 + 2880]);
    }

    /// 知らせたあとに進み始めたら、止まっていた時間を添えて一度だけ知らせること
    #[test]
    fn test_notifies_recovery_once_after_stall_notice() {
        let (stalled, _) = rule().judge(state(), 100, 30 * MINUTE);

        let (recovered, notice) = rule().judge(stalled, 200, 130 * MINUTE);
        assert_eq!(notice, Some(Notice::Recovered(minutes(130))));

        let (_, notice) = rule().judge(recovered, 300, 131 * MINUTE);
        assert_eq!(notice, None);
    }

    /// 知らせる前に自力で直ったときは、何も知らせないこと
    #[test]
    fn test_stays_silent_when_recovered_before_notice() {
        let (next, notice) = rule().judge(state(), 200, 20 * MINUTE);

        assert_eq!(notice, None);
        assert_eq!(next.progressed_at_ms, 20 * MINUTE);
    }

    /// 止まったときの文面に、止まっている時間・最後の投稿・状況・影響する feed が入ること
    #[test]
    fn test_stalled_message() {
        let status = ConnectionStatus::new();
        status.disconnected(Some(&SessionEnd::ConnectTimeout { secs: 30 }));

        assert_eq!(
            message(
                &Notice::Stalled(minutes(31)),
                1_797_488_318_168_118,
                &status.text(),
                "Silent Views、Helloworld"
            ),
            "🔴 feeds の受け取りが止まっています（31分、進んでいません）\n最後に処理した投稿：12/17 15:18\n直前の状況：つなぎ直しの返事がない\n影響：Silent Views、Helloworld"
        );
    }

    /// 再開したときの文面に、止まっていた時間が入ること
    #[test]
    fn test_recovered_message() {
        assert_eq!(
            message(&Notice::Recovered(minutes(130)), 100, "", ""),
            "🟢 feeds の受け取りが再開しました（止まっていた時間：2時間10分）"
        );
    }

    /// 1日以上の時間は、日と時間で書くこと
    #[test]
    fn test_duration_text_uses_days_for_long_stall() {
        assert_eq!(
            duration_text(Duration::from_millis(DAY as u64 * 4)),
            "4日0時間"
        );
    }

    #[derive(Default)]
    struct RecordingNotifier {
        failures_left: Mutex<usize>,
        sent: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Notifier for RecordingNotifier {
        async fn notify(&self, text: &str) -> anyhow::Result<()> {
            let mut failures_left = self.failures_left.lock().unwrap();
            if *failures_left > 0 {
                *failures_left -= 1;
                anyhow::bail!("テスト用の送信失敗");
            }
            self.sent.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        migrate_watch(&pool).await.unwrap();
        pool
    }

    fn watch(pool: &SqlitePool, notifier: &Arc<RecordingNotifier>, stall_after: Duration) -> Watch {
        Watch {
            pool: pool.clone(),
            progress: Arc::new(Progress::new(100)),
            status: ConnectionStatus::new(),
            notifier: notifier.clone(),
            rule: WatchRule {
                stall_after,
                ..rule()
            },
            interval: Duration::from_millis(10),
            feeds: "test".to_string(),
        }
    }

    async fn run_for(watch: Watch, duration: Duration) {
        let _ = tokio::time::timeout(duration, watch.run()).await;
    }

    /// 送れなかった知らせは、送れるまでやり直し、送れたら繰り返さないこと
    #[tokio::test]
    async fn test_retries_until_notice_is_sent() {
        let pool = pool().await;
        let notifier = Arc::new(RecordingNotifier::default());
        *notifier.failures_left.lock().unwrap() = 3;

        let watch = watch(&pool, &notifier, Duration::from_millis(20));
        run_for(watch, Duration::from_millis(500)).await;

        assert_eq!(*notifier.failures_left.lock().unwrap(), 0);
        assert_eq!(notifier.sent.lock().unwrap().len(), 1);
    }

    /// 起動し直しを繰り返しても、止まっている時間を通算で数えること
    #[tokio::test]
    async fn test_counts_stalled_time_across_restarts() {
        let pool = pool().await;
        let notifier = Arc::new(RecordingNotifier::default());

        for _ in 0..8 {
            let watch = watch(&pool, &notifier, Duration::from_millis(350));
            let state = watch.start().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            watch.check(state).await;
        }

        assert_eq!(notifier.sent.lock().unwrap().len(), 1);
    }
}
