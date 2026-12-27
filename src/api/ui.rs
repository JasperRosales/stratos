//! The dashboard: three static files compiled into the binary.

use crate::error::ApiError;
use axum::extract::Path;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::hash::{DefaultHasher, Hash, Hasher};

/// Only our own files, no inline scripts, and no framing by other sites.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                   img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Browsers get the dashboard; everything else keeps getting the JSON index.
pub async fn home(headers: HeaderMap) -> Response {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let mut res = if accept.contains("text/html") {
        serve(&headers, "text/html; charset=utf-8", include_str!("../ui/index.html"))
    } else {
        super::index().await
    };
    res.headers_mut().insert(header::VARY, header::HeaderValue::from_static("accept"));
    res
}

pub async fn asset(Path(file): Path<String>, headers: HeaderMap) -> Response {
    match file.as_str() {
        "app.css" => serve(&headers, "text/css; charset=utf-8", include_str!("../ui/app.css")),
        "app.js" => serve(&headers, "text/javascript; charset=utf-8", include_str!("../ui/app.js")),
        _ => ApiError::not_found("no such file").into_response(),
    }
}

fn serve(request: &HeaderMap, content_type: &'static str, body: &'static str) -> Response {
    let mut hash = DefaultHasher::new();
    body.hash(&mut hash);
    let etag = format!("\"{:x}\"", hash.finish());
    let headers = [
        (header::CONTENT_TYPE, content_type.to_string()),
        (header::CACHE_CONTROL, "no-cache".to_string()), // revalidate, so an upgraded server is picked up
        (header::CONTENT_SECURITY_POLICY, CSP.to_string()),
        (header::REFERRER_POLICY, "no-referrer".to_string()),
        (header::ETAG, etag.clone()),
    ];
    if request.get(header::IF_NONE_MATCH).is_some_and(|v| v.as_bytes() == etag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    (headers, body).into_response()
}
