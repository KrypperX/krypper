//! HTTP transport for model requests, including streaming helpers.
//!
//! Hosted adapters retry at most once after known connection failures that
//! happen before request transmission. Ambiguous errors after transmission
//! begins are returned rather than replaying work a provider may have billed.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::time::Duration;
use ureq::Agent;

use crate::contracts::goal_turn::task_cancellation_requested;
use crate::contracts::sse::{
    consume_sse_with_optional_cancellation, CancellableSseReadError, SseDecodeError, SseFrame,
    SseReadError,
};

use super::errors::*;
use super::limits::*;
use super::providers;
use super::providers::streaming::provider_text_delta;
use super::providers::*;
use super::request::*;

const MAX_PRE_SEND_RETRIES: usize = 1;
const PRE_SEND_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Retry only failures whose error kind guarantees that request transmission
/// has not begun. Generic I/O and send/receive timeouts are ambiguous.
fn is_retryable_pre_send_error(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::ConnectionFailed
            | ureq::Error::HostNotFound
            | ureq::Error::Timeout(ureq::Timeout::Connect)
    )
}

fn send_with_pre_send_retry<T>(
    mut send: impl FnMut() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    let mut retries = 0;
    loop {
        match send() {
            Ok(response) => return Ok(response),
            Err(error) if retries < MAX_PRE_SEND_RETRIES && is_retryable_pre_send_error(&error) => {
                retries += 1;
                std::thread::sleep(PRE_SEND_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Validates a provider endpoint before any credential header is attached.
///
/// Only `https` endpoints are accepted. Plaintext `http` is tolerated for
/// loopback development servers (`127.0.0.0/8`, `::1` and `localhost`), which the
/// test suite and local proxies rely on. Userinfo (`user:pass@host`) and
/// non-http(s) schemes are always rejected.
pub(crate) fn validate_endpoint(endpoint: &str) -> Result<(), ModelError> {
    if endpoint
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ModelError::InvalidEndpoint);
    }
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or(ModelError::InvalidEndpoint)?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(ModelError::InvalidEndpoint);
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, remainder) = bracketed
            .split_once(']')
            .ok_or(ModelError::InvalidEndpoint)?;
        if let Some(port) = remainder.strip_prefix(':') {
            if !valid_endpoint_port(port) {
                return Err(ModelError::InvalidEndpoint);
            }
        } else if !remainder.is_empty() {
            return Err(ModelError::InvalidEndpoint);
        }
        host
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        if let Some(port) = port {
            if !valid_endpoint_port(port) {
                return Err(ModelError::InvalidEndpoint);
            }
        }
        host
    };
    if host.is_empty() {
        return Err(ModelError::InvalidEndpoint);
    }
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    if scheme.eq_ignore_ascii_case("http") && is_loopback_endpoint_host(host) {
        return Ok(());
    }
    Err(ModelError::InvalidEndpoint)
}

fn valid_endpoint_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_loopback_endpoint_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

pub(crate) fn model_agent() -> Agent {
    model_agent_with_connect_timeout(LOOPBACK_CONNECT_TIMEOUT)
}

pub(crate) fn hosted_model_agent() -> Agent {
    model_agent_with_connect_timeout(HOSTED_CONNECT_TIMEOUT)
}

fn model_agent_with_connect_timeout(connect_timeout: std::time::Duration) -> Agent {
    let config = Agent::config_builder()
        // Model requests go straight to their configured endpoints, not ambient proxies.
        .proxy(None)
        .max_redirects(0)
        .max_response_header_size(MAX_HTTP_HEADER_BYTES)
        .timeout_connect(Some(connect_timeout))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build();
    Agent::new_with_config(config)
}

fn apply_auth(
    provider: ModelProvider,
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    api_key: &str,
) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    if provider == ModelProvider::Gemini {
        request.header("x-goog-api-key", api_key)
    } else {
        let authorization = format!("Bearer {api_key}");
        request.header("Authorization", authorization)
    }
}

pub(crate) fn post_chat(
    agent: &Agent,
    address: SocketAddr,
    body: &[u8],
) -> Result<Vec<u8>, ModelError> {
    let response = post_ollama_chat_request(agent, address, body, false)?;
    let mut body = Vec::new();
    response
        .into_body()
        .as_reader()
        .take(MAX_MODEL_RESPONSE_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| ModelError::Transport("local HTTP response read failed".to_owned()))?;
    if body.len() > MAX_MODEL_RESPONSE_BYTES {
        return Err(ModelError::ResponseTooLarge);
    }
    Ok(body)
}

