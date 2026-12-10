use axum::Router;
use axum::response::IntoResponse;
use axum::routing::get;

static FAVICON_ICO_BYTES: &[u8] = include_bytes!("../../../modelrelay-desktop/icons/icon.ico");
static FAVICON_32_PNG_BYTES: &[u8] = include_bytes!("../../../modelrelay-desktop/icons/32x32.png");
static APPLE_TOUCH_ICON_BYTES: &[u8] =
    include_bytes!("../../../modelrelay-desktop/icons/128x128@2x.png");
static ICON_512_PNG_BYTES: &[u8] = include_bytes!("../../../modelrelay-desktop/icons/icon.png");

fn immutable_asset(content_type: &'static str, bytes: &'static [u8]) -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (
                axum::http::header::CACHE_CONTROL,
                "public, max-age=86400, immutable",
            ),
        ],
        bytes,
    )
}

async fn favicon_ico() -> impl IntoResponse {
    immutable_asset("image/x-icon", FAVICON_ICO_BYTES)
}

async fn favicon_32_png() -> impl IntoResponse {
    immutable_asset("image/png", FAVICON_32_PNG_BYTES)
}

async fn apple_touch_icon() -> impl IntoResponse {
    immutable_asset("image/png", APPLE_TOUCH_ICON_BYTES)
}

async fn icon_512_png() -> impl IntoResponse {
    immutable_asset("image/png", ICON_512_PNG_BYTES)
}

/// Shared favicon and brand-icon routes referenced by [`crate::templates::page_shell_full`].
///
/// Generic over router state so the dashboard site can merge them into its own
/// router without duplicating the asset embeds.
pub fn icon_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/favicon.ico", get(favicon_ico))
        .route("/favicon-32.png", get(favicon_32_png))
        .route("/apple-touch-icon.png", get(apple_touch_icon))
        .route("/icon-512.png", get(icon_512_png))
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    use super::icon_routes;

    fn app() -> Router {
        icon_routes()
    }

    #[tokio::test]
    async fn icon_routes_serve_brand_icon_and_favicons() {
        let app = app();

        let cases = [
            (
                "/favicon.ico",
                "image/x-icon",
                &[0x00_u8, 0x00, 0x01, 0x00][..],
            ),
            (
                "/favicon-32.png",
                "image/png",
                &[0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..],
            ),
            (
                "/apple-touch-icon.png",
                "image/png",
                &[0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..],
            ),
            (
                "/icon-512.png",
                "image/png",
                &[0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..],
            ),
        ];

        for (path, expected_ct, expected_magic) in cases {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();

            assert_eq!(resp.status(), StatusCode::OK, "expected 200 OK for {path}");
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_ct),
                "unexpected content-type for {path}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("public, max-age=86400, immutable"),
                "unexpected cache-control for {path}"
            );

            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                bytes.starts_with(expected_magic),
                "{path} body did not start with expected file signature"
            );
        }
    }

    #[tokio::test]
    async fn page_shell_references_served_icon_paths() {
        let app = app();
        let html = crate::templates::page_shell("Test", "/", "<p>body</p>", false);

        for path in [
            "/favicon-32.png",
            "/icon-512.png",
            "/apple-touch-icon.png",
            "/favicon.ico",
        ] {
            assert!(
                html.contains(path),
                "the page shell should reference {path}"
            );
            let asset_resp = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                asset_resp.status(),
                StatusCode::OK,
                "icon_routes must serve {path}, which the page shell references"
            );
        }
    }
}
