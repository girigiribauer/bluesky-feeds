use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use jetstream::{App, PostDelete, PostEvent};
use sqlx::SqlitePool;

use crate::pipeline::{self, Models};
use crate::reason::Reason;
use crate::stats::{failure_kind, memory_and_reset_peak, Outcome, Stats};
use crate::{candidate_images, CandidateImage};

const WORKERS: usize = 4;
const SUMMARY_INTERVAL: Duration = Duration::from_secs(3600);

type Job = (
    Vec<Vec<u8>>,
    tokio::sync::oneshot::Sender<Result<(), Reason>>,
);

pub struct SilentViews {
    pool: SqlitePool,
    jobs: mpsc::Sender<Job>,
    http: reqwest::Client,
    cdn_base: Option<String>,
    stored: Mutex<HashSet<String>>,
    blacklist: Mutex<HashSet<String>>,
    stats: Mutex<Stats>,
    busy_nanos: Arc<AtomicU64>,
}

impl SilentViews {
    pub fn new(
        pool: SqlitePool,
        models_dir: &Path,
        cdn_base: Option<String>,
    ) -> anyhow::Result<Self> {
        let busy_nanos = Arc::new(AtomicU64::new(0));
        Ok(Self {
            pool,
            jobs: start_judge_thread(models_dir.to_path_buf(), busy_nanos.clone())?,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()?,
            cdn_base,
            stored: Mutex::new(HashSet::new()),
            blacklist: Mutex::new(HashSet::new()),
            stats: Mutex::new(Stats::new(SUMMARY_INTERVAL, Instant::now())),
            busy_nanos,
        })
    }

    fn url(&self, url: &str) -> String {
        match &self.cdn_base {
            Some(base) => url.replacen(crate::CDN_BASE, base, 1),
            None => url.to_string(),
        }
    }

    async fn judge(&self, images: &[CandidateImage]) -> anyhow::Result<Result<(), Reason>> {
        let thumbnails = self
            .fetch_all(images.iter().map(|i| self.url(&i.small_url)))
            .await?;
        let thumbs =
            tokio::task::spawn_blocking(move || pipeline::judge_thumbnails(&thumbnails)).await?;
        if thumbs.is_err() {
            return Ok(thumbs);
        }
        let larges = self
            .fetch_all(images.iter().map(|i| self.url(&i.large_url)))
            .await?;
        let (reply, result) = tokio::sync::oneshot::channel();
        self.jobs
            .send((larges, reply))
            .map_err(|_| anyhow::anyhow!("judge thread has stopped"))?;
        Ok(result.await?)
    }

    fn summarize(&self, outcome: Outcome) {
        let busy = Duration::from_nanos(self.busy_nanos.load(Ordering::Relaxed));
        let mut stats = self.stats.lock().unwrap();
        stats.record(outcome);
        if let Some(line) = stats.report(Instant::now(), busy) {
            tracing::info!("{line} {}", memory_and_reset_peak());
        }
    }

    async fn fetch_all(&self, urls: impl Iterator<Item = String>) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        for url in urls {
            let bytes = self
                .http
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            out.push(bytes.to_vec());
        }
        Ok(out)
    }
}

