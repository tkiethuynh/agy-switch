use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::sleep;
use tracing::info;

use crate::config::Config;
use crate::daemon::{collect_status, get_daemon_info, get_rc_status, run_cmd, run_systemctl};
use crate::login::LoginManager;

const INDEX_HTML: &str = include_str!("index.html");

pub struct AppState {
    pub cfg: Config,
    pub daemon_lock: Mutex<()>,
    pub login: Arc<LoginManager>,
}

impl AppState {
    pub fn new(cfg: Config) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            daemon_lock: Mutex::new(()),
            login: Arc::new(LoginManager::new()),
        })
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/index.html", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/healthz", get(healthz_handler))
        .route("/api/login/start", post(login_start_handler))
        .route("/api/login/submit", post(login_submit_handler))
        .route("/api/login/cancel", post(login_cancel_handler))
        .route("/api/daemon/{action}", post(daemon_action_handler))
        .fallback(not_found_handler)
        .layer(middleware::from_fn(log_requests))
        .with_state(state)
}

async fn log_requests(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let res = next.run(req).await;
    info!(target: "agy_switch", "{} {} - {}", method, path, res.status().as_u16());
    res
}

fn json_response(status: StatusCode, payload: Value) -> Response {
    let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    (
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

fn status_from_u16(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn parse_optional_json(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body)
        .map_err(|_| json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid JSON" })))
}

async fn index_handler() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        INDEX_HTML,
    )
        .into_response()
}

async fn status_handler(State(state): State<Arc<AppState>>) -> Response {
    let payload = collect_status(&state.cfg).await;
    json_response(
        StatusCode::OK,
        serde_json::to_value(payload).unwrap_or_else(|_| json!({})),
    )
}

async fn healthz_handler() -> Response {
    json_response(StatusCode::OK, json!({ "ok": true }))
}

async fn login_start_handler(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if let Err(resp) = parse_optional_json(&body) {
        return resp;
    }

    let login = Arc::clone(&state.login);
    let cfg = state.cfg.clone();
    let result = tokio::task::spawn_blocking(move || login.start(&cfg)).await;

    match result {
        Ok(Ok(url)) => json_response(StatusCode::OK, json!({ "ok": true, "url": url })),
        Ok(Err((code, msg))) => json_response(status_from_u16(code), json!({ "error": msg })),
        Err(err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": format!("Internal task error: {err}") }),
        ),
    }
}

#[derive(Deserialize)]
struct SubmitBody {
    #[serde(default)]
    code: String,
}

async fn login_submit_handler(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let val = match parse_optional_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let submit: SubmitBody = match serde_json::from_value(val) {
        Ok(s) => s,
        Err(_) => {
            return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid JSON" }));
        }
    };

    let login = Arc::clone(&state.login);
    let code = submit.code;
    let result = tokio::task::spawn_blocking(move || login.submit(&code)).await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err((code, msg))) => {
            return json_response(status_from_u16(code), json!({ "error": msg }));
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("Internal task error: {err}") }),
            );
        }
    }

    let _guard = state.daemon_lock.lock().await;
    match run_systemctl(
        &["restart", &state.cfg.unit],
        &state.cfg,
        Duration::from_secs(30),
    )
    .await
    {
        Ok(res) if res.code == 0 => {}
        Ok(res) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("Signed in, but failed to restart daemon: {}", res.stderr) }),
            );
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("Signed in, but failed to restart daemon: {err}") }),
            );
        }
    }

    for _ in 0..15 {
        let info = get_daemon_info(&state.cfg).await;
        if info.state == "active" {
            let rc_info = get_rc_status(&state.cfg).await;
            if !rc_info.email.is_empty() {
                break;
            }
        }
        sleep(Duration::from_millis(400)).await;
    }

    let status = collect_status(&state.cfg).await;
    json_response(StatusCode::OK, json!({ "ok": true, "status": status }))
}

async fn login_cancel_handler(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if let Err(resp) = parse_optional_json(&body) {
        return resp;
    }

    let login = Arc::clone(&state.login);
    let _ = tokio::task::spawn_blocking(move || login.close_active()).await;
    json_response(StatusCode::OK, json!({ "ok": true }))
}

