pub const DEFAULT_URL: &str = "https://aetelier.xyz";
pub const DEFAULT_SIGNALS_URL: &str = "https://signals.aetelier.xyz";
pub const DEFAULT_CLARION_DIR: &str = "clarion-records";
pub const OVERMIND_PREFIX: &str = "/overmind";

#[derive(Clone, Debug)]
pub struct Config {
    pub overseer_url: String,
    pub overdex_url: String,
    pub overmind_url: String,
    pub overwatch_url: String,
    pub overplex_url: String,
    pub payments_url: String,
    pub public_url: String,
    pub signals_url: String,
    pub api_key: String,
    pub clarion_dir: String,
}

impl Config {
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |key: &str| {
            lookup(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let base =
            without_trailing_slash(get("AETELIER_URL").unwrap_or_else(|| DEFAULT_URL.into()));
        let service_url = |key: &str| {
            get(key)
                .map(without_trailing_slash)
                .unwrap_or_else(|| base.clone())
        };
        Self {
            overseer_url: service_url("AETELIER_OVERSEER_URL"),
            overdex_url: service_url("AETELIER_OVERDEX_URL"),
            overmind_url: get("AETELIER_OVERMIND_URL")
                .map(without_trailing_slash)
                .unwrap_or_else(|| format!("{base}{OVERMIND_PREFIX}")),
            overwatch_url: service_url("AETELIER_OVERWATCH_URL"),
            overplex_url: service_url("AETELIER_OVERPLEX_URL"),
            payments_url: service_url("AETELIER_PAYMENTS_URL"),
            public_url: service_url("AETELIER_PUBLIC_URL"),
            signals_url: get("AETELIER_SIGNALS_URL")
                .map(without_trailing_slash)
                .unwrap_or_else(|| DEFAULT_SIGNALS_URL.into()),
            api_key: get("AETELIER_API_KEY").unwrap_or_default(),
            clarion_dir: get("AETELIER_CLARION_DIR").unwrap_or_else(|| DEFAULT_CLARION_DIR.into()),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::from_env()
    }
}

fn without_trailing_slash(url: String) -> String {
    url.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(pairs: &[(&str, &str)]) -> Config {
        let env: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|key| env.get(key).cloned())
    }

    #[test]
    fn an_empty_environment_targets_the_public_gateway_without_a_key() {
        let c = config(&[]);
        for url in [
            &c.overseer_url,
            &c.overdex_url,
            &c.overwatch_url,
            &c.overplex_url,
            &c.payments_url,
            &c.public_url,
        ] {
            assert_eq!(url, DEFAULT_URL);
        }
        assert_eq!(c.signals_url, DEFAULT_SIGNALS_URL);
        assert_eq!(c.overmind_url, "https://aetelier.xyz/overmind");
        assert!(c.api_key.is_empty());
        assert_eq!(c.clarion_dir, DEFAULT_CLARION_DIR);
    }

    #[test]
    fn the_base_url_moves_every_service_and_loses_its_trailing_slash() {
        let c = config(&[("AETELIER_URL", "https://example.test/")]);
        assert_eq!(c.overseer_url, "https://example.test");
        assert_eq!(c.overplex_url, "https://example.test");
        assert_eq!(c.payments_url, "https://example.test");
        assert_eq!(c.public_url, "https://example.test");
        assert_eq!(c.overmind_url, "https://example.test/overmind");
    }

    #[test]
    fn the_overmind_url_overrides_the_gateway_prefix_for_swarms_only() {
        let c = config(&[
            ("AETELIER_URL", "https://example.test"),
            ("AETELIER_OVERMIND_URL", " http://overmind.test:8230/ "),
        ]);
        assert_eq!(c.overmind_url, "http://overmind.test:8230");
        assert_eq!(c.overdex_url, "https://example.test");
    }

    #[test]
    fn the_base_url_does_not_move_the_signals_url() {
        let c = config(&[("AETELIER_URL", "https://example.test")]);
        assert_eq!(c.signals_url, DEFAULT_SIGNALS_URL);
    }

    #[test]
    fn the_signals_url_overrides_its_default_and_loses_its_trailing_slash() {
        let c = config(&[("AETELIER_SIGNALS_URL", " http://svc.test/ ")]);
        assert_eq!(c.signals_url, "http://svc.test");
        assert_eq!(c.overseer_url, DEFAULT_URL);
    }

    #[test]
    fn the_payments_url_overrides_the_base_for_payments_only() {
        let c = config(&[
            ("AETELIER_URL", "https://example.test"),
            ("AETELIER_PAYMENTS_URL", " http://svc.test/ "),
        ]);
        assert_eq!(c.payments_url, "http://svc.test");
        assert_eq!(c.overseer_url, "https://example.test");
        assert_eq!(c.public_url, "https://example.test");
    }

    #[test]
    fn a_service_url_overrides_the_base_for_that_service_only() {
        let c = config(&[
            ("AETELIER_URL", "https://example.test"),
            ("AETELIER_OVERDEX_URL", "http://svc.test/"),
        ]);
        assert_eq!(c.overdex_url, "http://svc.test");
        assert_eq!(c.overseer_url, "https://example.test");
    }

    #[test]
    fn blank_values_fall_back_to_defaults() {
        let c = config(&[
            ("AETELIER_URL", "  "),
            ("AETELIER_API_KEY", " "),
            ("AETELIER_SIGNALS_URL", " "),
        ]);
        assert_eq!(c.overseer_url, DEFAULT_URL);
        assert_eq!(c.signals_url, DEFAULT_SIGNALS_URL);
        assert!(c.api_key.is_empty());
    }

    #[test]
    fn the_api_key_is_read_trimmed() {
        let c = config(&[("AETELIER_API_KEY", " key-value\n")]);
        assert_eq!(c.api_key, "key-value");
    }
}