/// Reads the local Ollama `/api/chat` NDJSON response incrementally.
///
/// The callback is invoked once for each complete JSON record. The request
/// and response limits also bound a single unterminated record; errors stop
/// reading immediately and are never retried after request transmission.
pub(crate) fn post_chat_stream<F>(
    agent: &Agent,
    address: SocketAddr,
    body: &[u8],
    mut on_record: F,
) -> Result<(), ModelError>
where
    F: FnMut(&[u8]) -> Result<(), ModelError>,
{
    let response = post_ollama_chat_request(agent, address, body, true)?;

    let mut response_body = response.into_body();
    let bounded_reader = response_body
        .as_reader()
        .take(MAX_MODEL_RESPONSE_BYTES.saturating_add(1) as u64);
    let mut reader = BufReader::new(bounded_reader);
    let mut total_bytes = 0usize;
    let mut record = Vec::new();

    loop {
        record.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut record)
            .map_err(|_| ModelError::Transport("local HTTP response read failed".to_owned()))?;
        if bytes_read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(bytes_read);
        if total_bytes > MAX_MODEL_RESPONSE_BYTES {
            return Err(ModelError::ResponseTooLarge);
        }
        if record.last() == Some(&b'\n') {
            record.pop();
        }
        if record.last() == Some(&b'\r') {
            record.pop();
        }
        if record.is_empty() {
            return Err(ModelError::InvalidJson);
        }
        on_record(&record)?;
    }

    Ok(())
}

fn post_ollama_chat_request(
    agent: &Agent,
    address: SocketAddr,
    body: &[u8],
    ndjson: bool,
) -> Result<ureq::http::Response<ureq::Body>, ModelError> {
    if body.len() > MAX_MODEL_REQUEST_BYTES {
        return Err(ModelError::RequestTooLarge);
    }
    let request = agent
        .post(format!("http://{address}/api/chat"))
        .header("Content-Type", "application/json");
    let request = if ndjson {
        request.header("Accept", "application/x-ndjson")
    } else {
        request
    };
    request.send(body).map_err(|error| match error {
        ureq::Error::StatusCode(status) => ModelError::HttpStatus(status),
        ureq::Error::ConnectionFailed => ModelError::ServiceUnavailable,
        _ => ModelError::Transport("local HTTP transport failure".to_owned()),
    })
}

pub(crate) fn post_chat_at_endpoint(
    agent: &Agent,
    endpoint: &str,
    body: &[u8],
) -> Result<Vec<u8>, ModelError> {
    validate_endpoint(endpoint)?;
    if body.len() > MAX_MODEL_REQUEST_BYTES {
        return Err(ModelError::RequestTooLarge);
    }
    let response = send_with_pre_send_retry(|| {
        agent
            .post(endpoint)
            .header("Content-Type", "application/json")
            .send(body)
    })
    .map_err(|error| match error {
        ureq::Error::StatusCode(status) => ModelError::HttpStatus(status),
        ureq::Error::ConnectionFailed => ModelError::ServiceUnavailable,
        _ => ModelError::Transport("profile HTTP transport failure".to_owned()),
    })?;
    let mut response_body = Vec::new();
    response
        .into_body()
        .as_reader()
        .take(MAX_MODEL_RESPONSE_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut response_body)
        .map_err(|_| ModelError::Transport("profile HTTP response read failed".to_owned()))?;
    if response_body.len() > MAX_MODEL_RESPONSE_BYTES {
        return Err(ModelError::ResponseTooLarge);
    }
    Ok(response_body)
}

pub(crate) fn post_hosted_sse<F>(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    body: &[u8],
    on_frame: F,
) -> Result<(), ModelError>
where
    F: FnMut(SseFrame) -> Result<(), ModelError>,
{
    post_hosted_sse_with_headers(agent, provider, endpoint, api_key, &[], body, on_frame)
}

