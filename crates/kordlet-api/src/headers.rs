//! v1's security headers (`swarmhub/server.py:46-58`), set on every reply that does not already carry them.

use axum::response::Response;
use http::{HeaderMap, HeaderName, HeaderValue};

/// v1's content security policy.
pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; \
img-src 'self' data: blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

/// The headers v1 writes on every reply, in its order.
pub fn security_headers() -> [(HeaderName, HeaderValue); 4] {
    [
        (http::header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (http::header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
        (http::header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP)),
    ]
}

/// Adds the security headers a handler did not set itself.
pub fn apply(headers: &mut HeaderMap) {
    for (name, value) in security_headers() {
        if !headers.contains_key(&name) {
            headers.insert(name, value);
        }
    }
}

/// The response layer: `axum::middleware::map_response(headers::secure)`.
pub async fn secure(mut response: Response) -> Response {
    apply(response.headers_mut());
    response
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_header_is_added_once_and_existing_ones_are_kept() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::CACHE_CONTROL, HeaderValue::from_static("max-age=60"));
        apply(&mut headers);
        assert_eq!(headers["cache-control"], "max-age=60");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        assert!(
            headers["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        apply(&mut headers);
        assert_eq!(headers.get_all("x-content-type-options").iter().count(), 1);
    }

    #[test]
    fn csp_is_v1s_exact_text() {
        assert_eq!(
            CSP,
            "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data: blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
        );
    }
}
