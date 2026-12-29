// api/src/middleware/auth.rs
//! Authentication middleware for JWT Bearer token validation

use crate::error::AppError;
use crate::state::AppState;
use axum::{
    extract::{Request, State},
    http::{
        HeaderValue, Version,
        header::{CONNECTION, CONTENT_LENGTH, TRANSFER_ENCODING},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use kruxiaflow_oauth::Claims;

/// Extract Bearer token from Authorization header
///
/// Expected format: `Authorization: Bearer <token>`
fn extract_bearer_token(request: &Request) -> Option<String> {
    request
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            // RFC 6750: Bearer token scheme is case-insensitive
            if s.len() > 7 && s[..7].eq_ignore_ascii_case("bearer ") {
                Some(s[7..].to_string())
            } else {
                None
            }
        })
}

/// Authenticate a credential: the one place every enforcement point (the
/// HTTP middleware and the WebSocket handlers) goes through.
///
/// - Credential present: validated by the `AuthenticationService`.
/// - Credential absent: 401 with the caller's guidance message.
///
/// No server setting lets a request in without a valid credential.
pub async fn authenticate_token(
    state: &AppState,
    token: Option<&str>,
    missing_credential_msg: &str,
) -> Result<Claims, AppError> {
    match token {
        Some(token) => state.auth_service.validate_token(token).await.map_err(|e| {
            tracing::warn!("Token validation failed: {:?}", e);
            AppError::Unauthorized(format!("Invalid token: {}", e))
        }),
        None => Err(AppError::Unauthorized(missing_credential_msg.to_string())),
    }
}

/// Whether a request on an HTTP/1 connection carries a body, by its head.
///
/// The middleware refuses a request without reading its body, and the server
/// closes a connection whose request body it has not read. HTTP/2 has no such
/// close: a refused request ends its own stream and no other.
fn leaves_a_body_unread(request: &Request) -> bool {
    let headers = request.headers();
    request.version() <= Version::HTTP_11
        && (headers.contains_key(TRANSFER_ENCODING)
            || headers
                .get(CONTENT_LENGTH)
                .is_some_and(|length| length.as_bytes() != b"0"))
}

