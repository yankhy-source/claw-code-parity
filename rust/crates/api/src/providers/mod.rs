use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::pin::Pin;
use std::time::Duration;

use crate::error::ApiError;
use crate::types::{MessageRequest, MessageResponse};

pub mod anthropic;
pub mod openai_compat;

pub type ProviderFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ApiError>> + Send + 'a>>;

/// Default retry policy shared by every provider client: up to five attempts. Without a server
/// hint the waits between them are roughly 0.5 s, 1 s, 2 s and 4 s (each jittered down by up to
/// a quarter), at most 7.5 s in total. A server `retry-after` replaces the backoff for that
/// wait, and all waits of one request together stay within [`MAX_TOTAL_RETRY_WAIT`].
pub(crate) const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(500);
pub(crate) const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(8);
pub(crate) const DEFAULT_MAX_RETRIES: u32 = 4;
/// Upper bound for the total time one request spends waiting between attempts. A wait that
/// would go past it (for example a `retry-after` of several minutes, or repeated long hints) is
/// not started: the caller gets the last error at once instead of a long silent stall.
pub(crate) const MAX_TOTAL_RETRY_WAIT: Duration = Duration::from_mins(1);

/// Reads the server's requested retry delay: `retry-after-ms` (milliseconds, sent by some
/// OpenAI-compatible gateways) takes precedence over `retry-after` (seconds). The HTTP-date
/// form of `retry-after` is not supported and yields `None`.
pub(crate) fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(millis) = non_negative_header_number(headers, "retry-after-ms") {
        return Duration::try_from_secs_f64(millis / 1000.0).ok();
    }
    non_negative_header_number(headers, "retry-after")
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
}

fn non_negative_header_number(headers: &reqwest::header::HeaderMap, name: &str) -> Option<f64> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

/// How long to wait before the next attempt: the server's `retry-after` when it sent one,
/// otherwise the exponential `backoff` with jitter. `None` when that wait, added to the time
/// this request has already `waited`, would exceed [`MAX_TOTAL_RETRY_WAIT`]: stop retrying.
pub(crate) fn retry_delay(
    error: &ApiError,
    backoff: Duration,
    waited: Duration,
) -> Option<Duration> {
    let delay = error
        .retry_after()
        .unwrap_or_else(|| jittered_backoff(backoff));
    (waited.saturating_add(delay) <= MAX_TOTAL_RETRY_WAIT).then_some(delay)
}

/// Spreads concurrent clients apart by shortening the delay by a random amount of up to 25 %,
/// so the result stays within `[3/4 * delay, delay]` and never exceeds the configured cap.
pub(crate) fn jittered_backoff(delay: Duration) -> Duration {
    let max_jitter_nanos = u64::try_from((delay / 4).as_nanos()).unwrap_or(u64::MAX);
    if max_jitter_nanos == 0 {
        return delay;
    }
    let jitter_nanos = random_u64() % (max_jitter_nanos + 1);
    delay.saturating_sub(Duration::from_nanos(jitter_nanos))
}

/// Non-cryptographic randomness from std: every `RandomState::new()` gets fresh keys.
fn random_u64() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| u64::from(elapsed.subsec_nanos())),
    );
    hasher.finish()
}

pub trait Provider {
    type Stream;

    fn send_message<'a>(
        &'a self,
        request: &'a MessageRequest,
    ) -> ProviderFuture<'a, MessageResponse>;

    fn stream_message<'a>(
        &'a self,
        request: &'a MessageRequest,
    ) -> ProviderFuture<'a, Self::Stream>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    Xai,
    OpenAi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderMetadata {
    pub provider: ProviderKind,
    pub auth_env: &'static str,
    pub base_url_env: &'static str,
    pub default_base_url: &'static str,
}

