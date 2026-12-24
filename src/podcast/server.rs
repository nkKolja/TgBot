//! The HTTP side of the feeds. Listens on localhost only; Tailscale Funnel (or
//! any reverse proxy) makes it reachable for podcast apps.

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use tracing::{error, info};

use super::store::Folder;
use super::Podcasts;

pub fn router(podcasts: Arc<Podcasts>) -> Router {
    Router::new()
        .route("/{secret}/feed.xml", get(feed))
        .route("/{secret}/media/{file}", get(media))
        .with_state(podcasts)
}

pub async fn serve(podcasts: Arc<Podcasts>, port: u16) {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => listener,
        Err(e) => {
            error!("Podcast server could not listen on 127.0.0.1:{port}: {e}");
            return;
        }
    };
    info!("Podcast server listening on 127.0.0.1:{port}");
    if let Err(e) = axum::serve(listener, router(podcasts)).await {
        error!("Podcast server stopped: {e}");
    }
}

fn folder<'a>(podcasts: &'a Podcasts, secret: &str) -> Option<&'a Arc<Folder>> {
    podcasts.folders().find(|f| f.is_opened() && f.has_secret(secret))
}

async fn feed(State(podcasts): State<Arc<Podcasts>>, Path(secret): Path<String>, req: Request) -> Response {
    match folder(&podcasts, &secret) {
        Some(folder) => send(&folder.feed_path(), "application/rss+xml; charset=utf-8", req).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn media(
    State(podcasts): State<Arc<Podcasts>>,
    Path((secret, file)): Path<(String, String)>,
    req: Request,
) -> Response {
    let Some(folder) = folder(&podcasts, &secret) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Only exact names from episodes.json get through, which also rules out
    // "../" and the bot's own files.
    let Some(path) = folder.listed_file(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = if file.ends_with(".jpg") { "image/jpeg" } else { "audio/mp4" };
    send(&path, mime, req).await
}

/// ServeFile takes care of byte ranges, HEAD and If-Modified-Since.
async fn send(path: &FsPath, mime: &'static str, req: Request<Body>) -> Response {
    let mut response = match ServeFile::new(path).oneshot(req).await {
        Ok(response) => response.into_response(),
        Err(never) => match never {},
    };
    // Its own guess for .m4a is audio/m4a, which would contradict the feed.
    if response.status().is_success() {
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::super::store::tests::{add, episode};
    use super::*;
    use crate::podcast::tests::podcasts;
    use tempfile::TempDir;

    struct Reply {
        status: StatusCode,
        headers: axum::http::HeaderMap,
        body: String,
    }

    async fn get(podcasts: &Arc<Podcasts>, path: &str, range: Option<&str>) -> Reply {
        let mut req = Request::builder().uri(path);
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        let res = router(podcasts.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    #[tokio::test]
    async fn only_listed_files_behind_the_right_secret_are_served() {
        let tmp = TempDir::new().unwrap();
        let podcasts = podcasts(tmp.path(), &[(1, "Kolja"), (2, "Milica")]);
        let mut roots = Vec::new();
        for (folder, id) in podcasts.folders().zip(["a", "b"]) {
            add(folder, episode(id, 0)).await;
            std::fs::write(folder.dir().join("unlisted.m4a"), "x").unwrap();
            let url = folder.feed_url().await.unwrap();
            let secret = url.rsplit('/').nth(1).unwrap().to_string();
            // The first folder in iteration order is not necessarily user 1.
            roots.push((format!("/{secret}"), id));
        }

        for (root, id) in &roots {
            let feed = get(&podcasts, &format!("{root}/feed.xml"), None).await;
            assert_eq!(feed.status, StatusCode::OK);
            assert_eq!(feed.headers[header::CONTENT_TYPE], "application/rss+xml; charset=utf-8");
            assert!(feed.body.contains(&format!("youtube:{id}")));

            // Exactly the URL the feed advertises.
            let channel = rss::Channel::read_from(feed.body.as_bytes()).unwrap();
            let item = &channel.items()[0];
            let audio = item.enclosure().unwrap().url().strip_prefix("https://h.ts.net").unwrap();
            let full = get(&podcasts, audio, None).await;
            assert_eq!((full.status, full.body.as_str()), (StatusCode::OK, "0123456789"));
            assert_eq!(full.headers[header::CONTENT_TYPE], "audio/mp4");
            assert_eq!(full.headers[header::ACCEPT_RANGES], "bytes");

            let part = get(&podcasts, audio, Some("bytes=2-4")).await;
            assert_eq!((part.status, part.body.as_str()), (StatusCode::PARTIAL_CONTENT, "234"));
            assert_eq!(part.headers[header::CONTENT_RANGE], "bytes 2-4/10");
            assert_eq!(part.headers[header::CONTENT_TYPE], "audio/mp4");

            let cover = item.itunes_ext().unwrap().image().unwrap().strip_prefix("https://h.ts.net").unwrap();
            let cover = get(&podcasts, cover, None).await;
            assert_eq!(cover.headers[header::CONTENT_TYPE], "image/jpeg");

            for path in [
                "/media/unlisted.m4a",
                "/media/episodes.json",
                "/media/.feed-secret",
                "/media/feed.xml",
                "/media/../.feed-secret",
                "/media/..%2F.feed-secret",
                "/media/%2e%2e%2f%2e%2e%2fetc%2fpasswd",
                "/media/%2Fetc%2Fpasswd",
                "/media/",
                "/media",
                "/",
                "",
            ] {
                let reply = get(&podcasts, &format!("{root}{path}"), None).await;
                assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
            }
        }

        // A valid file under someone else's or an unknown secret.
        let (root, _) = &roots[0];
        let other = get(&podcasts, &format!("{root}/media/{}", "%D0%95%D0%BF%D0%B8%D0%B7%D0%BE%D0%B4%D0%B0%20%26%20%5Bb%5D.m4a"), None).await;
        assert_eq!(other.status, StatusCode::NOT_FOUND);
        for path in ["/", "/feed.xml", "/wrong/feed.xml", "/wrong/media/x.m4a", "//feed.xml"] {
            assert_eq!(get(&podcasts, path, None).await.status, StatusCode::NOT_FOUND, "{path}");
        }
    }
}
