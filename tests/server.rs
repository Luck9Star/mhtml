//! Integration tests for `mhtml serve` HTTP API compatibility.
#![cfg(feature = "server")]

use std::path::PathBuf;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use mhtml::server::{DEFAULT_MAX_MARKDOWN_BYTES, ServerConfig, build_router};
use tower::ServiceExt;

fn test_config(auth_token: &str, rate_limit_rps: f64, render_timeout: Duration) -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".into(),
        themes_dir: None,
        auth_token: auth_token.into(),
        default_lang: "auto".into(),
        max_concurrent: 4,
        render_timeout,
        queue_timeout: Duration::from_secs(5),
        max_markdown_bytes: DEFAULT_MAX_MARKDOWN_BYTES,
        rate_limit_rps,
        rate_limit_burst: 2,
        server_version: "0.8.0-l9s.1".into(),
        mhtml_version: "0.8.0".into(),
        exe_path: PathBuf::from(env!("CARGO_BIN_EXE_mhtml")),
    }
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 32 * 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn health_meta_and_404_405() {
    let app = build_router(test_config("", 0.0, Duration::from_secs(15))).unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("x-request-id").is_some());
    assert_eq!(body_string(resp).await, "ok");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(resp.headers().get(header::ALLOW).unwrap(), "GET");

    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_string(resp).await, "404 page not found\n");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/themes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let txt = body_string(resp).await;
    assert!(txt.contains("\"enterprise\""));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["api_version"], "v1");
    assert_eq!(v["mhtml_version"], "0.8.0");
    assert_eq!(v["server_version"], "0.8.0-l9s.1");
    assert_eq!(v["mhtml_sha256"].as_str().unwrap().len(), 64);
}

#[tokio::test]
async fn render_json_text_and_auth_and_ratelimit() {
    let app = build_router(test_config("secret-tok", 0.5, Duration::from_secs(15))).unwrap();

    // Missing token -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render")
                .header(header::CONTENT_TYPE, "text/markdown")
                .body(Body::from("# Hi"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
        "Bearer realm=\"mhtml-server\""
    );

    // JSON render with enterprise + zh-CN + filename
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render")
                .header(header::AUTHORIZATION, "Bearer secret-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-request-id", "req.test-1")
                .body(Body::from(
                    r##"{"markdown":"# 标题\n\n| A | B |\n|---|---|\n| 1 | 2 |","options":{"theme":"enterprise","lang":"zh-CN","filename":"out.html"}}"##,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("x-request-id").unwrap(), "req.test-1");
    assert_eq!(
        resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"out.html\""
    );
    let html = body_string(resp).await;
    assert!(html.contains("lang=\"zh-CN\""));
    assert!(html.contains("导出 CSV"));

    // JSON output wrapper
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render?output=json&theme=dark")
                .header(header::AUTHORIZATION, "Bearer secret-tok")
                .header(header::CONTENT_TYPE, "text/markdown; charset=utf-8")
                .body(Body::from("# Hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["meta"]["theme"], "dark");
    assert_eq!(v["meta"]["mermaid_embedded"], false);

    // 3rd request hits burst=2 rate limit -> 429
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render")
                .header(header::AUTHORIZATION, "Bearer secret-tok")
                .header(header::CONTENT_TYPE, "text/markdown")
                .body(Body::from("# 3"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "1");
}

#[tokio::test]
async fn css_filter_and_validation_errors() {
    let app = build_router(test_config("", 0.0, Duration::from_secs(15))).unwrap();

    // Unsafe CSS -> 422
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"markdown":"hi","options":{"theme_css":"@import url(x.css);"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Unknown JSON field -> 400
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"markdown":"hi","extra":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

const MP_BOUNDARY: &str = "----MhtmlTestBoundary";

/// Builds a multipart/form-data body whose `file` part holds exactly `size` bytes.
fn multipart_file_body(size: usize) -> Vec<u8> {
    let mut body = format!(
        "--{MP_BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"doc.md\"\r\nContent-Type: text/markdown\r\n\r\n"
    )
    .into_bytes();
    // Short plain lines keep rendering cheap for multi-MiB inputs.
    let line = b"aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa\n\n";
    let mut remaining = size;
    while remaining > 0 {
        let take = line.len().min(remaining);
        body.extend_from_slice(&line[..take]);
        remaining -= take;
    }
    body.extend_from_slice(format!("\r\n--{MP_BOUNDARY}--\r\n").as_bytes());
    body
}

async fn post_multipart(app: &axum::Router, body: Vec<u8>) -> (StatusCode, String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/render")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={MP_BOUNDARY}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    (status, ct, body_string(resp).await)
}

fn assert_problem_413(status: StatusCode, ct: &str, body: &str, detail: &str) {
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(ct.starts_with("application/problem+json"), "{ct}");
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["status"], 413);
    assert_eq!(v["title"], "Payload Too Large");
    assert_eq!(v["detail"], detail);
}

// The multipart markdown limit applies to the `file` part itself, as in
// mhtml-server v0.1.2: a file of exactly max_markdown_bytes is accepted even
// though the whole request (boundaries and headers) is larger.
#[tokio::test]
async fn multipart_file_at_default_limit_is_accepted() {
    let app = build_router(test_config("", 0.0, Duration::from_secs(60))).unwrap();
    let (status, _, body) =
        post_multipart(&app, multipart_file_body(DEFAULT_MAX_MARKDOWN_BYTES)).await;
    assert_eq!(status, StatusCode::OK, "{}", &body[..body.len().min(300)]);
}

#[tokio::test]
async fn multipart_file_one_byte_over_default_limit_is_413() {
    let app = build_router(test_config("", 0.0, Duration::from_secs(60))).unwrap();
    let (status, ct, body) =
        post_multipart(&app, multipart_file_body(DEFAULT_MAX_MARKDOWN_BYTES + 1)).await;
    assert_problem_413(
        status,
        &ct,
        &body,
        &format!("markdown file exceeds {DEFAULT_MAX_MARKDOWN_BYTES} bytes"),
    );
}

#[tokio::test]
async fn multipart_respects_raised_limit() {
    let mut cfg = test_config("", 0.0, Duration::from_secs(60));
    cfg.max_markdown_bytes = 4 * 1024 * 1024;
    let app = build_router(cfg).unwrap();

    let (status, _, body) = post_multipart(&app, multipart_file_body(3 * 1024 * 1024)).await;
    assert_eq!(status, StatusCode::OK, "{}", &body[..body.len().min(300)]);

    let (status, _, body) = post_multipart(&app, multipart_file_body(4 * 1024 * 1024)).await;
    assert_eq!(status, StatusCode::OK, "{}", &body[..body.len().min(300)]);

    let (status, ct, body) = post_multipart(&app, multipart_file_body(4 * 1024 * 1024 + 1)).await;
    assert_problem_413(status, &ct, &body, "markdown file exceeds 4194304 bytes");
}

#[tokio::test]
async fn multipart_whole_body_over_total_limit_is_413() {
    let app = build_router(test_config("", 0.0, Duration::from_secs(60))).unwrap();
    // Total body cap = max_markdown_bytes + 256 KiB CSS + 512 KiB overhead.
    let too_big = DEFAULT_MAX_MARKDOWN_BYTES + 256 * 1024 + 512 * 1024 + 1;
    let (status, ct, body) = post_multipart(&app, multipart_file_body(too_big)).await;
    assert_problem_413(status, &ct, &body, "request body exceeds maximum size");
}