/// Like [`post_hosted_sse`], with additional fixed request headers.
///
/// `extra_headers` must hold only non-secret, provider-defined header names
/// and values that were validated by the caller (for example
/// `anthropic-workspace-id`). Authentication headers are never taken from it.
pub(crate) fn post_hosted_sse_with_headers<F>(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    on_frame: F,
) -> Result<(), ModelError>
where
    F: FnMut(SseFrame) -> Result<(), ModelError>,
{
    post_hosted_sse_with_headers_cancellation(
        agent,
        provider,
        endpoint,
        api_key,
        extra_headers,
        body,
        None,
        on_frame,
    )
}

#[allow(clippy::too_many_arguments)] // Keeps the existing request inputs explicit at the transport boundary.
pub(crate) fn post_hosted_sse_with_headers_cancellation<F>(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    cancellation: Option<&std::sync::atomic::AtomicBool>,
    on_frame: F,
) -> Result<(), ModelError>
where
    F: FnMut(SseFrame) -> Result<(), ModelError>,
{
    if task_cancellation_requested(cancellation) {
        return Ok(());
    }
    validate_endpoint(endpoint)?;
    if body.len() > MAX_MODEL_REQUEST_BYTES {
        return Err(ModelError::RequestTooLarge);
    }
    let response = send_with_pre_send_retry(|| {
        let request = apply_auth(
            provider,
            agent
                .post(endpoint)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream"),
            api_key,
        );
        let request = if provider == ModelProvider::Anthropic {
            request.header("anthropic-version", providers::ANTHROPIC_API_VERSION)
        } else {
            request
        };
        let request = extra_headers
            .iter()
            .fold(request, |request, (name, value)| {
                request.header(*name, *value)
            });
        request.send(body)
    })
    .map_err(|error| match error {
        ureq::Error::StatusCode(status) => ModelError::ProviderHttpStatus(provider, status),
        _ => ModelError::ProviderTransport(provider),
    })?;
    let mut response_body = response.into_body();
    let mut reader = response_body.as_reader();
    match consume_sse_with_optional_cancellation(
        &mut reader,
        MAX_MODEL_RESPONSE_BYTES,
        cancellation,
        on_frame,
    ) {
        Ok(()) | Err(CancellableSseReadError::Cancelled) => Ok(()),
        Err(CancellableSseReadError::Read(error)) => Err(match error {
            SseReadError::Io(_) => ModelError::ProviderTransport(provider),
            SseReadError::Decode(SseDecodeError::FrameTooLarge) => {
                ModelError::ProviderResponseTooLarge(provider)
            }
            SseReadError::StreamTooLarge | SseReadError::TooManyFrames => {
                ModelError::ProviderResponseTooLarge(provider)
            }
            SseReadError::Decode(_) => ModelError::ProviderInvalidJson(provider),
            SseReadError::Consumer(error) => error,
        }),
    }
}

pub(crate) fn post_hosted_text_stream<F>(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    body: &[u8],
    mut on_text: F,
) -> Result<(), ModelError>
where
    F: FnMut(String) -> Result<(), ModelError>,
{
    post_hosted_sse(agent, provider, endpoint, api_key, body, |frame| {
        if let Some(text) = provider_text_delta(&frame) {
            on_text(text)?;
        }
        Ok(())
    })
}

pub(crate) fn post_responses_text_stream<F>(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    request: &[u8],
    on_text: F,
) -> Result<(), ModelError>
where
    F: FnMut(String) -> Result<(), ModelError>,
{
    let streaming_request = enable_responses_streaming(request)?;
    post_hosted_text_stream(
        agent,
        provider,
        endpoint,
        api_key,
        &streaming_request,
        on_text,
    )
}

