//! Google Drive HTTP transport helpers: unified status/403/429 classification,
//! Retry-After parsing, sensitive bearer headers, and bounded JSON decoding.
use super::*;

pub(super) fn parse_retry_after(response: &ureq::http::Response<ureq::Body>) -> Option<Duration> {
    let raw = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())?
        .trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let until = DateTime::parse_from_rfc2822(raw).ok()?;
    let now = Utc::now();
    let delta = until.signed_duration_since(now);
    Some(Duration::from_secs(delta.num_seconds().max(0) as u64))
}

// A Drive 403 can mean a single inaccessible file, throttling, or an
// account-wide failure. Only classify an unambiguous API reason. Never
// include the response body in logs or turn an unknown 403 into absence.
pub(super) fn classify_response(
    mut response: ureq::http::Response<ureq::Body>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = parse_retry_after(&response);
    if status.as_u16() == 429 {
        return Err(retry::RateLimited { retry_after }.into());
    }
    if status.as_u16() == 403
        && let Ok(body) = response
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_json::<serde_json::Value>()
        && let Some([error]) = body["error"]["errors"].as_array().map(Vec::as_slice)
    {
        match error["reason"].as_str() {
            Some("insufficientFilePermissions" | "appNotAuthorizedToFile") => {
                return Err(retry::DrivePermissionDenied.into());
            }
            Some("userRateLimitExceeded" | "rateLimitExceeded") => {
                return Err(retry::RateLimited { retry_after }.into());
            }
            _ => (),
        }
    }
    Err(ureq::Error::StatusCode(status.as_u16()).into())
}

pub(super) fn read_response(
    request: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let response = request
        .config()
        .http_status_as_error(false)
        .build()
        .call()?;
    classify_response(response)
}

pub(super) fn send_json_response(
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    body: impl Serialize,
) -> Result<ureq::http::Response<ureq::Body>> {
    let response = request
        .config()
        .http_status_as_error(false)
        .build()
        .send_json(body)?;
    classify_response(response)
}

pub(super) fn send_body_response(
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    body: ureq::SendBody<'_>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let response = request
        .config()
        .http_status_as_error(false)
        .build()
        .send(body)?;
    classify_response(response)
}

pub(super) fn read_json_limited<T: serde::de::DeserializeOwned>(
    mut response: ureq::http::Response<ureq::Body>,
    limit: u64,
) -> Result<T> {
    Ok(response.body_mut().with_config().limit(limit).read_json()?)
}

pub(in crate::engine::remote) fn bearer_header(token: &str) -> Result<HeaderValue> {
    let mut header =
        HeaderValue::from_str(&format!("Bearer {token}")).context("Google 授权令牌格式无效")?;
    header.set_sensitive(true);
    Ok(header)
}
