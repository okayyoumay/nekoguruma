//! The browser UI files of `[ui] dir` (ADR-566): read into memory once at start and served from
//! there, so that no request reaches the file system (`crates/server/docs/ngr-server.md`, "The UI
//! files").

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;

use crate::problem::Problem;

/// The most the files of a UI directory may hold together.
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// The Content-Security-Policy of every answer to a UI path: scripts, styles, images, fonts and
/// connections from the server's own origin only, and no framing (ADR-566).
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                   font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; \
                   frame-ancestors 'none'";

/// The file served for `/` and for a path that ends in `/`.
const INDEX: &str = "index.html";

/// Why the UI directory was refused at start.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("cannot read the UI directory {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the UI directory {} is not a directory", path.display())]
    NotADirectory { path: PathBuf },
    #[error("the UI directory holds {}, which is neither a regular file nor a directory", path.display())]
    NotRegular { path: PathBuf },
    #[error(
        "the UI directory holds {}, whose name is not UTF-8 or cannot be a URL path segment \
         (no spaces, control characters, `\\`, `?`, `#` or `%`)",
        path.display()
    )]
    Name { path: PathBuf },
    #[error("the UI directory {} has no index.html", path.display())]
    NoIndex { path: PathBuf },
    #[error("the files of the UI directory {} hold more than {limit} bytes", path.display())]
    TooLarge { path: PathBuf, limit: u64 },
}

#[derive(Clone)]
struct File {
    content_type: &'static str,
    body: Bytes,
}

/// The files of one UI directory, keyed by their path below it with `/` between the segments.
pub struct UiFiles {
    files: HashMap<String, File>,
}

impl std::fmt::Debug for UiFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiFiles")
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl UiFiles {
    /// Reads every file below `dir`. `dir` itself may be a link to a directory; a link below it
    /// is refused, as is anything else that is neither a regular file nor a directory.
    pub fn load(dir: &Path) -> Result<UiFiles, UiError> {
        UiFiles::load_within(dir, MAX_TOTAL_BYTES)
    }

    fn load_within(dir: &Path, limit: u64) -> Result<UiFiles, UiError> {
        let read_error = |path: &Path| {
            let path = path.to_owned();
            move |source| UiError::Read { path, source }
        };
        if !std::fs::metadata(dir).map_err(read_error(dir))?.is_dir() {
            return Err(UiError::NotADirectory {
                path: dir.to_owned(),
            });
        }
        let mut files = HashMap::new();
        let mut total = 0u64;
        // The directories still to read, each with the URL prefix of its entries.
        let mut pending = vec![(dir.to_owned(), String::new())];
        while let Some((directory, prefix)) = pending.pop() {
            for entry in std::fs::read_dir(&directory).map_err(read_error(&directory))? {
                let entry = entry.map_err(read_error(&directory))?;
                let path = entry.path();
                // The entry's own type: a link is not followed.
                let kind = entry.file_type().map_err(read_error(&path))?;
                if !kind.is_dir() && !kind.is_file() {
                    return Err(UiError::NotRegular { path });
                }
                let name = entry.file_name();
                let Some(name) = name.to_str().filter(|name| is_clean_segment(name)) else {
                    return Err(UiError::Name { path });
                };
                let key = format!("{prefix}{name}");
                if kind.is_dir() {
                    pending.push((path, format!("{key}/")));
                    continue;
                }
                let mut body = Vec::new();
                // One byte past what is left shows that the limit is passed, without reading
                // the whole of a large file.
                std::fs::File::open(&path)
                    .and_then(|file| file.take(limit - total + 1).read_to_end(&mut body))
                    .map_err(read_error(&path))?;
                total += body.len() as u64;
                if total > limit {
                    return Err(UiError::TooLarge {
                        path: dir.to_owned(),
                        limit,
                    });
                }
                let content_type = content_type(name);
                files.insert(
                    key,
                    File {
                        content_type,
                        body: body.into(),
                    },
                );
            }
        }
        if !files.contains_key(INDEX) {
            return Err(UiError::NoIndex {
                path: dir.to_owned(),
            });
        }
        Ok(UiFiles { files })
    }

    /// The file a decoded request path names: `/` and a path ending in `/` name that
    /// directory's `index.html`.
    fn find(&self, path: &str) -> Option<&File> {
        let key = path.strip_prefix('/')?;
        if key.is_empty() || key.ends_with('/') {
            self.files.get(&format!("{key}{INDEX}"))
        } else {
            self.files.get(key)
        }
    }

    /// Answers a request whose path no route serves. A path under `/api` is the API's and gets
    /// the API's 404; every other answer carries the UI's security headers.
    pub(crate) fn respond(&self, method: &Method, uri: &Uri) -> Response {
        let Some(path) = decode(uri.path()) else {
            return secured(not_found());
        };
        if path == "/api" || path.starts_with("/api/") {
            return not_found();
        }
        if method != Method::GET && method != Method::HEAD {
            let mut response =
                Problem::new(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed").into_response();
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return secured(response);
        }
        let Some(file) = self.find(&path) else {
            return secured(not_found());
        };
        let body = if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(file.body.clone())
        };
        let mut response = Response::new(body);
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(file.content_type),
        );
        headers.insert(header::CONTENT_LENGTH, file.body.len().into());
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        secured(response)
    }
}

