//! HTTP reads for launcher metadata and verified file transfers. Dropping a request future stops
//! waiting for a permit, retry timer or response body.

mod download;
pub use download::Artifact;

use reqwest::{Client, StatusCode, header::RETRY_AFTER};
use std::{
    collections::VecDeque,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::Instant,
};

pub const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CONCURRENT_REQUESTS: usize = 8;
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid API key header")]
    ApiKey,
    #[error("Download file error: {0}")]
    File(#[from] std::io::Error),
    #[error("Downloaded content does not match the expected size or SHA-1")]
    Integrity,
    #[error("Server returned an invalid byte range")]
    Range,
    #[error("HTTP {0}")]
    Status(StatusCode),
    #[error("Metadata exceeds the 16 MiB limit")]
    TooLarge,
    #[error("File exceeds the {0} byte download limit")]
    FileTooLarge(u64),
    #[error("Network request failed: {0}")]
    Transport(#[source] reqwest::Error),
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport(error.without_url())
    }
}

pub struct Network {
    client: Client,
    local: tokio::sync::OnceCell<Client>,
    slots: Semaphore,
    starts: Mutex<VecDeque<Instant>>,
}

impl Network {
    pub fn new() -> Result<Self, Error> {
        Ok(Self::with_client(Self::build_client(false)?))
    }