fn start_judge_thread(
    models_dir: PathBuf,
    busy_nanos: Arc<AtomicU64>,
) -> anyhow::Result<mpsc::Sender<Job>> {
    let (jobs, inbox) = mpsc::channel::<Job>();
    let (ready, loaded) = mpsc::channel();
    std::thread::Builder::new()
        .name("silentviews-judge".into())
        .spawn(move || {
            let models = match Models::load(&models_dir) {
                Ok(models) => {
                    let _ = ready.send(Ok(()));
                    models
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            for (larges, reply) in inbox {
                let started = Instant::now();
                let result = pipeline::judge_images(&models, &larges);
                busy_nanos.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let _ = reply.send(result);
            }
        })?;
    loaded.recv()??;
    Ok(jobs)
}

pub async fn stored_uris(pool: &SqlitePool) -> anyhow::Result<HashSet<String>> {
    let uris: Vec<String> = sqlx::query_scalar("SELECT uri FROM silentviews_posts")
        .fetch_all(pool)
        .await?;
    Ok(uris.into_iter().collect())
}

pub async fn forget(pool: &SqlitePool, uri: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM silentviews_posts WHERE uri = ?")
        .bind(uri)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn store(pool: &SqlitePool, post: &PostEvent) -> anyhow::Result<()> {
    sqlx::query("INSERT OR REPLACE INTO silentviews_posts (uri, cid, indexed_at) VALUES (?, ?, ?)")
        .bind(post.uri())
        .bind(&post.cid)
        .bind(post.indexed_at_us())
        .execute(pool)
        .await?;
    Ok(())
}

#[async_trait::async_trait]
impl App for SilentViews {
    fn name(&self) -> &'static str {
        "silentviews"
    }

    fn label(&self) -> &'static str {
        "Silent Views"
    }

    async fn migrate(&self) -> anyhow::Result<()> {
        crate::migrate(&self.pool).await?;
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_micros() as i64;
        let blacklist =
            crate::blacklist::sync_manual(&self.pool, crate::blacklist::MANUAL, now_us).await?;
        tracing::info!("blacklist: {} users", blacklist.len());
        *self.blacklist.lock().unwrap() = blacklist;
        let uris = stored_uris(&self.pool).await?;
        *self.stored.lock().unwrap() = uris;
        Ok(())
    }

    fn workers(&self) -> usize {
        WORKERS
    }

    fn sieve(&self, post: &PostEvent) -> bool {
        !self.blacklist.lock().unwrap().contains(&post.did) && candidate_images(post).is_some()
    }

    async fn process(&self, post: &PostEvent) {
        let Some(images) = candidate_images(post) else {
            return;
        };
        let started = Instant::now();
        let judged = self.judge(&images).await;
        self.summarize(match &judged {
            Ok(Ok(())) => Outcome::Pass,
            Ok(Err(reason)) => Outcome::Reject(*reason),
            Err(e) => Outcome::Failed(failure_kind(e)),
        });
        match judged {
            Ok(Ok(())) => match store(&self.pool, post).await {
                Ok(()) => {
                    self.stored.lock().unwrap().insert(post.uri());
                    tracing::info!(
                        "PASS: images={}, t={:.0}ms, uri={}",
                        images.len(),
                        started.elapsed().as_secs_f64() * 1000.0,
                        post.uri()
                    )
                }
                Err(e) => tracing::error!("Failed to store silentviews post: {e}"),
            },
            Ok(Err(reason)) => tracing::debug!(
                "reject {reason:?}: t={:.0}ms, uri={}",
                started.elapsed().as_secs_f64() * 1000.0,
                post.uri()
            ),
            Err(e) => tracing::warn!("Could not judge {}: {e}", post.uri()),
        }
    }

    fn sieve_delete(&self, delete: &PostDelete) -> bool {
        self.stored.lock().unwrap().contains(&delete.uri())
    }

    async fn process_delete(&self, delete: &PostDelete) {
        let uri = delete.uri();
        match forget(&self.pool, &uri).await {
            Ok(()) => {
                self.stored.lock().unwrap().remove(&uri);
                tracing::info!("DELETE: uri={uri}");
            }
            Err(e) => tracing::error!("Failed to delete silentviews post: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn post() -> PostEvent {
        let json = json!({
            "did": "did:plc:z72i7hdynmk6r22z27h6tvur",
            "time_us": 1_700_000_000_000_000i64,
            "kind": "commit",
            "commit": {
                "operation": "create", "rev": "3l3temxelsm2a", "rkey": "3l3temxelsm2a",
                "collection": "app.bsky.feed.post",
                "cid": "bafyreibvjvcv745gig4mvqs4hctx4zfkono4rjejm2ta6gtyzkqxfjeily",
                "record": { "$type": "app.bsky.feed.post", "text": "", "createdAt": "2023-11-14T22:13:19.000Z" },
            },
        })
        .to_string();
        match jetstream::event::parse_event(&json, &mut Default::default()) {
            Ok(Some(jetstream::Event::Post(p))) => *p,
            _ => panic!("投稿として読めなかった"),
        }
    }

    /// 同じ投稿が編集されて版（cid）が変わったら、新しい版で上書きし、1件のままにすること
    #[tokio::test]
    async fn test_store_replaces_edited_post() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::migrate(&pool).await.unwrap();
        let first = post();
        let mut edited = post();
        edited.cid = "bafyreiedited".to_string();

        store(&pool, &first).await.unwrap();
        store(&pool, &edited).await.unwrap();

        let rows: Vec<(String,)> = sqlx::query_as("SELECT cid FROM silentviews_posts")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows, vec![("bafyreiedited".to_string(),)]);
    }

    /// 通った投稿は、住所・版・並び順の時刻を表に入れ、同じ投稿を2回入れても1件のままにすること
    #[tokio::test]
    async fn test_store_inserts_post_once() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::migrate(&pool).await.unwrap();
        let p = post();

        store(&pool, &p).await.unwrap();
        store(&pool, &p).await.unwrap();

        let rows: Vec<(String, String, i64)> =
            sqlx::query_as("SELECT uri, cid, indexed_at FROM silentviews_posts")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows, vec![(p.uri(), p.cid.clone(), 1_699_999_999_000_000)]);
    }

    /// モデルが読み込めないときは、Silent Views 自体を作れないこと（判定せずに動き出さないため）
    #[tokio::test]
    async fn test_silentviews_cannot_start_without_models() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();

        assert!(SilentViews::new(pool, Path::new("/nonexistent"), None).is_err());
    }

    /// 画像のダウンロード待ちを重ねるため、投稿を4件まで同時に処理すること
    #[tokio::test]
    async fn test_processes_up_to_four_posts_at_once() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let app = SilentViews::new(pool, crate::cv::testing::models(), None).unwrap();

        assert_eq!(app.workers(), 4);
    }

    fn image_post(did: &str) -> PostEvent {
        let json = json!({
            "did": did,
            "time_us": 1_700_000_000_000_000i64,
            "kind": "commit",
            "commit": {
                "operation": "create", "rev": "3l3temxelsm2a", "rkey": "3l3temxelsm2a",
                "collection": "app.bsky.feed.post",
                "cid": "bafyreibvjvcv745gig4mvqs4hctx4zfkono4rjejm2ta6gtyzkqxfjeily",
                "record": {
                    "$type": "app.bsky.feed.post", "text": "", "createdAt": "2023-11-14T22:13:19.000Z",
                    "embed": { "$type": "app.bsky.embed.images", "images": [{
                        "alt": "",
                        "image": { "$type": "blob", "ref": { "$link": "bafkreib7o2gowpvz2qh6ytvgdpkvcbfzowvvrqvgl3cztrmjvhmtxyfwfa" }, "mimeType": "image/jpeg", "size": 1000 },
                    }] },
                },
            },
        })
        .to_string();
        match jetstream::event::parse_event(&json, &mut Default::default()) {
            Ok(Some(jetstream::Event::Post(p))) => *p,
            _ => panic!("投稿として読めなかった"),
        }
    }

    /// 起動時に手で入れる一覧を読み込み、その人の投稿は画像を取りに行く前のふるいで落とし、ほかの人の同じ形の投稿は通すこと
    #[tokio::test]
    async fn test_blacklisted_user_is_dropped_at_sieve() {
        let pool = single_pool().await;
        let app = SilentViews::new(pool, crate::cv::testing::models(), None).unwrap();
        app.migrate().await.unwrap();

        assert!(!app.sieve(&image_post(crate::blacklist::MANUAL[0])));
        assert!(app.sieve(&image_post("did:plc:z72i7hdynmk6r22z27h6tvur")));
    }

    fn delete_of(uri: &str) -> PostDelete {
        let rest = uri.strip_prefix("at://").unwrap();
        let mut parts = rest.splitn(3, '/');
        PostDelete {
            did: parts.next().unwrap().to_string(),
            time_us: 1_700_000_000_000_001,
            collection: parts.next().unwrap().to_string(),
            rkey: parts.next().unwrap().to_string(),
        }
    }

    async fn single_pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::migrate(&pool).await.unwrap();
        pool
    }

    /// 削除された投稿は、その投稿の行だけを表から消すこと
    #[tokio::test]
    async fn test_forget_removes_only_that_post() {
        let pool = single_pool().await;
        let kept = post();
        let mut gone = post();
        gone.rkey = "3l3temxelsm2b".to_string();
        store(&pool, &kept).await.unwrap();
        store(&pool, &gone).await.unwrap();

        forget(&pool, &gone.uri()).await.unwrap();

        assert_eq!(
            stored_uris(&pool).await.unwrap(),
            HashSet::from([kept.uri()])
        );
    }

    /// 起動し直しても載せた投稿を覚えていて、その投稿の削除だけを受け取り、消したあとはもう受け取らないこと（削除の知らせ全部を、重い判定と同じ列に並べないため）
    #[tokio::test]
    async fn test_delete_is_taken_only_for_stored_posts() {
        let pool = single_pool().await;
        let p = post();
        store(&pool, &p).await.unwrap();
        let models = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/models"));
        let app = SilentViews::new(pool.clone(), models, None).unwrap();
        app.migrate().await.unwrap();
        let stored = delete_of(&p.uri());
        let other = delete_of("at://did:plc:other/app.bsky.feed.post/3l3temxelsm2c");

        let before = (app.sieve_delete(&stored), app.sieve_delete(&other));
        app.process_delete(&stored).await;

        assert_eq!(before, (true, false));
        assert!(!app.sieve_delete(&stored));
        assert!(stored_uris(&pool).await.unwrap().is_empty());
    }
}
