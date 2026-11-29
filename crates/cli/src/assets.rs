//! The dashboard, built into the program so a release is one file. A build made without it (a development build)
//! serves `dashboard.assets_path` from disk instead.
use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};

#[derive(rust_embed::Embed)]
#[folder = "../../dashboard/dist"]
#[allow_missing = true]
struct Dashboard;

/// Whether this build carries the dashboard. In a debug build rust-embed reads the folder at run time, so this is
/// also true there once the dashboard has been built.
pub fn embedded() -> bool {
    Dashboard::get("index.html").is_some()
}

/// Whether an `Accept-Encoding` header admits `coding` (absent, or with a q-value other than zero).
fn accepts(accept: &str, coding: &str) -> bool {
    accept.split(',').any(|part| {
        let mut it = part.split(';');
        let name = it.next().unwrap_or("").trim();
        if !name.eq_ignore_ascii_case(coding) {
            return false;
        }
        !it.any(|p| {
            let p = p.trim();
            p.strip_prefix("q=")
                .is_some_and(|q| q.trim().parse::<f32>().is_ok_and(|q| q <= 0.0))
        })
    })
}

/// The build writes `.br` and `.gz` copies of the larger files next to them (dashboard/vite.config.ts). The smallest
/// copy the browser accepts is sent as is, so the files are compressed once at build time rather than on every request.
fn pick(name: &str, accept: &str) -> Option<(rust_embed::EmbeddedFile, &'static str)> {
    [("br", ".br"), ("gzip", ".gz")]
        .into_iter()
        .filter(|(coding, _)| accepts(accept, coding))
        .find_map(|(coding, ext)| Dashboard::get(&format!("{name}{ext}")).map(|f| (f, coding)))
}

/// One dashboard file, or index.html for any path the single-page app routes itself.
pub async fn serve(headers: HeaderMap, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let (file, name) = match Dashboard::get(path).filter(|_| !path.is_empty()) {
        Some(f) => (f, path),
        None => match Dashboard::get("index.html") {
            Some(f) => (f, "index.html"),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    "This build has no dashboard. Build it with `npm run build` in dashboard/.",
                )
                    .into_response();
            }
        },
    };
    let mime = file.metadata.mimetype().to_owned();
    let accept = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (body, coding) = match pick(name, accept) {
        Some((f, coding)) => (f.data, Some(coding)),
        None => (file.data, None),
    };
    // Hashed asset names never change content, so they can be kept; index.html must be fetched fresh after an update.
    let cache = if name.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut res = Response::new(Body::from(body.into_owned()));
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    if let Some(coding) = coding {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::accepts;

    #[test]
    fn accept_encoding_is_read_with_q_values() {
        assert!(accepts("gzip, deflate, br, zstd", "br"));
        assert!(accepts("gzip, deflate, br", "gzip"));
        assert!(accepts("BR;q=0.5", "br"));
        assert!(!accepts("gzip, deflate", "br"));
        assert!(!accepts("br;q=0, gzip", "br"));
        assert!(!accepts("br; q=0.0", "br"));
        assert!(!accepts("", "gzip"));
        assert!(!accepts("brotli", "br"));
    }
}
