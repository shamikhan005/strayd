use axum::{
    body::Body,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "web/dist/"]
#[cfg_attr(any(debug_assertions, test), allow_missing = true)]
struct Assets;

pub async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (file, name) = if let Some(file) = Assets::get(path) {
        (file, path)
    } else if path.starts_with("assets/") {
        return StatusCode::NOT_FOUND.into_response();
    } else if let Some(index) = Assets::get("index.html") {
        (index, "index.html")
    } else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Build the dashboard with npm --prefix web run build, then rebuild strayd.",
        )
            .into_response();
    };
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    (
        [(header::CONTENT_TYPE, mime.as_ref())],
        Body::from(file.data),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fallback_is_only_for_spa_routes() {
        for path in ["/api", "/api/unknown", "/assets/missing.js"] {
            assert_eq!(
                serve(path.parse().unwrap()).await.status(),
                StatusCode::NOT_FOUND
            );
        }
        let page = serve("/fleet".parse().unwrap()).await;
        if Assets::get("index.html").is_some() {
            assert_eq!(page.headers()[header::CONTENT_TYPE], "text/html");
        } else {
            assert_eq!(page.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }
}