    fn build_client(local: bool) -> Result<Client, Error> {
        let builder = Client::builder()
            .user_agent(concat!(
                "MegalithOfficial/basalt-launcher/",
                env!("CARGO_PKG_VERSION"),
                " (github.com/MegalithOfficial/basalt-launcher)"
            ))
            .https_only(!local)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(45))
            .read_timeout(Duration::from_secs(45))
            .retry(reqwest::retry::never());
        Ok(if local { builder.no_proxy() } else { builder }.build()?)
    }

    async fn client_for(&self, raw: &str) -> Result<&Client, Error> {
        let client = if reqwest::Url::parse(raw).is_ok_and(|url| basalt_core::local_http(&url)) {
            self.local
                .get_or_try_init(|| async { Self::build_client(true) })
                .await?
        } else {
            &self.client
        };
        Ok(client)
    }

    fn with_client(client: Client) -> Self {
        Self {
            client,
            local: tokio::sync::OnceCell::new(),
            slots: Semaphore::new(MAX_CONCURRENT_REQUESTS),
            starts: Mutex::new(VecDeque::new()),
        }
    }

    async fn wait_for_budget(&self) {
        loop {
            let mut starts = self.starts.lock().await;
            let now = Instant::now();
            while starts
                .front()
                .is_some_and(|t| now.duration_since(*t) >= WINDOW)
            {
                starts.pop_front();
            }
            if starts.len() < 250 {
                starts.push_back(now);
                return;
            }
            let deadline = starts[0] + WINDOW;
            drop(starts);
            tokio::time::sleep_until(deadline).await;
        }
    }

    pub async fn get(&self, url: &str) -> Result<Vec<u8>, Error> {
        self.retry(async |delay| self.once(url, None, delay).await)
            .await
    }

    /// Maven profiles sometimes omit artifact lengths. Inspect headers without
    /// downloading a JAR during a dry run.
    pub async fn artifact_size(&self, url: &str) -> Result<u64, Error> {
        self.retry(async |delay| {
            let _slot = self.permit().await;
            let response = self.client_for(url).await?.head(url).send().await?;
            if response.status() != StatusCode::OK {
                *delay = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(retry_after);
                return Err(Error::Status(response.status()));
            }
            response
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()?.parse().ok())
                .filter(|n| *n > 0)
                .ok_or(Error::Range)
        })
        .await
    }

    async fn retry<T>(
        &self,
        mut operation: impl AsyncFnMut(&mut Option<Duration>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        for attempt in 0..10 {
            let mut delay = None;
            let result = operation(&mut delay).await;
            let retry = match &result {
                Err(Error::Transport(e)) => {
                    e.is_connect() || e.is_timeout() || e.is_body() || e.is_decode()
                }
                Err(Error::Status(s)) => {
                    s.is_server_error() || matches!(s.as_u16(), 408 | 425 | 429)
                }
                Err(Error::Integrity) => true,
                _ => false,
            };
            if !retry || attempt == 9 {
                return result;
            }
            let backoff = Duration::from_millis(400 << attempt).min(Duration::from_secs(20));
            tokio::time::sleep(delay.unwrap_or(backoff)).await;
        }
        unreachable!()
    }

    async fn permit(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.slots
            .acquire()
            .await
            .expect("private semaphore never closed")
    }

    /// Only for idempotent read queries. Never retry arbitrary mutations.
    pub async fn query_json(
        &self,
        url: &str,
        body: &str,
        key: Option<&str>,
    ) -> Result<Vec<u8>, Error> {
        self.retry(async |delay| self.once(url, Some((body, key)), delay).await)
            .await
    }

    async fn once(
        &self,
        url: &str,
        query: Option<(&str, Option<&str>)>,
        delay: &mut Option<Duration>,
    ) -> Result<Vec<u8>, Error> {
        let _slot = self.permit().await;
        // Bulk CDN downloads share the connection cap but not the metadata quota.
        self.wait_for_budget().await;
        let client = self.client_for(url).await?;
        let request = match query {
            Some((body, key)) => {
                let request = client
                    .post(url)
                    .header("content-type", "application/json")
                    .body(body.to_owned());
                if let Some(key) = key {
                    let mut header =
                        reqwest::header::HeaderValue::from_str(key).map_err(|_| Error::ApiKey)?;
                    header.set_sensitive(true);
                    request.header("x-api-key", header)
                } else {
                    request
                }
            }
            None => client.get(url),
        };
        let mut response = request.send().await?;
        if response.status() != StatusCode::OK {
            *delay = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|h| h.to_str().ok())
                .and_then(retry_after);
            return Err(Error::Status(response.status()));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_METADATA_BYTES as u64)
        {
            return Err(Error::TooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_METADATA_BYTES - bytes.len() {
                return Err(Error::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

fn retry_after(text: &str) -> Option<Duration> {
    let text = text.trim();
    let wait = match text.parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => httpdate::parse_http_date(text)
            .ok()?
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    };
    Some(wait.min(Duration::from_secs(300)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn server(replies: &'static [&'static str]) -> (Network, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (Network::new().unwrap(), url)
    }

    #[tokio::test]
    async fn retries_a_rate_limit_and_an_incomplete_body() {
        let (net, url) = server(&[
            "HTTP/1.1 429 Slow\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone",
        ])
        .await;
        assert_eq!(net.get(&url).await.unwrap(), b"done");
        assert_eq!(net.starts.lock().await.len(), 3);
    }

    #[tokio::test]
    async fn refuses_partial_oversized_and_missing_metadata_without_retry() {
        let (net, url) = server(&[
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\n\r\n",
            "HTTP/1.1 404 Missing\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        assert!(matches!(
            net.get(&url).await,
            Err(Error::Status(StatusCode::PARTIAL_CONTENT))
        ));
        assert!(matches!(net.get(&url).await, Err(Error::TooLarge)));
        assert!(matches!(
            net.get(&url).await,
            Err(Error::Status(StatusCode::NOT_FOUND))
        ));
        assert_eq!(net.starts.lock().await.len(), 3);
    }

    #[tokio::test]
    async fn limits_streams_without_a_content_length() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let chunk = vec![0; 64 * 1024];
            for _ in 0..=MAX_METADATA_BYTES / chunk.len() {
                if stream.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let net = Network::with_client(Client::builder().no_proxy().build().unwrap());
        assert!(matches!(net.get(&url).await, Err(Error::TooLarge)));
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_expires_and_cancelled_waiters_do_not_spend_budget() {
        let net = Network::new().unwrap();
        for _ in 0..250 {
            net.wait_for_budget().await;
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(1), net.wait_for_budget())
                .await
                .is_err()
        );
        assert_eq!(net.starts.lock().await.len(), 250);
        net.wait_for_budget().await;
        assert_eq!(net.starts.lock().await.len(), 1);
    }

    #[test]
    fn honors_retry_dates_and_caps_waits() {
        assert_eq!(retry_after("900"), Some(Duration::from_secs(300)));
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after("invalid"), None);
    }
}
