//! A time limit on every call of an LLM provider that sets none itself.

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use epigraph_interfaces::{LlmError, LlmProvider};

use super::call_model;

/// `inner` with each call cut off after `limit`. The kernel's `AnthropicClient`
/// at the pinned rev has no HTTP timeout, and the worker runs one job at a
/// time, so a connection that stalls without closing would hold the worker for
/// good. A call cut off is [`LlmError::RequestFailed`], which the worker
/// retries within the job's attempts.
///
/// `inner` makes one API request per call and reports a 429 as
/// [`LlmError::RateLimited`]: the request was turned away, so nothing was
/// served for the call.
pub struct TimeLimited<P> {
    inner: P,
    limit: Duration,
}

impl<P> TimeLimited<P> {
    #[must_use]
    pub fn new(inner: P, limit: Duration) -> Self {
        Self { inner, limit }
    }

    async fn limited<T>(
        &self,
        call: impl Future<Output = Result<T, LlmError>>,
    ) -> Result<T, LlmError> {
        let answered = tokio::time::timeout(self.limit, call).await;
        let timed_out = answered.is_err();
        let out = answered.unwrap_or_else(|_| {
            Err(LlmError::RequestFailed {
                message: format!("no answer after {}s", self.limit.as_secs()),
            })
        });
        match &out {
            Err(LlmError::RateLimited { .. }) => call_model::report_not_served(),
            Err(LlmError::RequestFailed { message }) => {
                let kind = if timed_out {
                    "timed out"
                } else {
                    failure_kind(message)
                };
                tracing::warn!(
                    kind,
                    limit_secs = self.limit.as_secs(),
                    http_status = http_status(message),
                    message_len = message.len(),
                    "a model API call failed"
                );
            }
            _ => {}
        }
        out
    }
}

/// What the kernel client's message says went wrong, in fixed words: the rest of it
/// is the provider's or the HTTP library's text.
fn failure_kind(message: &str) -> &'static str {
    if http_status(message).is_some() {
        "refused"
    } else if message.starts_with("HTTP request failed: ") {
        // DNS, connection or TLS: the client does not say which.
        "no response"
    } else {
        "other"
    }
}

/// The status in the kernel client's message of a refused request (`API returned
/// HTTP <status> <reason>: <body>`). The body can quote the request, so the log
/// gets the number alone.
fn http_status(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("API returned HTTP ")?;
    rest.get(..3)?.parse().ok()
}

#[async_trait]
impl<P: LlmProvider> LlmProvider for TimeLimited<P> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        self.limited(self.inner.complete_json(prompt)).await
    }

    async fn complete_json_schema(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, LlmError> {
        self.limited(self.inner.complete_json_schema(prompt, schema))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: the body, or anything but the three digits, read as the status.
    #[test]
    fn the_status_of_a_refused_request_is_read_without_its_body() {
        for (message, want) in [
            (
                "API returned HTTP 529 <unknown status code>: PLANTED",
                Some(529),
            ),
            (
                "API returned HTTP 400 Bad Request: {\"error\":\"401\"}",
                Some(400),
            ),
            ("API returned HTTP é", None),
            ("HTTP request failed: 500", None),
            ("no answer after 180s", None),
        ] {
            assert_eq!(http_status(message), want, "{message}");
        }
    }

    /// Posts to a server that accepts the connection and never answers, with a
    /// client that sets no timeout, as the kernel's does.
    struct Stalled(String);

    #[async_trait]
    impl LlmProvider for Stalled {
        fn name(&self) -> &str {
            "stalled"
        }
        fn model_name(&self) -> &str {
            "stalled-model"
        }
        fn is_active(&self) -> bool {
            true
        }
        async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
            reqwest::Client::new()
                .post(&self.0)
                .body(prompt.to_string())
                .send()
                .await
                .map_err(|e| LlmError::RequestFailed {
                    message: e.to_string(),
                })?;
            Ok(serde_json::json!({}))
        }
    }

    /// Answers every call with the error `0` makes.
    struct Fails(fn() -> LlmError);

    #[async_trait]
    impl LlmProvider for Fails {
        fn name(&self) -> &str {
            "fails"
        }
        fn model_name(&self) -> &str {
            "fails"
        }
        fn is_active(&self) -> bool {
            true
        }
        async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
            Err((self.0)())
        }
    }

    /// A 429 is reported as not served; a request that failed any other way
    /// may have been. Kills: no report, and one for every failure.
    #[tokio::test]
    async fn only_a_rate_limit_is_reported_as_not_served() {
        let limited: fn() -> LlmError = || LlmError::RateLimited {
            retry_after_secs: 60,
        };
        let failed: fn() -> LlmError = || LlmError::RequestFailed {
            message: "dropped".into(),
        };
        for (error, not_served) in [(limited, true), (failed, false)] {
            let p = TimeLimited::new(Fails(error), Duration::from_secs(10));
            let (_, said) = call_model::capture(p.complete_json("q")).await;
            assert_eq!(said.not_served, not_served);
        }
    }

    /// Both call forms end at the limit against a stalled connection. Kills:
    /// a form that forwards without the limit (the outer timeout fires).
    #[tokio::test]
    async fn a_stalled_connection_fails_the_call_at_the_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let p = TimeLimited::new(Stalled(url), Duration::from_millis(200));
        assert_eq!((p.name(), p.model_name()), ("stalled", "stalled-model"));
        let schema = serde_json::json!({});
        for with_schema in [false, true] {
            let call = async {
                if with_schema {
                    p.complete_json_schema("q", &schema).await
                } else {
                    p.complete_json("q").await
                }
            };
            let e = tokio::time::timeout(Duration::from_secs(10), call)
                .await
                .expect("the call ends at its limit")
                .expect_err("no answer");
            assert!(e.to_string().contains("no answer after"), "{e}");
        }
    }
}
