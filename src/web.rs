use axum::{
    http::{header, HeaderName, StatusCode},
    response::{IntoResponse, Response},
};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const QUERY_JS: &str = include_str!("../web/query.js");
const STYLE_CSS: &str = include_str!("../web/style.css");

fn static_asset(content_type: &'static str, body: &'static str) -> Response {
    let headers: [(HeaderName, &'static str); 3] = [
        (header::CONTENT_TYPE, content_type),
        (header::CACHE_CONTROL, "no-cache"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'self'"),
    ];
    (StatusCode::OK, headers, body).into_response()
}

pub async fn index() -> Response {
    static_asset("text/html; charset=utf-8", INDEX_HTML)
}

pub async fn app_js() -> Response {
    static_asset("text/javascript; charset=utf-8", APP_JS)
}

pub async fn query_js() -> Response {
    static_asset("text/javascript; charset=utf-8", QUERY_JS)
}

pub async fn style_css() -> Response {
    static_asset("text/css; charset=utf-8", STYLE_CSS)
}
