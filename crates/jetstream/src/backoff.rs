use sqlx::SqlitePool;
use std::time::Duration;

#[derive(Debug, Clone)]
pub(crate) struct Backoff {
    next: Duration,
    min: Duration,
    max: Duration,
    stable_step: Duration,
}

impl Backoff {
    pub(crate) fn new(min: Duration, max: Duration, stable_step: Duration) -> Self {
        Backoff {
            next: min,
            min,
            max,
            stable_step,
        }
    }

    pub(crate) fn wait_after(&self, stable: Duration) -> Duration {
        let mut wait = self.next;
        let mut remaining = stable;
        while wait > self.min && remaining >= self.stable_step {
            wait = (wait / 2).max(self.min);
            remaining -= self.stable_step;
        }
        wait
    }

    pub(crate) fn disconnected(&mut self, stable: Duration) -> Duration {
        let wait = self.wait_after(stable);
        self.start_from(wait)
    }

    pub(crate) fn refused(&mut self) -> Duration {
        self.start_from(self.max)
    }

    pub(crate) fn resume(&mut self, stored: Duration) -> Duration {
        self.start_from(stored.clamp(self.min, self.max))
    }

    fn start_from(&mut self, wait: Duration) -> Duration {
        self.next = (wait * 2).min(self.max);
        wait
    }
}

pub async fn migrate_backoff(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS jetstream_backoff (
            id      INTEGER PRIMARY KEY CHECK (id = 1),
            wait_ms INTEGER NOT NULL
        );
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn load_wait(pool: &SqlitePool) -> Option<Duration> {
    let stored: Result<Option<i64>, sqlx::Error> =
        sqlx::query_scalar("SELECT wait_ms FROM jetstream_backoff WHERE id = 1")
            .fetch_optional(pool)
            .await;
    match stored {
        Ok(wait_ms) => wait_ms.map(|ms| Duration::from_millis(ms.max(0) as u64)),
        Err(e) => {
            tracing::warn!("Failed to load Jetstream reconnect wait: {}", e);
            None
        }
    }
}

pub(crate) async fn save_wait(pool: &SqlitePool, wait: Duration) {
    if let Err(e) =
        sqlx::query("INSERT OR REPLACE INTO jetstream_backoff (id, wait_ms) VALUES (1, ?)")
            .bind(wait.as_millis() as i64)
            .execute(pool)
            .await
    {
        tracing::warn!("Failed to save Jetstream reconnect wait: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3600;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn backoff() -> Backoff {
        Backoff::new(secs(5), secs(300), secs(300))
    }

    /// 切れるたびに待ち時間が2倍になり、最長の5分で止まること
    #[test]
    fn test_wait_doubles_on_every_disconnect_up_to_max() {
        let mut backoff = backoff();

        let waits: Vec<u64> = (0..8)
            .map(|_| backoff.disconnected(Duration::ZERO).as_secs())
            .collect();

        assert_eq!(waits, vec![5, 10, 20, 40, 80, 160, 300, 300]);
    }

    /// 5分安定するごとに待ち時間が半分になり、最短の5秒で止まること
    #[test]
    fn test_wait_halves_for_every_stable_step_down_to_min() {
        let mut backoff = backoff();
        backoff.refused();

        assert_eq!(backoff.wait_after(secs(299)), secs(300));
        assert_eq!(backoff.wait_after(secs(300)), secs(150));
        assert_eq!(backoff.wait_after(secs(600)), secs(75));
        assert_eq!(backoff.wait_after(secs(24 * HOUR)), secs(5));
    }

    /// 安定と切断を繰り返すあいだは、待ち時間が一定のままになること
    #[test]
    fn test_wait_stays_level_while_stable_and_disconnect_alternate() {
        let mut backoff = backoff();
        for _ in 0..4 {
            backoff.disconnected(Duration::ZERO);
        }

        let waits: Vec<u64> = (0..5)
            .map(|_| backoff.disconnected(secs(300)).as_secs())
            .collect();

        assert_eq!(waits, vec![40; 5]);
    }

    /// 断られたら、それまでの待ち時間によらず最長で待つこと
    #[test]
    fn test_wait_is_max_when_refused() {
        assert_eq!(backoff().refused(), secs(300));
    }

    /// 保存した待ち時間から再開し、次に切れたらその2倍待つこと
    #[test]
    fn test_resume_continues_from_stored_wait() {
        let mut backoff = backoff();

        assert_eq!(backoff.resume(secs(40)), secs(40));
        assert_eq!(backoff.disconnected(Duration::ZERO), secs(80));
    }

    /// 安定と切断をどう混ぜても、1時間に20回を超えて繋ぎに行かないこと
    #[test]
    fn test_connections_per_hour_are_bounded_for_any_mix() {
        let durations = [0, 30, 300, 600];
        let mut worst = 0;
        for pattern in 0..durations.len().pow(5) {
            let mut backoff = backoff();
            let mut now = 0;
            let mut started = Vec::new();
            while now < 4 * HOUR {
                let position = started.len() as u32 % 5;
                let duration = durations[pattern / durations.len().pow(position) % durations.len()];
                started.push(now);
                now += duration + backoff.disconnected(secs(duration)).as_secs();
            }
            for from in &started {
                let count = started
                    .iter()
                    .filter(|at| (*from..from + HOUR).contains(at))
                    .count();
                worst = worst.max(count);
            }
        }
        assert!(worst <= 20, "{worst}");
    }

    /// 保存した待ち時間を読み出せること
    #[tokio::test]
    async fn test_saved_wait_can_be_loaded() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        migrate_backoff(&pool).await.unwrap();
        assert_eq!(load_wait(&pool).await, None);

        save_wait(&pool, secs(40)).await;
        save_wait(&pool, secs(80)).await;
        migrate_backoff(&pool).await.unwrap();

        assert_eq!(load_wait(&pool).await, Some(secs(80)));
    }
}
