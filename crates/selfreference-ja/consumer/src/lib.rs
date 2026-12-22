mod phrase;

use jetstream::{App, PostEvent};
use sqlx::SqlitePool;

pub use phrase::is_self_reference;

pub struct SelfReferenceJa {
    pool: SqlitePool,
}

impl SelfReferenceJa {
    pub fn new(pool: SqlitePool) -> Self {
        SelfReferenceJa { pool }
    }
}

#[async_trait::async_trait]
impl App for SelfReferenceJa {
    fn name(&self) -> &'static str {
        "selfreference-ja"
    }

    fn label(&self) -> &'static str {
        "自己言及おじさん"
    }

    async fn migrate(&self) -> anyhow::Result<()> {
        migrate(&self.pool).await?;
        Ok(())
    }

    fn sieve(&self, post: &PostEvent) -> bool {
        is_self_reference(&post.record.text)
    }

    async fn process(&self, post: &PostEvent) {
        let post_uri = post.uri();
        tracing::info!("Found selfreference-ja post: {}", post_uri);

        let result = sqlx::query(
            "INSERT OR IGNORE INTO selfreference_ja_posts (uri, cid, indexed_at) VALUES (?, ?, ?)",
        )
        .bind(&post_uri)
        .bind(&post.cid)
        .bind(post.indexed_at_us())
        .execute(&self.pool)
        .await;

        if let Err(e) = result {
            tracing::error!("Failed to insert post: {}", e);
        }
    }
}

pub async fn migrate(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS selfreference_ja_posts (
            uri TEXT PRIMARY KEY,
            cid TEXT NOT NULL,
            indexed_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_selfreference_ja_indexed_at
        ON selfreference_ja_posts(indexed_at DESC);
        "#,
    )
    .execute(pool)
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sqlx::Row;

    const DID: &str = "did:plc:z72i7hdynmk6r22z27h6tvur";
    const CID: &str = "bafyreibvjvcv745gig4mvqs4hctx4zfkono4rjejm2ta6gtyzkqxfjeily";
    const RKEY: &str = "3l3temxelsm2a";
    const TIME_US: i64 = 1_700_000_000_000_000;

    fn post_event(operation: &str, text: &str) -> PostEvent {
        let json = json!({
            "did": DID,
            "time_us": TIME_US,
            "kind": "commit",
            "commit": {
                "operation": operation,
                "rev": RKEY,
                "rkey": RKEY,
                "collection": "app.bsky.feed.post",
                "cid": CID,
                "record": {
                    "$type": "app.bsky.feed.post",
                    "text": text,
                    "createdAt": "2023-11-14T22:13:19.000Z",
                },
            },
        })
        .to_string();
        let mut skips = jetstream::SkipStats::default();
        match jetstream::event::parse_event(&json, &mut skips) {
            Ok(Some(jetstream::Event::Post(post))) => *post,
            other => panic!("投稿として読めなかった: {}", other.is_ok()),
        }
    }

    async fn migrated_app() -> SelfReferenceJa {
        let app = SelfReferenceJa::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
        app.migrate().await.unwrap();
        app
    }

    /// ふるいは、おじさんの前後で同じ言葉を繰り返す投稿だけを通すこと
    #[tokio::test]
    async fn test_sieve_passes_only_self_reference() {
        let app = migrated_app().await;

        assert!(app.sieve(&post_event("create", "靴下を畳めおじさん「靴下を畳め」")));
        assert!(!app.sieve(&post_event("create", "近所のおじさん 今日も元気だった")));
    }

    /// 本処理で、投稿が uri / cid / 投稿時刻 とともに保存されること
    #[tokio::test]
    async fn test_process_stores_post() {
        let app = migrated_app().await;

        app.process(&post_event("create", "靴下を畳めおじさん「靴下を畳め」"))
            .await;

        let row = sqlx::query("SELECT uri, cid, indexed_at FROM selfreference_ja_posts")
            .fetch_one(&app.pool)
            .await
            .unwrap();
        assert_eq!(
            row.get::<String, _>("uri"),
            format!("at://{DID}/app.bsky.feed.post/{RKEY}")
        );
        assert_eq!(row.get::<String, _>("cid"), CID);
        assert_eq!(row.get::<i64, _>("indexed_at"), 1_699_999_999_000_000);
    }

    /// 同じ投稿が作成・更新として2回届いても 1 行のままであること
    #[tokio::test]
    async fn test_process_keeps_single_row_for_updated_post() {
        let app = migrated_app().await;

        app.process(&post_event("create", "靴下を畳めおじさん「靴下を畳め」"))
            .await;
        app.process(&post_event("update", "靴下を畳めおじさん「靴下を畳め！」"))
            .await;

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM selfreference_ja_posts")
            .fetch_one(&app.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    /// 表の準備は、2回行っても失敗しないこと
    #[tokio::test]
    async fn test_migrate_is_idempotent() {
        let app = migrated_app().await;

        assert!(app.migrate().await.is_ok());
    }
}
