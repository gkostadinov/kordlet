//! The embedded web assets, served at the hub's paths with its file-name and content-type rules.
//!
//! The files are compiled in from a list `build.rs` generates from `hub/` and `web/`, so nothing is read from disk at
//! run time. Paths served:
//!
//! * `/`, `/index.html`, `/hub`, `/hub/`: `hub/index.html`;
//! * `/hub/<name>`: a file of `hub/` whose name matches `[a-z0-9][a-z0-9_.-]{0,80}`, holds no `..` and has one of
//!   the hub's suffixes; anything else under `/hub/` is 404 `Unknown route`;
//! * `/fonts/InterVariable.woff2`, `/fonts/OFL.txt`, `/manifest.webmanifest`, `/sw.js`, `/icon.svg`: the files of
//!   `hub/root/`, the hub's shell at the site root.

use axum::Router;
use axum::extract::Path;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use http::{HeaderValue, StatusCode};

use crate::errors::ApiError;
use crate::state::AppState;

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// The hub UI, relative to the repository.
pub const HUB_ROOT: &str = "hub";

/// The hub's files served at the site root, relative to the repository.
pub const SITE_ROOT: &str = "hub/root";

/// An embedded file by its path relative to the repository.
pub fn file(path: &str) -> Option<&'static [u8]> {
    ASSETS
        .binary_search_by(|(p, _)| (*p).cmp(path))
        .ok()
        .map(|i| ASSETS[i].1)
}

/// The content types of files under `/hub/` (and `/app/`), by suffix.
pub fn hub_content_type(name: &str) -> Option<&'static str> {
    let suffix = name.rfind('.').map(|i| &name[i..])?;
    Some(match suffix {
        ".html" => "text/html; charset=utf-8",
        ".css" => "text/css; charset=utf-8",
        ".js" => "text/javascript; charset=utf-8",
        ".svg" => "image/svg+xml",
        ".json" => "application/json; charset=utf-8",
        ".png" => "image/png",
        _ => return None,
    })
}

fn valid_hub_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 81
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
        && !name.contains("..")
}

/// What a GET of `path` serves: the bytes and content type, or `None` when the path names no servable file
/// (for a path under `/hub/`, the answer is then 404 `Unknown route`; [`is_asset_path`] tells the static paths apart).
pub fn lookup(path: &str) -> Option<(&'static [u8], &'static str)> {
    let fixed = match path {
        "/fonts/InterVariable.woff2" => Some(("fonts/InterVariable.woff2", "font/woff2")),
        "/fonts/OFL.txt" => Some(("fonts/OFL.txt", "text/plain; charset=utf-8")),
        "/manifest.webmanifest" => Some(("manifest.webmanifest", "application/manifest+json")),
        "/sw.js" => Some(("sw.js", "text/javascript; charset=utf-8")),
        "/icon.svg" => Some(("icon.svg", "image/svg+xml")),
        _ => None,
    };
    if let Some((name, kind)) = fixed {
        return file(&format!("{SITE_ROOT}/{name}")).map(|b| (b, kind));
    }
    let name = match path {
        "/" | "/index.html" | "/hub" | "/hub/" => "index.html",
        _ => path.strip_prefix("/hub/")?,
    };
    if !valid_hub_name(name) {
        return None;
    }
    let kind = hub_content_type(name)?;
    file(&format!("{HUB_ROOT}/{name}")).map(|b| (b, kind))
}

/// The directory the v2 mission control is served from, relative to the repository.
pub const WEB_ROOT: &str = "web";

/// The v2 mission control (`BUILD_PLAN` P10-02) under `/app/`: `/app` and `/app/` are `index.html`; `/app/<path>` is a
/// file of `web/` whose path segments match `[a-z0-9][a-z0-9_.-]{0,80}` and whose suffix is one of the hub's. The
/// package files and type declarations are not served.
pub fn lookup_app(path: &str) -> Option<(&'static [u8], &'static str)> {
    let rest = match path {
        "/app" | "/app/" => "index.html",
        _ => path.strip_prefix("/app/")?,
    };
    if !rest.split('/').all(valid_hub_name)
        || rest.ends_with(".d.ts")
        || matches!(rest, "package.json" | "package-lock.json" | "tsconfig.json")
    {
        return None;
    }
    let name = rest.rsplit('/').next().unwrap_or(rest);
    let kind = hub_content_type(name)?;
    file(&format!("{WEB_ROOT}/{rest}")).map(|b| (b, kind))
}

