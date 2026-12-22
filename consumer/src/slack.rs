use jetstream::Notifier;
use std::time::Duration;

pub struct Slack {
    http: reqwest::Client,
    webhook_url: String,
}

impl Slack {
    pub fn new(webhook_url: String) -> anyhow::Result<Self> {
        Ok(Slack {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()?,
            webhook_url,
        })
    }
}

#[async_trait::async_trait]
impl Notifier for Slack {
    async fn notify(&self, text: &str) -> anyhow::Result<()> {
        self.http
            .post(&self.webhook_url)
            .json(&serde_json::json!({ "text": text }))
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|e| e.without_url())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn slack_answering(status: u16) -> (Slack, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/secret-path", listener.local_addr().unwrap());
        let request = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            while !received.ends_with(b"}") {
                let mut buffer = [0; 1024];
                let length = stream.read(&mut buffer).await.unwrap();
                if length == 0 {
                    break;
                }
                received.extend_from_slice(&buffer[..length]);
            }
            let response = format!("HTTP/1.1 {status} Test\r\ncontent-length: 0\r\n\r\n");
            stream.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(received).unwrap()
        });
        (Slack::new(url).unwrap(), request)
    }

    /// 文面を text に入れて、専用 URL に送ること
    #[tokio::test]
    async fn test_posts_text_to_webhook() {
        let (slack, request) = slack_answering(200).await;

        slack.notify("止まっています\n2行目").await.unwrap();

        let request = request.await.unwrap();
        assert!(request.starts_with("POST /secret-path "), "{request}");
        assert!(
            request.ends_with(r#"{"text":"止まっています\n2行目"}"#),
            "{request}"
        );
    }

    /// 送れなかったときは失敗とし、専用 URL をエラーの文に出さないこと
    #[tokio::test]
    async fn test_failure_does_not_reveal_webhook_url() {
        let (slack, _request) = slack_answering(404).await;
        let refused = slack.notify("test").await.unwrap_err();
        let unreachable = Slack::new("http://127.0.0.1:1/secret-path".to_string())
            .unwrap()
            .notify("test")
            .await
            .unwrap_err();

        for error in [refused, unreachable] {
            let shown = format!("{error} {error:#} {error:?}");
            assert!(!shown.contains("secret-path"), "{shown}");
        }
    }
}