/// The answer to a request that is not let in.
///
/// To a request with a body it says that the connection closes. The server
/// closes it either way when the body has not arrived, and a client that is
/// not told keeps the connection and sends its next request on it (its
/// sign-in, as a rule), to no answer.
fn refusal(request: &Request, error: AppError) -> Response {
    let mut response = error.into_response();
    if leaves_a_body_unread(request) {
        response
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// Authentication middleware
///
/// Validates JWT Bearer token and stores claims in request extensions.
///
/// This middleware:
/// - Extracts Bearer token from Authorization header
/// - Validates token signature using cached signing keys
/// - Checks token expiration
/// - Stores validated claims in request extensions
/// - Returns 401 Unauthorized for missing/invalid tokens, with
///   `Connection: close` when the request has a body
///
/// The middleware uses cached JWT signing keys loaded at server startup,
/// ensuring validation overhead is <1ms per request.
pub async fn auth_middleware(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let token = extract_bearer_token(&request);
    let claims = match authenticate_token(
        &state,
        token.as_deref(),
        "Missing or invalid Authorization header. Expected: Authorization: Bearer <token>",
    )
    .await
    {
        Ok(claims) => claims,
        Err(error) => return Ok(refusal(&request, error)),
    };

    // Store validated claims in request extensions for handler access
    request.extensions_mut().insert(ValidatedClaims(claims));

    // Token is valid - proceed to handler
    Ok(next.run(request).await)
}

/// Validated JWT claims extracted from request
///
/// This type is inserted into request extensions by the auth middleware
/// and can be extracted by handlers that need the authenticated subject.
///
/// For MVP, this simply wraps the standard Claims structure. Post-MVP,
/// handlers can use this to access authorization data (scopes, tenant_id, etc.)
#[derive(Debug, Clone)]
pub struct ValidatedClaims(pub Claims);

impl ValidatedClaims {
    /// Get the subject (user_id or client_id) - the authenticated entity
    pub fn subject(&self) -> &str {
        &self.0.sub
    }

    /// Get the full claims for future authorization use
    pub fn claims(&self) -> &Claims {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with(version: Version, headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().version(version).uri("/test");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn a_request_with_a_content_length_leaves_a_body_unread() {
        let request = request_with(Version::HTTP_11, &[("Content-Length", "41")]);
        assert!(leaves_a_body_unread(&request));
    }

    #[test]
    fn a_chunked_request_leaves_a_body_unread() {
        let request = request_with(Version::HTTP_11, &[("Transfer-Encoding", "chunked")]);
        assert!(leaves_a_body_unread(&request));
    }

    #[test]
    fn a_request_without_a_body_leaves_none_unread() {
        assert!(!leaves_a_body_unread(&request_with(Version::HTTP_11, &[])));
        let empty = request_with(Version::HTTP_11, &[("Content-Length", "0")]);
        assert!(!leaves_a_body_unread(&empty));
    }

    #[test]
    fn an_http2_request_closes_no_connection() {
        let request = request_with(Version::HTTP_2, &[("Content-Length", "41")]);
        assert!(!leaves_a_body_unread(&request));
    }

    #[test]
    fn a_refusal_of_a_request_with_a_body_says_the_connection_closes() {
        let request = request_with(Version::HTTP_11, &[("Content-Length", "41")]);
        let response = refusal(&request, AppError::Unauthorized("no".into()));
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers().get(CONNECTION).unwrap(), "close");
    }

    #[test]
    fn a_refusal_of_a_request_without_a_body_says_nothing_of_the_connection() {
        let request = request_with(Version::HTTP_11, &[]);
        let response = refusal(&request, AppError::Unauthorized("no".into()));
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert!(response.headers().get(CONNECTION).is_none());
    }

    #[test]
    fn test_extract_bearer_token_valid() {
        let request = Request::builder()
            .header("Authorization", "Bearer my_token_123")
            .body(axum::body::Body::empty())
            .unwrap();
        let token = extract_bearer_token(&request);
        assert_eq!(token, Some("my_token_123".to_string()));
    }

    #[test]
    fn test_extract_bearer_token_case_insensitive() {
        let request = Request::builder()
            .header("Authorization", "BEARER my_token")
            .body(axum::body::Body::empty())
            .unwrap();
        let token = extract_bearer_token(&request);
        assert_eq!(token, Some("my_token".to_string()));
    }

    #[test]
    fn test_extract_bearer_token_lowercase() {
        let request = Request::builder()
            .header("Authorization", "bearer my_token")
            .body(axum::body::Body::empty())
            .unwrap();
        let token = extract_bearer_token(&request);
        assert_eq!(token, Some("my_token".to_string()));
    }

    #[test]
    fn test_extract_bearer_token_missing_header() {
        let request = Request::builder().body(axum::body::Body::empty()).unwrap();
        let token = extract_bearer_token(&request);
        assert!(token.is_none());
    }

    #[test]
    fn test_extract_bearer_token_wrong_scheme() {
        let request = Request::builder()
            .header("Authorization", "Basic dXNlcjpwYXNz")
            .body(axum::body::Body::empty())
            .unwrap();
        let token = extract_bearer_token(&request);
        assert!(token.is_none());
    }

    #[test]
    fn test_extract_bearer_token_empty_value() {
        let request = Request::builder()
            .header("Authorization", "Bearer ")
            .body(axum::body::Body::empty())
            .unwrap();
        let token = extract_bearer_token(&request);
        // "Bearer " has length 7, check is > 7 so this returns None
        assert!(token.is_none());
    }

    #[test]
    fn test_extract_bearer_token_just_bearer() {
        let request = Request::builder()
            .header("Authorization", "Bearer")
            .body(axum::body::Body::empty())
            .unwrap();
        let token = extract_bearer_token(&request);
        // "Bearer" has length 6, which is not > 7
        assert!(token.is_none());
    }

    #[test]
    fn test_validated_claims_subject() {
        let claims = ValidatedClaims(Claims {
            sub: "user_123".to_string(),
            jti: "jti".to_string(),
            iss: "test".to_string(),
            aud: "test".to_string(),
            exp: 9999999999,
            iat: 1000000000,
        });
        assert_eq!(claims.subject(), "user_123");
    }

    #[test]
    fn test_validated_claims_claims() {
        let claims = ValidatedClaims(Claims {
            sub: "user_123".to_string(),
            jti: "jti_abc".to_string(),
            iss: "issuer".to_string(),
            aud: "audience".to_string(),
            exp: 9999999999,
            iat: 1000000000,
        });
        let inner = claims.claims();
        assert_eq!(inner.sub, "user_123");
        assert_eq!(inner.jti, "jti_abc");
        assert_eq!(inner.iss, "issuer");
        assert_eq!(inner.aud, "audience");
    }

    #[test]
    fn test_validated_claims_clone() {
        let claims = ValidatedClaims(Claims {
            sub: "user".to_string(),
            jti: "jti".to_string(),
            iss: "iss".to_string(),
            aud: "aud".to_string(),
            exp: 9999999999,
            iat: 1000000000,
        });
        let cloned = claims.clone();
        assert_eq!(claims.subject(), cloned.subject());
    }
}