/// Whether `path` is a static path (served without authentication).
pub fn is_asset_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/index.html"
            | "/hub"
            | "/hub/"
            | "/fonts/InterVariable.woff2"
            | "/fonts/OFL.txt"
            | "/manifest.webmanifest"
            | "/sw.js"
            | "/icon.svg"
    ) || path.starts_with("/hub/")
        || path == "/app"
        || path.starts_with("/app/")
}

/// The reply for a static path.
pub fn serve(path: &str) -> Response {
    match lookup(path).or_else(|| lookup_app(path)) {
        Some((bytes, kind)) => {
            let mut response = (StatusCode::OK, bytes).into_response();
            response
                .headers_mut()
                .insert(http::header::CONTENT_TYPE, HeaderValue::from_static(kind));
            response
        }
        None => ApiError::UnknownRoute.into_response(),
    }
}

async fn fixed(uri: http::Uri) -> Response {
    serve(uri.path())
}

async fn hub_file(Path(name): Path<String>) -> Response {
    serve(&format!("/hub/{name}"))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for path in [
        "/",
        "/index.html",
        "/hub",
        "/hub/",
        "/fonts/InterVariable.woff2",
        "/fonts/OFL.txt",
        "/manifest.webmanifest",
        "/sw.js",
        "/icon.svg",
    ] {
        router = router.route(path, get(fixed));
    }
    router
        .route("/hub/{*name}", get(hub_file))
        .route("/app", get(fixed))
        .route("/app/", get(fixed))
        .route("/app/{*path}", get(fixed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_v2_app_is_served_under_app_and_its_package_files_are_not() {
        assert!(is_asset_path("/app/") && is_asset_path("/app/core/store.js"));
        for refused in [
            "/app/../Cargo.toml",
            "/app/package.json",
            "/app/core/types.d.ts",
            "/app/core/Store.js",
        ] {
            assert!(lookup_app(refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn list_is_sorted_and_unique() {
        assert!(ASSETS.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(ASSETS.iter().all(|(p, _)| !p.contains('\\')));
    }

    #[test]
    fn hub_paths_resolve_with_their_types() {
        let (index, kind) = lookup("/").unwrap();
        assert_eq!(kind, "text/html; charset=utf-8");
        assert_eq!(lookup("/hub/").unwrap().0, index);
        assert_eq!(lookup("/hub/index.html").unwrap().0, index);
        assert_eq!(lookup("/hub/app.js").unwrap().1, "text/javascript; charset=utf-8");
        assert_eq!(lookup("/hub/hub.css").unwrap().1, "text/css; charset=utf-8");
        assert_eq!(lookup("/fonts/InterVariable.woff2").unwrap().1, "font/woff2");
        assert_eq!(lookup("/fonts/OFL.txt").unwrap().1, "text/plain; charset=utf-8");
        assert_eq!(lookup("/manifest.webmanifest").unwrap().1, "application/manifest+json");
        assert_eq!(lookup("/sw.js").unwrap().1, "text/javascript; charset=utf-8");
        assert_eq!(lookup("/icon.svg").unwrap().1, "image/svg+xml");
    }

    #[test]
    fn invalid_hub_names_are_unknown() {
        for path in [
            "/hub/../server.py",
            "/hub/App.js",
            "/hub/.hidden.js",
            "/hub/missing.js",
            "/hub/app",
            "/hub/a..js",
            "/hub/sub/app.js",
            "/hub/app.py",
            "/fonts/other.woff2",
            // The shell files live in `hub/root/` and are served only at the site root.
            "/hub/sw.js",
            "/hub/icon.svg",
            "/hub/root/sw.js",
            "/hub/root",
        ] {
            assert!(lookup(path).is_none(), "{path}");
        }
        assert!(valid_hub_name(&format!("a{}", "b".repeat(80))));
        assert!(!valid_hub_name(&format!("a{}", "b".repeat(81))));
    }

    #[test]
    fn asset_paths_are_recognised() {
        assert!(is_asset_path("/"));
        assert!(is_asset_path("/hub/anything"));
        assert!(!is_asset_path("/api/v1/snapshot"));
        assert!(!is_asset_path("/health"));
    }
}