const MODEL_REGISTRY: &[(&str, ProviderMetadata)] = &[
    (
        "opus",
        ProviderMetadata {
            provider: ProviderKind::Anthropic,
            auth_env: "ANTHROPIC_API_KEY",
            base_url_env: "ANTHROPIC_BASE_URL",
            default_base_url: anthropic::DEFAULT_BASE_URL,
        },
    ),
    (
        "sonnet",
        ProviderMetadata {
            provider: ProviderKind::Anthropic,
            auth_env: "ANTHROPIC_API_KEY",
            base_url_env: "ANTHROPIC_BASE_URL",
            default_base_url: anthropic::DEFAULT_BASE_URL,
        },
    ),
    (
        "haiku",
        ProviderMetadata {
            provider: ProviderKind::Anthropic,
            auth_env: "ANTHROPIC_API_KEY",
            base_url_env: "ANTHROPIC_BASE_URL",
            default_base_url: anthropic::DEFAULT_BASE_URL,
        },
    ),
    (
        "grok",
        ProviderMetadata {
            provider: ProviderKind::Xai,
            auth_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: openai_compat::DEFAULT_XAI_BASE_URL,
        },
    ),
    (
        "grok-3",
        ProviderMetadata {
            provider: ProviderKind::Xai,
            auth_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: openai_compat::DEFAULT_XAI_BASE_URL,
        },
    ),
    (
        "grok-mini",
        ProviderMetadata {
            provider: ProviderKind::Xai,
            auth_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: openai_compat::DEFAULT_XAI_BASE_URL,
        },
    ),
    (
        "grok-3-mini",
        ProviderMetadata {
            provider: ProviderKind::Xai,
            auth_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: openai_compat::DEFAULT_XAI_BASE_URL,
        },
    ),
    (
        "grok-2",
        ProviderMetadata {
            provider: ProviderKind::Xai,
            auth_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: openai_compat::DEFAULT_XAI_BASE_URL,
        },
    ),
];

#[must_use]
pub fn resolve_model_alias(model: &str) -> String {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    MODEL_REGISTRY
        .iter()
        .find_map(|(alias, metadata)| {
            (*alias == lower).then_some(match metadata.provider {
                ProviderKind::Anthropic => match *alias {
                    "opus" => "claude-opus-4-6",
                    "sonnet" => "claude-sonnet-4-6",
                    "haiku" => "claude-haiku-4-5-20251213",
                    _ => trimmed,
                },
                ProviderKind::Xai => match *alias {
                    "grok" | "grok-3" => "grok-3",
                    "grok-mini" | "grok-3-mini" => "grok-3-mini",
                    "grok-2" => "grok-2",
                    _ => trimmed,
                },
                ProviderKind::OpenAi => trimmed,
            })
        })
        .map_or_else(|| trimmed.to_string(), ToOwned::to_owned)
}

#[must_use]
pub fn metadata_for_model(model: &str) -> Option<ProviderMetadata> {
    let canonical = resolve_model_alias(model);
    if canonical.starts_with("claude") {
        return Some(ProviderMetadata {
            provider: ProviderKind::Anthropic,
            auth_env: "ANTHROPIC_API_KEY",
            base_url_env: "ANTHROPIC_BASE_URL",
            default_base_url: anthropic::DEFAULT_BASE_URL,
        });
    }
    if canonical.starts_with("grok") {
        return Some(ProviderMetadata {
            provider: ProviderKind::Xai,
            auth_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: openai_compat::DEFAULT_XAI_BASE_URL,
        });
    }
    None
}

/// Model families that only `OpenAI` serves: `gpt-*`, `chatgpt-*` and the o-series reasoning
/// models (`o1`, `o3`, `o4` and their `-mini`/dated variants).
fn is_openai_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("gpt-")
        || model.starts_with("chatgpt-")
        || ["o1", "o3", "o4"]
            .iter()
            .any(|family| model == *family || model.starts_with(&format!("{family}-")))
}

/// Picks the provider for `model`. Explicit families win first (`claude*` and the Anthropic
/// aliases go to Anthropic, `grok*` to xAI). Known `OpenAI` models go to the OpenAI-compatible
/// client when `OPENAI_API_KEY` is set, even if Anthropic credentials exist too; without it they
/// keep the Anthropic fallback (an Anthropic-compatible gateway may serve them) but are never
/// sent to xAI, so a missing key surfaces as a missing `OPENAI_API_KEY` error. Anything else
/// keeps the credential-based fallback order: Anthropic, `OpenAI`, xAI.
#[must_use]
pub fn detect_provider_kind(model: &str) -> ProviderKind {
    if let Some(metadata) = metadata_for_model(model) {
        return metadata.provider;
    }
    if is_openai_model(&resolve_model_alias(model)) {
        if openai_compat::has_api_key("OPENAI_API_KEY")
            || !anthropic::has_auth_from_env_or_saved().unwrap_or(false)
        {
            return ProviderKind::OpenAi;
        }
        return ProviderKind::Anthropic;
    }
    if anthropic::has_auth_from_env_or_saved().unwrap_or(false) {
        return ProviderKind::Anthropic;
    }
    if openai_compat::has_api_key("OPENAI_API_KEY") {
        return ProviderKind::OpenAi;
    }
    if openai_compat::has_api_key("XAI_API_KEY") {
        return ProviderKind::Xai;
    }
    ProviderKind::Anthropic
}

