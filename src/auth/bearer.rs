//! Bearer sign-in for the mobile app.
//!
//! The browser carries the session JWT in the `sketchflow_session` cookie.
//! The mobile app keeps the same JWT in secure storage and sends it as
//! `Authorization: Bearer <jwt>`. This middleware puts that token in the
//! request's session cookie before `CookieManagerLayer` reads it, so every
//! handler that calls `session::require_current_user` works unchanged, with
//! the same expiry and revocation checks.
//!
//! The MCP routes have bearer tokens of their own (OAuth access tokens), so
//! they are left alone.

use axum::{
    extract::Request,
    http::{header, HeaderMap, HeaderValue},
    middleware::Next,
    response::Response,
};

use super::jwt::SESSION_COOKIE_NAME;

/// Marks a request signed in with a bearer token rather than a browser
/// cookie. A browser can't be made to send it from another site, so routes
/// that guard against cross-site use of the cookie (the collaboration
/// WebSocket's Origin check) can trust it.
#[derive(Clone, Copy, Debug)]
pub struct BearerSession;

/// The header the app sends on sign-in requests to get the session token in
/// the response body instead of a cookie.
pub const CLIENT_HEADER: &str = "x-sketchflow-client";

/// True when the request comes from the mobile app (`x-sketchflow-client: mobile`).
pub fn is_mobile_client(headers: &HeaderMap) -> bool {
    headers
        .get(CLIENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("mobile"))
}

pub async fn bearer_session(mut request: Request, next: Next) -> Response {
    if !uses_own_bearer_tokens(request.uri().path()) {
        if let Some(token) = bearer_token(request.headers()) {
            let cookie = cookie_header_with_session(request.headers(), &token);
            let headers = request.headers_mut();
            headers.remove(header::COOKIE);
            headers.insert(header::COOKIE, cookie);
            request.extensions_mut().insert(BearerSession);
        }
    }
    next.run(request).await
}

/// MCP and its OAuth metadata use bearer tokens that aren't session JWTs.
fn uses_own_bearer_tokens(path: &str) -> bool {
    path == "/api/mcp" || path.starts_with("/api/mcp/") || path.starts_with("/.well-known/")
}

/// The token from `Authorization: Bearer <token>`, if it looks like a JWT.
/// Anything else is ignored rather than copied into the Cookie header.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    let token = token.trim();
    let looks_like_jwt = !token.is_empty()
        && token.len() <= 4096
        && token.split('.').count() == 3
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    (scheme.eq_ignore_ascii_case("bearer") && looks_like_jwt).then(|| token.to_owned())
}

/// The request's cookies with the session cookie set to `token`. Other
/// cookies are kept; any session cookie already there is replaced, so the
/// bearer token always decides who is signed in.
fn cookie_header_with_session(headers: &HeaderMap, token: &str) -> HeaderValue {
    let mut pairs: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            pair.split_once('=')
                .is_none_or(|(name, _)| name.trim() != SESSION_COOKIE_NAME)
        })
        .map(str::to_owned)
        .collect();
    pairs.push(format!("{SESSION_COOKIE_NAME}={token}"));
    HeaderValue::from_str(&pairs.join("; ")).expect("cookie pairs and a JWT are valid header text")
}

#[cfg(test)]
mod tests {
    use super::*;

    const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1In0.c2lnbmF0dXJl";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn reads_a_bearer_jwt_in_any_case() {
        let map = headers(&[("authorization", &format!("bearer {JWT}"))]);
        assert_eq!(bearer_token(&map).as_deref(), Some(JWT));
    }

    #[test]
    fn ignores_other_schemes_and_values_that_are_not_jwts() {
        for value in [
            format!("Basic {JWT}"),
            "Bearer not-a-jwt".to_owned(),
            format!("Bearer {JWT}; other=1"),
            "Bearer ".to_owned(),
        ] {
            let map = headers(&[("authorization", &value)]);
            assert_eq!(bearer_token(&map), None, "{value}");
        }
    }

    #[test]
    fn replaces_the_session_cookie_and_keeps_the_others() {
        let map = headers(&[
            ("cookie", "theme=dark; sketchflow_session=old"),
            ("cookie", "lang=en"),
        ]);
        let cookie = cookie_header_with_session(&map, JWT);
        assert_eq!(
            cookie.to_str().unwrap(),
            format!("theme=dark; lang=en; sketchflow_session={JWT}")
        );
    }

    #[test]
    fn leaves_mcp_routes_alone() {
        assert!(uses_own_bearer_tokens("/api/mcp"));
        assert!(uses_own_bearer_tokens("/api/mcp/oauth/token"));
        assert!(uses_own_bearer_tokens(
            "/.well-known/oauth-authorization-server"
        ));
        assert!(!uses_own_bearer_tokens("/api/mcpx"));
        assert!(!uses_own_bearer_tokens("/api/boards"));
    }

    #[test]
    fn recognises_the_mobile_client_header() {
        assert!(is_mobile_client(&headers(&[(CLIENT_HEADER, "Mobile")])));
        assert!(!is_mobile_client(&headers(&[(CLIENT_HEADER, "web")])));
        assert!(!is_mobile_client(&HeaderMap::new()));
    }
}
