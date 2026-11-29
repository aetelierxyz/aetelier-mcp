use std::fmt;

#[derive(Debug, Clone)]
pub struct BackendError {
    pub service: &'static str,
    pub status: u16,
    pub message: String,
    pub code: Option<String>,
    pub docs_url: Option<String>,
}

impl BackendError {
    pub fn from_body(service: &'static str, status: u16, body: &str) -> Self {
        let trimmed = body.trim();
        let parsed: Option<serde_json::Value> = serde_json::from_str(trimmed).ok();
        let field = |k: &str| {
            parsed
                .as_ref()
                .and_then(|v| v.get(k).and_then(|s| s.as_str().map(String::from)))
        };
        Self {
            service,
            status,
            message: field("error").unwrap_or_else(|| trimmed.to_string()),
            code: field("code"),
            docs_url: field("docs_url"),
        }
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {}", self.service, self.status, self.message)
    }
}

impl std::error::Error for BackendError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingApiKey;

impl fmt::Display for MissingApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("missing API key")
    }
}

impl std::error::Error for MissingApiKey {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_body_extracts_fields() {
        let e = BackendError::from_body(
            "overseer",
            402,
            r#"{"error":"payment required: insufficient DATA token balance (0)","code":"INSUFFICIENT_DATA_TOKENS","docs_url":"https://aetelier.xyz/docs/help/errors/#insufficient_data_tokens"}"#,
        );
        assert_eq!(e.code.as_deref(), Some("INSUFFICIENT_DATA_TOKENS"));
        assert_eq!(
            e.docs_url.as_deref(),
            Some("https://aetelier.xyz/docs/help/errors/#insufficient_data_tokens")
        );
        assert_eq!(
            e.to_string(),
            "overseer 402: payment required: insufficient DATA token balance (0)"
        );
    }

    #[test]
    fn plain_body_passes_through() {
        let e = BackendError::from_body("overseer", 503, "upstream draining");
        assert_eq!(e.code, None);
        assert_eq!(e.docs_url, None);
        assert_eq!(e.to_string(), "overseer 503: upstream draining");
    }
}