async fn daemon_action_handler(
    State(state): State<Arc<AppState>>,
    Path(action): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = parse_optional_json(&body) {
        return resp;
    }

    let _guard = state.daemon_lock.lock().await;

    match action.as_str() {
        "start" | "restart" | "stop" => {
            match run_systemctl(
                &[action.as_str(), &state.cfg.unit],
                &state.cfg,
                Duration::from_secs(30),
            )
            .await
            {
                Ok(res) if res.code == 0 => {}
                Ok(res) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": format!("Failed to {action} daemon: {}", res.stderr) }),
                    );
                }
                Err(err) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": format!("Failed to {action} daemon: {err}") }),
                    );
                }
            }

            let delay_ms = if action == "stop" { 300 } else { 800 };
            sleep(Duration::from_millis(delay_ms)).await;
            let status = collect_status(&state.cfg).await;
            json_response(StatusCode::OK, json!({ "ok": true, "status": status }))
        }
        "logout" => {
            match run_cmd(
                state.cfg.agy_bin.as_os_str(),
                ["logout"],
                &state.cfg,
                Duration::from_secs(15),
            )
            .await
            {
                Ok(res) if res.code == 0 => {}
                Ok(res) => {
                    let detail = if !res.stderr.is_empty() {
                        res.stderr
                    } else {
                        res.stdout
                    };
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": format!("Logout failed: {detail}") }),
                    );
                }
                Err(err) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": format!("Logout failed: {err}") }),
                    );
                }
            }

            let _ = run_systemctl(
                &["stop", &state.cfg.unit],
                &state.cfg,
                Duration::from_secs(30),
            )
            .await;
            let status = collect_status(&state.cfg).await;
            json_response(StatusCode::OK, json!({ "ok": true, "status": status }))
        }
        _ => json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Unknown action: {action}") }),
        ),
    }
}

async fn not_found_handler() -> Response {
    json_response(StatusCode::NOT_FOUND, json!({ "error": "Not found" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BindTarget;
    use axum::body::Body;
    use axum::http::Method;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn test_app() -> Router {
        let cfg = Config {
            bind: BindTarget::Tcp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)),
            agy_bin: PathBuf::from("/nonexistent/agy"),
            unit: "antigravity-cli-daemon.service".to_string(),
            host_label: "test-host".to_string(),
            home_dir: PathBuf::from("/tmp"),
        };
        build_router(AppState::new(cfg))
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(read_json(resp).await, json!({ "ok": true }));
    }

    #[tokio::test]
    async fn index_serves_html() {
        for path in ["/", "/index.html"] {
            let resp = test_app()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8"
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let html = String::from_utf8(body.to_vec()).unwrap();
            assert!(html.contains("<title>AGY Switch</title>"));
            assert!(html.contains("id=\"hostTag\""));
        }
    }

    #[tokio::test]
    async fn invalid_json_returns_400() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/login/submit")
                    .body(Body::from("{not-json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(resp).await, json!({ "error": "Invalid JSON" }));
    }

    #[tokio::test]
    async fn empty_code_returns_400() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/login/submit")
                    .body(Body::from(r#"{"code":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            read_json(resp).await,
            json!({ "error": "Authorization code is required" })
        );
    }

    #[tokio::test]
    async fn expired_session_submit_returns_400() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/login/submit")
                    .body(Body::from(r#"{"code":"abc"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = read_json(resp).await;
        assert!(body["error"].as_str().unwrap().contains("expired"));
    }

    #[tokio::test]
    async fn cancel_returns_ok() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/login/cancel")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(read_json(resp).await, json!({ "ok": true }));
    }

    #[tokio::test]
    async fn unknown_daemon_action_returns_400() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/daemon/bogus")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            read_json(resp).await,
            json!({ "error": "Unknown action: bogus" })
        );
    }

    #[tokio::test]
    async fn unknown_route_returns_404() {
        let resp = test_app()
            .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(read_json(resp).await, json!({ "error": "Not found" }));
    }
}