#[must_use]
pub fn max_tokens_for_model(model: &str) -> u32 {
    let canonical = resolve_model_alias(model);
    if canonical.contains("opus") {
        32_000
    } else {
        64_000
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::{
        detect_provider_kind, jittered_backoff, max_tokens_for_model, resolve_model_alias,
        retry_after_from_headers, retry_delay, ProviderKind, MAX_TOTAL_RETRY_WAIT,
    };
    use crate::error::ApiError;

    fn headers(pairs: &[(&'static str, &str)]) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, value.parse().expect("header value"));
        }
        headers
    }

    fn rate_limited(retry_after: Option<Duration>) -> ApiError {
        ApiError::Api {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            error_type: Some("rate_limit_error".to_string()),
            message: Some("slow down".to_string()),
            body: String::new(),
            retryable: true,
            retry_after,
        }
    }

    #[test]
    fn retry_after_headers_are_parsed_with_milliseconds_taking_precedence() {
        assert_eq!(
            retry_after_from_headers(&headers(&[("retry-after", "3")])),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_after_from_headers(&headers(&[("retry-after", "1.5")])),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            retry_after_from_headers(&headers(&[("retry-after-ms", "250")])),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            retry_after_from_headers(&headers(&[
                ("retry-after", "30"),
                ("retry-after-ms", "750")
            ])),
            Some(Duration::from_millis(750))
        );
        assert_eq!(retry_after_from_headers(&headers(&[])), None);
        assert_eq!(
            retry_after_from_headers(&headers(&[("retry-after", "-1")])),
            None
        );
        assert_eq!(
            retry_after_from_headers(&headers(&[(
                "retry-after",
                "Wed, 21 Oct 2026 07:28:00 GMT"
            )])),
            None
        );
    }

    #[test]
    fn retry_delay_honours_server_retry_after_within_the_total_wait_budget() {
        let backoff = Duration::from_millis(500);
        let none = Duration::ZERO;
        assert_eq!(
            retry_delay(&rate_limited(Some(Duration::from_secs(5))), backoff, none),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            retry_delay(&rate_limited(Some(MAX_TOTAL_RETRY_WAIT)), backoff, none),
            Some(MAX_TOTAL_RETRY_WAIT)
        );
        // A wait longer than the whole budget is not started at all.
        assert_eq!(
            retry_delay(&rate_limited(Some(Duration::from_hours(1))), backoff, none),
            None
        );
        // Earlier waits of the same request count against the budget.
        let waited = Duration::from_secs(40);
        assert_eq!(
            retry_delay(
                &rate_limited(Some(Duration::from_secs(20))),
                backoff,
                waited
            ),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            retry_delay(
                &rate_limited(Some(Duration::from_secs(30))),
                backoff,
                waited
            ),
            None
        );
        assert_eq!(
            retry_delay(&rate_limited(None), backoff, MAX_TOTAL_RETRY_WAIT),
            None
        );
        let fallback = retry_delay(&rate_limited(None), backoff, none).expect("within budget");
        assert!(fallback <= backoff && fallback >= backoff * 3 / 4);
    }

    #[test]
    fn jittered_backoff_stays_within_bounds_and_varies() {
        let delay = Duration::from_secs(1);
        let samples = (0..200)
            .map(|_| jittered_backoff(delay))
            .collect::<Vec<_>>();
        assert!(samples
            .iter()
            .all(|sample| *sample <= delay && *sample >= delay * 3 / 4));
        assert!(samples.iter().collect::<BTreeSet<_>>().len() > 1);
        assert_eq!(jittered_backoff(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn resolves_grok_aliases() {
        assert_eq!(resolve_model_alias("grok"), "grok-3");
        assert_eq!(resolve_model_alias("grok-mini"), "grok-3-mini");
        assert_eq!(resolve_model_alias("grok-2"), "grok-2");
    }

    #[test]
    fn detects_provider_from_model_name_first() {
        assert_eq!(detect_provider_kind("grok"), ProviderKind::Xai);
        assert_eq!(
            detect_provider_kind("claude-sonnet-4-6"),
            ProviderKind::Anthropic
        );
    }

    /// Sets or clears provider credentials for one test and restores them on drop. Points
    /// `CLAW_CONFIG_HOME` at an empty directory so saved OAuth tokens are never consulted.
    /// Hold `crate::test_env_lock()` while it is alive.
    struct ProviderEnv {
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
        config_home: std::path::PathBuf,
    }

    impl ProviderEnv {
        fn new(vars: &[(&'static str, Option<&str>)]) -> Self {
            let config_home = std::env::temp_dir().join(format!(
                "api-provider-detect-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("time")
                    .as_nanos()
            ));
            let mut previous = Vec::new();
            let mut set = |key: &'static str, value: Option<&std::ffi::OsStr>| {
                previous.push((key, std::env::var_os(key)));
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            };
            set("CLAW_CONFIG_HOME", Some(config_home.as_os_str()));
            for key in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "OPENAI_API_KEY",
                "XAI_API_KEY",
            ] {
                let value = vars
                    .iter()
                    .find(|(name, _)| *name == key)
                    .and_then(|(_, value)| *value);
                set(key, value.map(std::ffi::OsStr::new));
            }
            Self {
                previous,
                config_home,
            }
        }
    }

    impl Drop for ProviderEnv {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..).rev() {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            let _ = std::fs::remove_dir_all(&self.config_home);
        }
    }

    #[test]
    fn known_openai_models_route_to_openai_when_its_key_is_present() {
        let _lock = crate::test_env_lock();
        let _env = ProviderEnv::new(&[
            ("ANTHROPIC_API_KEY", Some("anthropic-key")),
            ("OPENAI_API_KEY", Some("openai-key")),
        ]);

        for model in [
            "gpt-4o",
            "gpt-4.1-mini",
            "gpt-5",
            "chatgpt-4o-latest",
            "o1",
            "o3-mini",
            "o4-mini-2025-04-16",
        ] {
            assert_eq!(detect_provider_kind(model), ProviderKind::OpenAi, "{model}");
        }
        // Explicit families keep their provider, and unknown names keep the
        // credential-based fallback.
        assert_eq!(
            detect_provider_kind("claude-sonnet-4-6"),
            ProviderKind::Anthropic
        );
        assert_eq!(detect_provider_kind("sonnet"), ProviderKind::Anthropic);
        assert_eq!(detect_provider_kind("grok-3"), ProviderKind::Xai);
        assert_eq!(
            detect_provider_kind("llama-3.3-70b"),
            ProviderKind::Anthropic
        );
        assert_eq!(detect_provider_kind("omni-model"), ProviderKind::Anthropic);
    }

    #[test]
    fn openai_models_without_openai_key_keep_the_fallback_order() {
        let _lock = crate::test_env_lock();
        let _env = ProviderEnv::new(&[("ANTHROPIC_API_KEY", Some("anthropic-key"))]);

        assert_eq!(detect_provider_kind("gpt-4o"), ProviderKind::Anthropic);
    }

    #[test]
    fn openai_models_are_never_sent_to_xai() {
        let _lock = crate::test_env_lock();
        let _env = ProviderEnv::new(&[("XAI_API_KEY", Some("xai-key"))]);

        // Only an xAI key: OpenAI models must surface the missing OPENAI_API_KEY instead of
        // being sent to api.x.ai, while grok and unknown names keep using xAI.
        for model in ["gpt-4o", "chatgpt-4o-latest", "o3-mini"] {
            assert_eq!(detect_provider_kind(model), ProviderKind::OpenAi, "{model}");
        }
        assert_eq!(detect_provider_kind("grok-3"), ProviderKind::Xai);
        assert_eq!(detect_provider_kind("llama-3.3-70b"), ProviderKind::Xai);

        // No credentials at all: the error should name the OpenAI key, not Anthropic's.
        std::env::remove_var("XAI_API_KEY");
        assert_eq!(detect_provider_kind("gpt-4o"), ProviderKind::OpenAi);
        assert_eq!(
            detect_provider_kind("llama-3.3-70b"),
            ProviderKind::Anthropic
        );
    }

    #[test]
    fn keeps_existing_max_token_heuristic() {
        assert_eq!(max_tokens_for_model("opus"), 32_000);
        assert_eq!(max_tokens_for_model("grok-3"), 64_000);
    }
}