pub(crate) fn post_hosted(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    api_version: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>, ModelError> {
    post_hosted_with_headers(agent, provider, endpoint, api_key, api_version, &[], body)
}

/// Sends one generic Bearer-authenticated profile request after validating
/// the exact configured endpoint. Errors use provider-neutral variants so a
/// custom profile is never attributed to a built-in provider.
pub(crate) fn post_profile_with_bearer(
    agent: &Agent,
    endpoint: &str,
    api_key: &str,
    body: &[u8],
) -> Result<Vec<u8>, ModelError> {
    validate_endpoint(endpoint)?;
    if body.len() > MAX_MODEL_REQUEST_BYTES {
        return Err(ModelError::RequestTooLarge);
    }
    let response = send_with_pre_send_retry(|| {
        agent
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {api_key}"))
            .send(body)
    })
    .map_err(|error| match error {
        ureq::Error::StatusCode(status) => ModelError::HttpStatus(status),
        ureq::Error::ConnectionFailed => ModelError::ServiceUnavailable,
        _ => ModelError::Transport("provider profile request failed".to_owned()),
    })?;
    let mut response_body = Vec::new();
    response
        .into_body()
        .as_reader()
        .take(MAX_MODEL_RESPONSE_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut response_body)
        .map_err(|_| ModelError::Transport("provider profile response read failed".to_owned()))?;
    if response_body.len() > MAX_MODEL_RESPONSE_BYTES {
        return Err(ModelError::ResponseTooLarge);
    }
    Ok(response_body)
}

/// Like [`post_hosted`], with additional fixed request headers.
///
/// `extra_headers` must hold only non-secret, provider-defined header names
/// and values that were validated by the caller (for example
/// `anthropic-workspace-id`). Authentication headers are never taken from it.
pub(crate) fn post_hosted_with_headers(
    agent: &Agent,
    provider: ModelProvider,
    endpoint: &str,
    api_key: &str,
    api_version: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Result<Vec<u8>, ModelError> {
    validate_endpoint(endpoint)?;
    if body.len() > MAX_MODEL_REQUEST_BYTES {
        return Err(ModelError::RequestTooLarge);
    }
    let response = send_with_pre_send_retry(|| {
        let request = apply_auth(
            provider,
            agent
                .post(endpoint)
                .header("Content-Type", "application/json"),
            api_key,
        );
        let request = match api_version {
            Some(version) => request.header("anthropic-version", version),
            None => request,
        };
        let request = extra_headers
            .iter()
            .fold(request, |request, (name, value)| {
                request.header(*name, *value)
            });
        request.send(body)
    })
    .map_err(|error| match error {
        ureq::Error::StatusCode(status) => ModelError::ProviderHttpStatus(provider, status),
        _ => ModelError::ProviderTransport(provider),
    })?;
    let mut response_body = Vec::new();
    response
        .into_body()
        .as_reader()
        .take(MAX_MODEL_RESPONSE_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut response_body)
        .map_err(|_| ModelError::ProviderTransport(provider))?;
    if response_body.len() > MAX_MODEL_RESPONSE_BYTES {
        return Err(ModelError::ProviderResponseTooLarge(provider));
    }
    Ok(response_body)
}

#[cfg(test)]
mod transport_configuration_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn loopback_and_hosted_agents_have_distinct_connection_budgets() {
        assert_eq!(
            model_agent().config().timeouts().connect,
            Some(LOOPBACK_CONNECT_TIMEOUT)
        );
        assert_eq!(
            hosted_model_agent().config().timeouts().connect,
            Some(HOSTED_CONNECT_TIMEOUT)
        );
        assert_eq!(
            hosted_model_agent().config().timeouts().global,
            Some(REQUEST_TIMEOUT)
        );
    }

    #[test]
    fn retries_a_known_pre_send_failure_once() {
        let attempts = Cell::new(0);

        let response = send_with_pre_send_retry(|| {
            let attempt = attempts.get() + 1;
            attempts.set(attempt);
            if attempt == 1 {
                Err(ureq::Error::Timeout(ureq::Timeout::Connect))
            } else {
                Ok("response")
            }
        })
        .expect("the second pre-send attempt should succeed");

        assert_eq!(response, "response");
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn does_not_retry_an_ambiguous_send_error() {
        let attempts = Cell::new(0);

        let result: Result<(), _> = send_with_pre_send_retry(|| {
            attempts.set(attempts.get() + 1);
            Err(ureq::Error::Io(std::io::Error::other("send failed")))
        });

        assert!(result.is_err());
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn stops_after_one_pre_send_retry() {
        let attempts = Cell::new(0);

        let result: Result<(), _> = send_with_pre_send_retry(|| {
            attempts.set(attempts.get() + 1);
            Err(ureq::Error::ConnectionFailed)
        });

        assert!(result.is_err());
        assert_eq!(attempts.get(), MAX_PRE_SEND_RETRIES + 1);
    }
}