/// The API's answer to a path that nothing serves.
pub(crate) fn not_found() -> Response {
    Problem::new(StatusCode::NOT_FOUND, "Not found").into_response()
}

fn secured(mut response: Response) -> Response {
    const HEADERS: [(HeaderName, &str); 3] = [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    let headers = response.headers_mut();
    for (name, value) in HEADERS {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// The percent-decoded request path, or `None` when it is not UTF-8 or holds a `..` segment, a
/// backslash or a NUL.
fn decode(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    let decoded = percent_decode_str(path).decode_utf8().ok()?;
    let refused = decoded.contains(['\\', '\0']) || decoded.split('/').any(|s| s == "..");
    (!refused).then_some(decoded)
}

/// Whether a file name can stand as one segment of a URL path as it is read.
fn is_clean_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "/\\?#%".contains(c))
}

fn content_type(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::{AppState, Hasher, Hub, InstructionKey, OperatorSessions, Sessions};

    const PAGE: &[u8] = b"<!doctype html><title>ui</title>";

    fn ui_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), PAGE).unwrap();
        std::fs::create_dir_all(dir.path().join("assets/sub")).unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "export{}").unwrap();
        std::fs::write(dir.path().join("assets/sub/index.html"), "sub").unwrap();
        dir
    }

    /// The server's router, guard included, with the UI of `dir` (or none). Its pool never
    /// connects.
    fn app(dir: Option<&Path>) -> Router {
        let pool = sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        crate::router(AppState {
            port: 8080,
            pool,
            instruction_key: Arc::new(InstructionKey::from_signer(Arc::new(
                shared_crypto::SigningKey::generate().unwrap(),
            ))),
            sessions: Sessions::new(),
            hub: Hub::new(),
            operator_sessions: OperatorSessions::new(),
            hasher: Hasher::new(),
            uploads: crate::uploads::Backend::default(),
            completions: crate::uploads::Completions::default(),
            ui: dir.map(|dir| Arc::new(UiFiles::load(dir).unwrap())),
        })
    }

    async fn send(app: &Router, method: &str, path: &str) -> (Response, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "127.0.0.1:8080")
            .body(Body::empty())
            .unwrap();
        let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec();
        (Response::from_parts(parts, Body::empty()), body)
    }

    fn value<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap())
    }

    fn assert_ui_headers(response: &Response, what: &str) {
        let csp = value(response, "content-security-policy").expect(what);
        for directive in [
            "default-src 'none'",
            "script-src 'self'",
            "frame-ancestors 'none'",
        ] {
            assert!(csp.contains(directive), "{what}: {csp}");
        }
        assert!(!csp.contains("unsafe-"), "{what}: {csp}");
        assert_eq!(
            value(response, "x-content-type-options"),
            Some("nosniff"),
            "{what}"
        );
        assert_eq!(
            value(response, "referrer-policy"),
            Some("no-referrer"),
            "{what}"
        );
    }

    #[tokio::test]
    async fn files_are_served_with_their_types_and_the_security_headers() {
        let dir = ui_dir();
        let app = app(Some(dir.path()));
        for (path, content_type, body) in [
            ("/", "text/html; charset=utf-8", PAGE),
            ("/index.html", "text/html; charset=utf-8", PAGE),
            ("/?q=1", "text/html; charset=utf-8", PAGE),
            (
                "/assets/app.js",
                "text/javascript; charset=utf-8",
                b"export{}",
            ),
            (
                "/assets/%61pp.js",
                "text/javascript; charset=utf-8",
                b"export{}",
            ),
            ("/assets/sub/", "text/html; charset=utf-8", b"sub"),
        ] {
            let (response, got) = send(&app, "GET", path).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                value(&response, "content-type"),
                Some(content_type),
                "{path}"
            );
            assert_eq!(
                value(&response, "cache-control"),
                Some("no-cache"),
                "{path}"
            );
            assert_eq!(got, body, "{path}");
            assert_ui_headers(&response, path);
        }
    }

    #[tokio::test]
    async fn head_has_the_length_and_no_body() {
        let dir = ui_dir();
        let (response, body) = send(&app(Some(dir.path())), "HEAD", "/").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            value(&response, "content-length"),
            Some(PAGE.len().to_string().as_str())
        );
        assert!(body.is_empty());
        assert_ui_headers(&response, "HEAD /");
    }

    #[tokio::test]
    async fn a_path_that_names_no_file_is_a_404_problem() {
        let dir = ui_dir();
        std::fs::write(dir.path().join("secret"), "in the directory").unwrap();
        let app = app(Some(dir.path()));
        for path in [
            "/missing",
            "/assets",
            "/assets/",
            "//index.html",
            "/assets/../secret",
            "/assets/%2e%2e/secret",
            "/assets%2f..%2fsecret",
            "/..%5csecret",
            "/assets%5capp.js",
            "/index.html%00",
            "/%ff",
        ] {
            let (response, body) = send(&app, "GET", path).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(
                value(&response, "content-type"),
                Some("application/problem+json"),
                "{path}"
            );
            assert!(!body.windows(9).any(|w| w == b"directory"), "{path}");
            assert_ui_headers(&response, path);
        }
    }

    #[tokio::test]
    async fn another_method_on_a_ui_path_is_405() {
        let dir = ui_dir();
        let app = app(Some(dir.path()));
        for (method, path) in [("POST", "/"), ("DELETE", "/assets/app.js"), ("PUT", "/no")] {
            let (response, _) = send(&app, method, path).await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
            assert_eq!(value(&response, "allow"), Some("GET, HEAD"), "{path}");
            assert_ui_headers(&response, path);
        }
    }

    #[tokio::test]
    async fn the_api_is_unaffected_by_the_ui() {
        let dir = ui_dir();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        std::fs::write(dir.path().join("api/x"), "not served").unwrap();
        let app = app(Some(dir.path()));
        for (method, path) in [
            ("GET", "/api/v1/unknown"),
            ("POST", "/api/v1/unknown"),
            ("GET", "/api/x"),
            ("GET", "/%61pi/x"),
            ("GET", "/api"),
        ] {
            let (response, _) = send(&app, method, path).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(value(&response, "content-security-policy"), None, "{path}");
        }
        let (response, _) = send(&app, "DELETE", "/api/v1/login").await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(value(&response, "allow"), Some("POST"));
        assert_eq!(value(&response, "x-content-type-options"), Some("nosniff"));
    }

    #[tokio::test]
    async fn without_a_ui_directory_every_other_path_is_the_404() {
        let app = app(None);
        for (method, path) in [("GET", "/"), ("POST", "/"), ("GET", "/index.html")] {
            let (response, _) = send(&app, method, path).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(value(&response, "content-security-policy"), None, "{path}");
        }
    }

    #[tokio::test]
    async fn the_guard_covers_ui_paths() {
        let dir = ui_dir();
        let app = app(Some(dir.path()));
        for (host, status) in [
            ("localhost:8080", StatusCode::TEMPORARY_REDIRECT),
            ("evil.example:8080", StatusCode::MISDIRECTED_REQUEST),
        ] {
            let request = Request::builder()
                .uri("/")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{host}");
        }
    }

    #[test]
    fn a_missing_path_and_a_file_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let error = UiFiles::load(&missing).unwrap_err();
        assert!(matches!(error, UiError::Read { .. }), "{error}");
        assert!(error.to_string().contains("missing"), "{error}");
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(matches!(
            UiFiles::load(&file),
            Err(UiError::NotADirectory { .. })
        ));
    }

    #[test]
    fn a_directory_without_a_top_index_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/index.html"), "x").unwrap();
        assert!(matches!(
            UiFiles::load(dir.path()),
            Err(UiError::NoIndex { .. })
        ));
    }

    #[test]
    fn a_name_that_is_no_url_segment_is_refused() {
        for name in ["a b.js", "a%41.js", "a#.js"] {
            let dir = ui_dir();
            std::fs::write(dir.path().join(name), "x").unwrap();
            let error = UiFiles::load(dir.path()).unwrap_err();
            assert!(matches!(error, UiError::Name { .. }), "{name}: {error}");
        }
    }

    #[test]
    fn files_over_the_limit_together_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "12345").unwrap();
        std::fs::write(dir.path().join("a"), "12345").unwrap();
        UiFiles::load_within(dir.path(), 10).unwrap();
        for limit in [9, 4, 0] {
            assert!(
                matches!(
                    UiFiles::load_within(dir.path(), limit),
                    Err(UiError::TooLarge { .. })
                ),
                "{limit}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_or_another_special_entry_is_refused() {
        let dir = ui_dir();
        std::os::unix::fs::symlink("index.html", dir.path().join("link")).unwrap();
        let error = UiFiles::load(dir.path()).unwrap_err();
        assert!(matches!(error, UiError::NotRegular { .. }), "{error}");
        assert!(error.to_string().contains("link"), "{error}");

        let dir = ui_dir();
        let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("s")).unwrap();
        assert!(matches!(
            UiFiles::load(dir.path()),
            Err(UiError::NotRegular { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStringExt;
        let dir = ui_dir();
        let name = std::ffi::OsString::from_vec(vec![b'a', 0xff]);
        // Some file systems refuse such a name themselves, and then there is nothing to check.
        if std::fs::write(dir.path().join(name), "x").is_ok() {
            assert!(matches!(
                UiFiles::load(dir.path()),
                Err(UiError::Name { .. })
            ));
        }
    }
}
