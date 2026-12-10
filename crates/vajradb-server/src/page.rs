//! The web page for browsing tags and their trends (docs/user/web.md): an HTML page, its
//! JavaScript and its stylesheet, built into the binary. They hold no data, so they are served
//! without a token: the page asks the user for one and sends it with each API request it makes
//! (see docs/design.md, Security).

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;

/// Only the page's own files run in it, and it is never framed: the token it holds stays with it.
const POLICY: &str =
    "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// The page at `/`, its files under `/ui/`.
pub fn router() -> Router {
    Router::new()
        .route(
            "/",
            get(|| file("text/html; charset=utf-8", include_str!("page/index.html"))),
        )
        .route(
            "/ui/app.js",
            get(|| {
                file(
                    "text/javascript; charset=utf-8",
                    include_str!("page/app.js"),
                )
            }),
        )
        .route(
            "/ui/style.css",
            get(|| file("text/css; charset=utf-8", include_str!("page/style.css"))),
        )
}

async fn file(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_SECURITY_POLICY, POLICY),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
}
