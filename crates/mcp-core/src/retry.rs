use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::{RequestBuilder, Response, StatusCode};

#[derive(Clone, Debug)]
pub struct Retry {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Retry {
    pub fn from_env() -> Self {
        Self {
            max_attempts: env_u64("AETELIER_MCP_RETRY_ATTEMPTS", 3).max(1) as u32,
            base_delay_ms: env_u64("AETELIER_MCP_RETRY_BASE_MS", 200),
            max_delay_ms: env_u64("AETELIER_MCP_RETRY_MAX_MS", 2000),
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
            match rb.send().await {
                Ok(resp) => {
                    let s = resp.status();
                    let retryable = retry_ambiguous
                        && (s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS);
                    if !retryable || last {
                        return Ok(resp);
                    }
                    tracing::warn!(
                        status = s.as_u16(),
                        attempt = attempt + 1,
                        "retrying (status)"
                    );
                }
                Err(e) => {
                    let retryable =
                        e.is_connect() || (retry_ambiguous && (e.is_timeout() || e.is_request()));
                    if !retryable || last {
                        return Err(anyhow!(e));
                    }
                    tracing::warn!(error = %e, attempt = attempt + 1, "retrying (transport)");
                }
            }
            tokio::time::sleep(self.backoff(attempt)).await;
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
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::Retry;

    #[test]
    fn backoff_grows_then_caps() {
        let r = Retry {
            max_attempts: 5,
            base_delay_ms: 200,
            max_delay_ms: 2000,
        };
        assert_eq!(r.backoff(0).as_millis(), 200);
        assert_eq!(r.backoff(1).as_millis(), 400);
        assert_eq!(r.backoff(2).as_millis(), 800);
        assert_eq!(r.backoff(3).as_millis(), 1600);
        assert_eq!(r.backoff(4).as_millis(), 2000);
        assert_eq!(r.backoff(40).as_millis(), 2000);
    }
}
