use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Result};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{RequestBuilder, Response, StatusCode};

#[derive(Clone, Debug)]
pub struct Retry {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub max_retry_after_ms: u64,
}

impl Retry {
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let number = |key: &str, default: u64| {
            lookup(key)
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(default)
        };
        Self {
            max_attempts: number("AETELIER_MCP_RETRY_ATTEMPTS", 3).max(1) as u32,
            base_delay_ms: number("AETELIER_MCP_RETRY_BASE_MS", 200),
            max_delay_ms: number("AETELIER_MCP_RETRY_MAX_MS", 2000),
            max_retry_after_ms: number("AETELIER_MCP_RETRY_AFTER_MAX_MS", 10_000),
        }
    }

    pub async fn idempotent(&self, req: RequestBuilder) -> Result<Response> {
        self.run(req, true).await
    }

    pub async fn mutating(&self, req: RequestBuilder) -> Result<Response> {
        self.run(req, false).await
    }

    async fn run(&self, req: RequestBuilder, retry_ambiguous: bool) -> Result<Response> {
        for attempt in 0..self.max_attempts {
            let last = attempt + 1 == self.max_attempts;
            let rb = match req.try_clone() {
                Some(rb) => rb,
                None => return req.send().await.map_err(|e| anyhow!(e)),
            };
            let wait = match rb.send().await {
                Ok(resp) => {
                    let s = resp.status();
                    let retryable = retry_ambiguous
                        && (s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS);
                    if !retryable || last {
                        return Ok(resp);
                    }
                    let Some(wait) = self.wait(attempt, retry_after(resp.headers())) else {
                        return Ok(resp);
                    };
                    tracing::warn!(
                        status = s.as_u16(),
                        attempt = attempt + 1,
                        wait_ms = wait.as_millis() as u64,
                        "retrying (status)"
                    );
                    wait
                }
                Err(e) => {
                    let retryable =
                        e.is_connect() || (retry_ambiguous && (e.is_timeout() || e.is_request()));
                    if !retryable || last {
                        return Err(anyhow!(e));
                    }
                    tracing::warn!(error = %e, attempt = attempt + 1, "retrying (transport)");
                    self.backoff(attempt)
                }
            };
            tokio::time::sleep(wait).await;
        }
        Err(anyhow!("retry loop exhausted"))
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let shift = attempt.min(16);
        let ms = self
            .base_delay_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_delay_ms);
        Duration::from_millis(ms)
    }

    fn wait(&self, attempt: u32, retry_after: Option<u64>) -> Option<Duration> {
        let backoff = self.backoff(attempt);
        let Some(secs) = retry_after else {
            return Some(backoff);
        };
        let after = Duration::from_secs(secs);
        (after <= Duration::from_millis(self.max_retry_after_ms)).then(|| after.max(backoff))
    }
}

pub fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(value.parse().unwrap_or(u64::MAX));
    }
    let at = SystemTime::from(chrono::DateTime::parse_from_rfc2822(value).ok()?);
    let wait = at.duration_since(SystemTime::now()).unwrap_or_default();
    Some(wait.as_secs() + u64::from(wait.subsec_nanos() > 0))
}

