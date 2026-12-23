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

/// Default retry policy shared by every provider client: five attempts with waits of roughly
/// 0.5 s, 1 s, 2 s and 4 s (each jittered down by up to a quarter) between them, so transient
/// overload or rate limiting gets a few seconds to clear before the caller sees an error.
pub(crate) const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(500);
pub(crate) const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(8);
pub(crate) const DEFAULT_MAX_RETRIES: u32 = 4;
/// Upper bound for a server-requested `retry-after` wait, so a bogus or huge header cannot
/// stall the CLI indefinitely.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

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

/// How long to wait before the next attempt: the server's `retry-after` (capped at
/// [`MAX_RETRY_AFTER`]) when it sent one, otherwise the exponential `backoff` with jitter.
pub(crate) fn retry_delay(error: &ApiError, backoff: Duration) -> Duration {
    error.retry_after().map_or_else(
        || jittered_backoff(backoff),
        |retry_after| retry_after.min(MAX_RETRY_AFTER),
    )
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

#[must_use]
pub fn detect_provider_kind(model: &str) -> ProviderKind {
    if let Some(metadata) = metadata_for_model(model) {
        return metadata.provider;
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
        retry_after_from_headers, retry_delay, ProviderKind, MAX_RETRY_AFTER,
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
    fn retry_delay_honours_server_retry_after_up_to_the_cap() {
        let backoff = Duration::from_millis(500);
        assert_eq!(
            retry_delay(&rate_limited(Some(Duration::from_secs(5))), backoff),
            Duration::from_secs(5)
        );
        assert_eq!(
            retry_delay(&rate_limited(Some(Duration::from_secs(3_600))), backoff),
            MAX_RETRY_AFTER
        );
        let fallback = retry_delay(&rate_limited(None), backoff);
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

    #[test]
    fn keeps_existing_max_token_heuristic() {
        assert_eq!(max_tokens_for_model("opus"), 32_000);
        assert_eq!(max_tokens_for_model("grok-3"), 64_000);
    }
}