#[cfg(test)]
mod tests {
    use super::{retry_after, Retry};
    use std::time::{Duration, SystemTime};

    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    fn retry() -> Retry {
        Retry {
            max_attempts: 3,
            base_delay_ms: 200,
            max_delay_ms: 2000,
            max_retry_after_ms: 10_000,
        }
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn backoff_grows_then_caps() {
        let r = Retry {
            max_attempts: 5,
            ..retry()
        };
        assert_eq!(r.backoff(0).as_millis(), 200);
        assert_eq!(r.backoff(1).as_millis(), 400);
        assert_eq!(r.backoff(2).as_millis(), 800);
        assert_eq!(r.backoff(3).as_millis(), 1600);
        assert_eq!(r.backoff(4).as_millis(), 2000);
        assert_eq!(r.backoff(40).as_millis(), 2000);
    }

    #[test]
    fn a_retry_waits_at_least_retry_after_and_never_longer_than_the_retry_after_ceiling() {
        let r = retry();
        let ms = |attempt, after| r.wait(attempt, after).map(|d| d.as_millis());
        assert_eq!(ms(0, None), Some(200));
        assert_eq!(ms(1, None), Some(400));
        assert_eq!(ms(9, None), Some(2000));
        assert_eq!(ms(0, Some(0)), Some(200));
        assert_eq!(ms(0, Some(1)), Some(1000));
        assert_eq!(ms(3, Some(1)), Some(1600));
        assert_eq!(ms(0, Some(5)), Some(5000));
        assert_eq!(ms(0, Some(10)), Some(10_000));
        assert_eq!(ms(0, Some(11)), None);
        assert_eq!(ms(0, Some(u64::MAX)), None);
        let impatient = Retry {
            max_retry_after_ms: 2000,
            ..retry()
        };
        assert_eq!(impatient.wait(0, Some(2)), Some(Duration::from_secs(2)));
        assert_eq!(impatient.wait(0, Some(3)), None);
    }

    #[test]
    fn the_retry_after_ceiling_has_its_own_variable_and_covers_the_platforms_five_seconds() {
        let defaults = Retry::from_lookup(|_| None);
        assert_eq!(
            (defaults.max_delay_ms, defaults.max_retry_after_ms),
            (2000, 10_000)
        );
        assert_eq!(defaults.wait(0, Some(5)), Some(Duration::from_secs(5)));
        let set = Retry::from_lookup(|key| match key {
            "AETELIER_MCP_RETRY_MAX_MS" => Some("500".into()),
            "AETELIER_MCP_RETRY_AFTER_MAX_MS" => Some(" 60000 ".into()),
            _ => None,
        });
        assert_eq!((set.max_delay_ms, set.max_retry_after_ms), (500, 60_000));
        assert_eq!(set.backoff(9).as_millis(), 500);
        assert_eq!(set.wait(0, Some(60)), Some(Duration::from_secs(60)));
        assert_eq!(set.wait(0, Some(61)), None);
    }

    #[test]
    fn retry_after_reads_seconds_and_http_dates() {
        assert_eq!(retry_after(&HeaderMap::new()), None);
        assert_eq!(retry_after(&headers("5")), Some(5));
        assert_eq!(retry_after(&headers(" 0 ")), Some(0));
        assert_eq!(
            retry_after(&headers("99999999999999999999999")),
            Some(u64::MAX)
        );
        for odd in ["", "-1", "1.5", "soon", "5s"] {
            assert_eq!(retry_after(&headers(odd)), None, "{odd:?}");
        }
        let http_date = |at: SystemTime| {
            chrono::DateTime::<chrono::Utc>::from(at)
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
        };
        let earlier = http_date(SystemTime::now() - Duration::from_secs(3600));
        assert_eq!(retry_after(&headers(&earlier)), Some(0), "{earlier}");
        let later = http_date(SystemTime::now() + Duration::from_secs(120));
        let secs = retry_after(&headers(&later)).unwrap();
        assert!((115..=120).contains(&secs), "{later}: {secs}");
    }

    mod over_a_local_port {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::error::BackendError;
        use crate::retry::Retry;

        async fn serve(replies: Vec<String>) -> (String, Arc<AtomicUsize>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(AtomicUsize::new(0));
            let counted = hits.clone();
            tokio::spawn(async move {
                for reply in replies {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    counted.fetch_add(1, Ordering::SeqCst);
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            });
            (base, hits)
        }

        fn reply(status: &str, retry_after: Option<&str>, body: &str) -> String {
            let header = retry_after
                .map(|value| format!("Retry-After: {value}\r\n"))
                .unwrap_or_default();
            format!(
                "HTTP/1.1 {status}\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }

        fn quick() -> Retry {
            Retry {
                max_attempts: 3,
                base_delay_ms: 10,
                max_delay_ms: 100,
                max_retry_after_ms: 2000,
            }
        }

        fn get(base: &str) -> reqwest::RequestBuilder {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(base)
        }

        #[tokio::test]
        async fn a_read_waits_out_a_retry_after_longer_than_its_backoff_before_it_retries() {
            let (base, hits) = serve(vec![
                reply(
                    "503 Service Unavailable",
                    Some("1"),
                    r#"{"code":"KEY_CHECK_UNAVAILABLE"}"#,
                ),
                reply("200 OK", None, "{}"),
            ])
            .await;
            let started = Instant::now();
            let resp = quick().idempotent(get(&base)).await.unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(hits.load(Ordering::SeqCst), 2);
            assert!(started.elapsed() >= Duration::from_secs(1));
        }

        #[tokio::test]
        async fn a_long_retry_after_returns_at_once_and_reaches_the_refusal() {
            let (base, hits) = serve(vec![
                reply(
                    "429 Too Many Requests",
                    Some("3600"),
                    r#"{"code":"topup_user_cap_reached","error":"daily top-up cap reached"}"#,
                ),
                reply("200 OK", None, "{}"),
            ])
            .await;
            let started = Instant::now();
            let resp = quick().idempotent(get(&base)).await.unwrap();
            assert_eq!(resp.status(), 429);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert!(started.elapsed() < Duration::from_secs(1));
            let refused = BackendError::from_response("payments", resp).await;
            assert_eq!(refused.retry_after, Some(3600));
            assert_eq!(refused.code.as_deref(), Some("topup_user_cap_reached"));
            assert_eq!(
                refused.to_string(),
                "payments 429: daily top-up cap reached"
            );
        }

        #[tokio::test]
        async fn a_write_is_not_retried_on_a_status_whatever_retry_after_says() {
            let (base, hits) = serve(vec![
                reply("503 Service Unavailable", Some("0"), "{}"),
                reply("200 OK", None, "{}"),
            ])
            .await;
            let resp = quick().mutating(get(&base)).await.unwrap();
            assert_eq!(resp.status(), 503);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }
}
