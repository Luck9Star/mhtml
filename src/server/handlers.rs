//! HTTP handlers for `/healthz`, `/readyz`, `/v1/version`, `/v1/themes`,
//! and `/v1/render`, matching mhtml-server v0.1.2 (COMPAT.md).

use std::collections::HashMap;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::cssfilter::{self, CssError};
use super::renderer::{RenderError, RenderRequestOptions};
use super::themes::{self, ThemeRegError};
use super::{API_VERSION, AppState, FieldError, RequestId, problem_response, validate_lang};

const EXTRA_BODY_OVERHEAD: usize = 512 * 1024;

pub async fn handle_not_found() -> Response {
    let mut resp = (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

pub async fn handle_healthz(method: Method, req: Request) -> Response {
    let req_id = get_req_id(&req);
    let path = req.uri().path().to_string();
    if method != Method::GET {
        return method_not_allowed(&path, &req_id, "GET", "only GET is allowed");
    }
    plain_ok()
}

pub async fn handle_readyz(
    State(state): State<AppState>,
    method: Method,
    req: Request,
) -> Response {
    let req_id = get_req_id(&req);
    let path = req.uri().path().to_string();
    if method != Method::GET {
        return method_not_allowed(&path, &req_id, "GET", "only GET is allowed");
    }
    if !state.exe_path.is_file() {
        let mut resp = problem_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Service Unavailable",
            "mhtml binary check failed: executable not found",
            &path,
            &req_id,
            None,
        );
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        return resp;
    }
    if let Err(e) = state.themes.check_ready() {
        let mut resp = problem_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Service Unavailable",
            &format!("themes check failed: {e}"),
            &path,
            &req_id,
            None,
        );
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        return resp;
    }
    plain_ok()
}

pub async fn handle_version(
    State(state): State<AppState>,
    method: Method,
    req: Request,
) -> Response {
    let req_id = get_req_id(&req);
    let path = req.uri().path().to_string();
    if method != Method::GET {
        return method_not_allowed(&path, &req_id, "GET", "only GET is allowed");
    }
    let body = serde_json::json!({
        "api_version": API_VERSION,
        "mhtml_sha256": state.exe_sha256,
        "mhtml_version": state.mhtml_version,
        "server_version": state.server_version,
    });
    json_ok(&body)
}

pub async fn handle_themes(
    State(state): State<AppState>,
    method: Method,
    req: Request,
) -> Response {
    let req_id = get_req_id(&req);
    let path = req.uri().path().to_string();
    if method != Method::GET {
        return method_not_allowed(&path, &req_id, "GET", "only GET is allowed");
    }
    match state.themes.list() {
        Ok(list) => json_ok(&serde_json::json!({ "themes": list })),
        Err(_) => problem_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            "failed to list themes",
            &path,
            &req_id,
            None,
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderOptionsPayload {
    theme: Option<String>,
    theme_css: Option<String>,
    toc: Option<bool>,
    toc_title: Option<String>,
    lang: Option<String>,
    mermaid: Option<String>,
    math: Option<bool>,
    highlight: Option<bool>,
    enhance: Option<bool>,
    title: Option<String>,
    output: Option<String>,
    filename: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderJsonRequest {
    markdown: Option<String>,
    options: Option<RenderOptionsPayload>,
}

#[derive(Debug, Default)]
struct ParsedOptions {
    render: RenderRequestOptions,
    output: String,
    filename: String,
}

struct ParseErr {
    status: StatusCode,
    title: &'static str,
    detail: String,
    errors: Option<Vec<FieldError>>,
}

pub async fn handle_render(State(state): State<AppState>, req: Request) -> Response {
    let req_id = get_req_id(&req);
    let path = req.uri().path().to_string();
    if req.method() != Method::POST {
        return method_not_allowed(&path, &req_id, "POST", "only POST is allowed");
    }

    let ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let media_type = parse_media_type(ct);
    if media_type.is_empty() {
        return problem_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported Media Type",
            "Content-Type must be application/json, multipart/form-data, text/markdown, or text/plain",
            &path,
            &req_id,
            None,
        );
    }

    let query_str = req.uri().query().unwrap_or("");
    let (mut opts, query_errs) = parse_query_options(query_str);
    if !query_errs.is_empty() {
        return problem_response(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "invalid query parameters",
            &path,
            &req_id,
            Some(query_errs),
        );
    }

    let markdown = match media_type.as_str() {
        "application/json" => match parse_json_request(req, &mut opts, state.max_markdown_bytes)
            .await
        {
            Ok(md) => md,
            Err(e) => {
                return problem_response(e.status, e.title, &e.detail, &path, &req_id, e.errors);
            }
        },
        "multipart/form-data" => {
            match parse_multipart_request(req, &mut opts, state.max_markdown_bytes).await {
                Ok(md) => md,
                Err(e) => {
                    return problem_response(
                        e.status, e.title, &e.detail, &path, &req_id, e.errors,
                    );
                }
            }
        }
        "text/markdown" | "text/plain" => {
            match parse_raw_markdown_request(req, state.max_markdown_bytes).await {
                Ok(md) => md,
                Err(e) => {
                    return problem_response(
                        e.status, e.title, &e.detail, &path, &req_id, e.errors,
                    );
                }
            }
        }
        other => {
            return problem_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported Media Type",
                &format!("unsupported Content-Type {other:?}"),
                &path,
                &req_id,
                None,
            );
        }
    };

    if let Err(e) = validate_options(&mut opts) {
        return problem_response(e.status, e.title, &e.detail, &path, &req_id, e.errors);
    }

    if opts.render.lang.is_empty()
        && !state.default_lang.is_empty()
        && !state.default_lang.eq_ignore_ascii_case("auto")
    {
        opts.render.lang = state.default_lang.clone();
    }

    let res = match state.renderer.render(markdown, opts.render).await {
        Ok(r) => r,
        Err(err) => return handle_render_error(err, &path, &req_id),
    };

    if opts.output == "json" {
        let html_str = String::from_utf8_lossy(&res.html);
        let payload = serde_json::json!({
            "html": html_str,
            "warnings": res.warnings,
            "meta": {
                "theme": res.theme,
                "mhtml_version": res.mhtml_version,
                "bytes": res.html.len(),
                "mermaid_embedded": res.mermaid_embedded,
            }
        });
        return json_ok(&payload);
    }

    let mut resp = (StatusCode::OK, res.html).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if !opts.filename.is_empty() {
        let clean = sanitize_filename(&opts.filename);
        let val = format!("attachment; filename=\"{clean}\"");
        if let Ok(hv) = HeaderValue::from_bytes(val.as_bytes()) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
        }
    }
    resp
}

async fn parse_json_request(
    req: Request,
    opts: &mut ParsedOptions,
    max_markdown_bytes: usize,
) -> Result<Vec<u8>, ParseErr> {
    let max_body = max_markdown_bytes + cssfilter::MAX_BYTES + EXTRA_BODY_OVERHEAD;
    let bytes = read_body_limited(req, max_body, "request body exceeds maximum size").await?;
    let mut de = serde_json::Deserializer::from_slice(&bytes);
    let parsed: RenderJsonRequest = match serde::Deserialize::deserialize(&mut de) {
        Ok(v) => v,
        Err(e) => {
            return Err(ParseErr {
                status: StatusCode::BAD_REQUEST,
                title: "Bad Request",
                detail: format!("invalid JSON body: {e}"),
                errors: None,
            });
        }
    };
    if de.end().is_err() {
        return Err(ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: "unexpected trailing data after JSON body".into(),
            errors: None,
        });
    }
    let Some(md) = parsed.markdown else {
        return Err(ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: "missing required field 'markdown'".into(),
            errors: Some(vec![FieldError {
                field: "markdown".into(),
                message: "required".into(),
            }]),
        });
    };
    if md.len() > max_markdown_bytes {
        return Err(ParseErr {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            title: "Payload Too Large",
            detail: format!("markdown exceeds {max_markdown_bytes} bytes"),
            errors: None,
        });
    }
    if let Some(p) = parsed.options {
        apply_options_payload(opts, p);
    }
    Ok(md.into_bytes())
}

async fn parse_multipart_request(
    req: Request,
    opts: &mut ParsedOptions,
    max_markdown_bytes: usize,
) -> Result<Vec<u8>, ParseErr> {
    let max_body = max_markdown_bytes + cssfilter::MAX_BYTES + EXTRA_BODY_OVERHEAD;
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, max_body).await {
        Ok(b) => b,
        Err(_) => {
            return Err(ParseErr {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                title: "Payload Too Large",
                detail: "request body exceeds maximum size".into(),
                errors: None,
            });
        }
    };
    let rebuilt = Request::from_parts(parts, Body::from(bytes));
    let mut mp = Multipart::from_request(rebuilt, &())
        .await
        .map_err(|e| ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: format!("invalid multipart/form-data: {e}"),
            errors: None,
        })?;

    const ALLOWED_VALUES: &[&str] = &[
        "options",
        "theme",
        "theme_css",
        "toc",
        "toc_title",
        "lang",
        "mermaid",
        "math",
        "highlight",
        "enhance",
        "title",
        "output",
        "filename",
    ];
    const ALLOWED_FILES: &[&str] = &["file", "theme_css"];

    let mut unknown_errs: Vec<FieldError> = Vec::new();
    let mut values: HashMap<String, Vec<String>> = HashMap::new();
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut css_file_bytes: Option<Vec<u8>> = None;

    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return Err(ParseErr {
                    status: StatusCode::BAD_REQUEST,
                    title: "Bad Request",
                    detail: format!("invalid multipart/form-data: {e}"),
                    errors: None,
                });
            }
        };
        let name = field.name().unwrap_or("").to_string();
        let is_file = field.file_name().is_some();
        let data = field.bytes().await.map_err(|e| ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: format!("invalid multipart/form-data: {e}"),
            errors: None,
        })?;

        if is_file {
            if !ALLOWED_FILES.contains(&name.as_str()) {
                unknown_errs.push(FieldError {
                    field: name,
                    message: "unknown file field".into(),
                });
                continue;
            }
            if name == "file" && file_bytes.is_none() {
                file_bytes = Some(data.to_vec());
            } else if name == "theme_css" && css_file_bytes.is_none() {
                css_file_bytes = Some(data.to_vec());
            }
        } else {
            if !ALLOWED_VALUES.contains(&name.as_str()) {
                unknown_errs.push(FieldError {
                    field: name,
                    message: "unknown field".into(),
                });
                continue;
            }
            let text = String::from_utf8_lossy(&data).into_owned();
            values.entry(name).or_default().push(text);
        }
    }

    if !unknown_errs.is_empty() {
        return Err(ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: "unknown multipart field(s)".into(),
            errors: Some(unknown_errs),
        });
    }

    let Some(md_bytes) = file_bytes else {
        return Err(ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: "missing required multipart file 'file'".into(),
            errors: Some(vec![FieldError {
                field: "file".into(),
                message: "required".into(),
            }]),
        });
    };
    if md_bytes.len() > max_markdown_bytes {
        return Err(ParseErr {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            title: "Payload Too Large",
            detail: format!("markdown file exceeds {max_markdown_bytes} bytes"),
            errors: None,
        });
    }
    if std::str::from_utf8(&md_bytes).is_err() {
        return Err(ParseErr {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            title: "Unsupported Media Type",
            detail: "markdown file must be valid UTF-8".into(),
            errors: None,
        });
    }

    if let Some(opt_vals) = values.get("options")
        && let Some(raw) = opt_vals.first()
        && !raw.trim().is_empty()
    {
        let p: RenderOptionsPayload = serde_json::from_str(raw).map_err(|e| ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: format!("invalid 'options' JSON field: {e}"),
            errors: Some(vec![FieldError {
                field: "options".into(),
                message: e.to_string(),
            }]),
        })?;
        apply_options_payload(opts, p);
    }

    let errs = apply_string_map(opts, &values);
    if !errs.is_empty() {
        return Err(ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: "invalid form field(s)".into(),
            errors: Some(errs),
        });
    }

    if let Some(css_bytes) = css_file_bytes {
        if css_bytes.len() > cssfilter::MAX_BYTES {
            return Err(ParseErr {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                title: "Payload Too Large",
                detail: format!("theme_css exceeds {} bytes", cssfilter::MAX_BYTES),
                errors: None,
            });
        }
        let css_str = String::from_utf8(css_bytes).map_err(|_| ParseErr {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            title: "Unprocessable Entity",
            detail: "inline CSS violates safety rules: invalid UTF-8".into(),
            errors: Some(vec![FieldError {
                field: "theme_css".into(),
                message: "inline CSS violates safety rules: invalid UTF-8".into(),
            }]),
        })?;
        opts.render.theme_css = css_str;
    } else if let Some(css_vals) = values.get("theme_css")
        && let Some(v) = css_vals.first()
    {
        if v.len() > cssfilter::MAX_BYTES {
            return Err(ParseErr {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                title: "Payload Too Large",
                detail: format!("theme_css exceeds {} bytes", cssfilter::MAX_BYTES),
                errors: None,
            });
        }
        opts.render.theme_css = v.clone();
    }

    Ok(md_bytes)
}

async fn parse_raw_markdown_request(
    req: Request,
    max_markdown_bytes: usize,
) -> Result<Vec<u8>, ParseErr> {
    let bytes = read_body_limited(
        req,
        max_markdown_bytes,
        &format!("markdown body exceeds {max_markdown_bytes} bytes"),
    )
    .await?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err(ParseErr {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            title: "Unsupported Media Type",
            detail: "markdown body must be valid UTF-8".into(),
            errors: None,
        });
    }
    Ok(bytes.to_vec())
}

async fn read_body_limited(
    req: Request,
    limit: usize,
    too_large_msg: &str,
) -> Result<Bytes, ParseErr> {
    axum::body::to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| ParseErr {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            title: "Payload Too Large",
            detail: too_large_msg.to_string(),
            errors: None,
        })
}

fn parse_media_type(ct: &str) -> String {
    let main = ct.split(';').next().unwrap_or("").trim();
    if main.is_empty() || !main.contains('/') {
        return String::new();
    }
    main.to_ascii_lowercase()
}

fn parse_query_options(query: &str) -> (ParsedOptions, Vec<FieldError>) {
    const ALLOWED: &[&str] = &[
        "theme",
        "toc",
        "toc_title",
        "lang",
        "mermaid",
        "math",
        "highlight",
        "enhance",
        "title",
        "output",
        "filename",
    ];
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let mut errs = Vec::new();
    if !query.is_empty() {
        for part in query.split('&') {
            if part.is_empty() {
                continue;
            }
            let (k_raw, v_raw) = match part.split_once('=') {
                Some((k, v)) => (k, v),
                None => (part, ""),
            };
            let k = percent_decode_form(k_raw);
            let v = percent_decode_form(v_raw);
            if !ALLOWED.contains(&k.as_str()) {
                errs.push(FieldError {
                    field: k,
                    message: "unknown query parameter".into(),
                });
                continue;
            }
            map.entry(k).or_default().push(v);
        }
    }
    let mut opts = ParsedOptions::default();
    if !errs.is_empty() {
        return (opts, errs);
    }
    let apply_errs = apply_string_map(&mut opts, &map);
    (opts, apply_errs)
}

fn percent_decode_form(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Go `strconv.ParseBool` semantics.
fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn apply_string_map(opts: &mut ParsedOptions, m: &HashMap<String, Vec<String>>) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let get = |k: &str| m.get(k).and_then(|v| v.first()).map(String::as_str);

    if let Some(v) = get("theme") {
        opts.render.theme = v.to_string();
    }
    if let Some(v) = get("toc") {
        match parse_go_bool(v) {
            Some(b) => opts.render.toc = b,
            None => errs.push(FieldError {
                field: "toc".into(),
                message: "must be boolean".into(),
            }),
        }
    }
    if let Some(v) = get("toc_title") {
        opts.render.toc_title = v.to_string();
    }
    if let Some(v) = get("lang") {
        opts.render.lang = v.to_string();
    }
    if let Some(v) = get("mermaid") {
        opts.render.mermaid = v.to_string();
    }
    if let Some(v) = get("math") {
        match parse_go_bool(v) {
            Some(b) => opts.render.math = Some(b),
            None => errs.push(FieldError {
                field: "math".into(),
                message: "must be boolean".into(),
            }),
        }
    }
    if let Some(v) = get("highlight") {
        match parse_go_bool(v) {
            Some(b) => opts.render.highlight = Some(b),
            None => errs.push(FieldError {
                field: "highlight".into(),
                message: "must be boolean".into(),
            }),
        }
    }
    if let Some(v) = get("enhance") {
        match parse_go_bool(v) {
            Some(b) => opts.render.enhance = Some(b),
            None => errs.push(FieldError {
                field: "enhance".into(),
                message: "must be boolean".into(),
            }),
        }
    }
    if let Some(v) = get("title") {
        opts.render.title = v.to_string();
    }
    if let Some(v) = get("output") {
        opts.output = v.to_string();
    }
    if let Some(v) = get("filename") {
        opts.filename = v.to_string();
    }
    errs
}

fn apply_options_payload(opts: &mut ParsedOptions, p: RenderOptionsPayload) {
    if let Some(v) = p.theme {
        opts.render.theme = v;
    }
    if let Some(v) = p.theme_css {
        opts.render.theme_css = v;
    }
    if let Some(v) = p.toc {
        opts.render.toc = v;
    }
    if let Some(v) = p.toc_title {
        opts.render.toc_title = v;
    }
    if let Some(v) = p.lang {
        opts.render.lang = v;
    }
    if let Some(v) = p.mermaid {
        opts.render.mermaid = v;
    }
    if let Some(v) = p.math {
        opts.render.math = Some(v);
    }
    if let Some(v) = p.highlight {
        opts.render.highlight = Some(v);
    }
    if let Some(v) = p.enhance {
        opts.render.enhance = Some(v);
    }
    if let Some(v) = p.title {
        opts.render.title = v;
    }
    if let Some(v) = p.output {
        opts.output = v;
    }
    if let Some(v) = p.filename {
        opts.filename = v;
    }
}

fn validate_options(opts: &mut ParsedOptions) -> Result<(), ParseErr> {
    if opts.output.is_empty() {
        opts.output = "html".to_string();
    }
    if opts.render.mermaid.is_empty() {
        opts.render.mermaid = "auto".to_string();
    }

    let mut bad_req = Vec::new();
    if opts.output != "html" && opts.output != "json" {
        bad_req.push(FieldError {
            field: "output".into(),
            message: "must be 'html' or 'json'".into(),
        });
    }
    if !matches!(opts.render.mermaid.as_str(), "auto" | "true" | "false") {
        bad_req.push(FieldError {
            field: "mermaid".into(),
            message: "must be 'auto', 'true', or 'false'".into(),
        });
    }
    if opts.render.toc_title.chars().count() > 100 {
        bad_req.push(FieldError {
            field: "toc_title".into(),
            message: "max length is 100".into(),
        });
    }
    if opts.render.title.chars().count() > 300 {
        bad_req.push(FieldError {
            field: "title".into(),
            message: "max length is 300".into(),
        });
    }
    if !opts.filename.is_empty()
        && (opts.filename.chars().count() > 200
            || opts
                .filename
                .chars()
                .any(|c| matches!(c, '/' | '\\' | '\r' | '\n' | '\0')))
    {
        bad_req.push(FieldError {
            field: "filename".into(),
            message: "invalid filename".into(),
        });
    }
    if !bad_req.is_empty() {
        return Err(ParseErr {
            status: StatusCode::BAD_REQUEST,
            title: "Bad Request",
            detail: "invalid option value(s)".into(),
            errors: Some(bad_req),
        });
    }

    if !opts.render.theme_css.is_empty()
        && let Err(e) = cssfilter::validate(&opts.render.theme_css)
    {
        let (status, title) = match &e {
            CssError::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"),
            CssError::Forbidden(_) => (StatusCode::UNPROCESSABLE_ENTITY, "Unprocessable Entity"),
        };
        let msg = e.to_string();
        return Err(ParseErr {
            status,
            title,
            detail: msg.clone(),
            errors: Some(vec![FieldError {
                field: "theme_css".into(),
                message: msg,
            }]),
        });
    }

    let mut unproc = Vec::new();
    if !opts.render.theme.is_empty() && !themes::validate_name(&opts.render.theme) {
        unproc.push(FieldError {
            field: "theme".into(),
            message: "must match ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$".into(),
        });
    }
    if !opts.render.lang.is_empty() && !validate_lang(&opts.render.lang) {
        unproc.push(FieldError {
            field: "lang".into(),
            message: "invalid BCP-47 language tag".into(),
        });
    }
    if !unproc.is_empty() {
        return Err(ParseErr {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            title: "Unprocessable Entity",
            detail: "semantic validation failed".into(),
            errors: Some(unproc),
        });
    }
    Ok(())
}

fn handle_render_error(err: RenderError, path: &str, req_id: &str) -> Response {
    match err {
        RenderError::Theme(
            e @ (ThemeRegError::InvalidName(_)
            | ThemeRegError::NotFound(_)
            | ThemeRegError::UnsafeTheme(_)),
        ) => {
            let msg = e.to_string();
            problem_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Unprocessable Entity",
                &msg,
                path,
                req_id,
                Some(vec![FieldError {
                    field: "theme".into(),
                    message: msg.clone(),
                }]),
            )
        }
        RenderError::Css(CssError::TooLarge(m)) => problem_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Payload Too Large",
            &m,
            path,
            req_id,
            Some(vec![FieldError {
                field: "theme_css".into(),
                message: m.clone(),
            }]),
        ),
        RenderError::Css(CssError::Forbidden(m)) => problem_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unprocessable Entity",
            &m,
            path,
            req_id,
            Some(vec![FieldError {
                field: "theme_css".into(),
                message: m.clone(),
            }]),
        ),
        RenderError::Busy => {
            let mut resp = problem_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Service Unavailable",
                "render concurrency limit reached; retry later",
                path,
                req_id,
                None,
            );
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
            resp
        }
        RenderError::Timeout => problem_response(
            StatusCode::GATEWAY_TIMEOUT,
            "Gateway Timeout",
            "rendering timed out",
            path,
            req_id,
            None,
        ),
        RenderError::Failed(_) => problem_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unprocessable Entity",
            &err.to_string(),
            path,
            req_id,
            None,
        ),
        RenderError::Internal(m) => {
            eprintln!("error: request_id={req_id} internal rendering error: {m}");
            problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "internal rendering error",
                path,
                req_id,
                None,
            )
        }
    }
}

fn sanitize_filename(name: &str) -> String {
    name.trim().replace('"', "")
}

fn get_req_id(req: &Request) -> String {
    req.extensions()
        .get::<RequestId>()
        .map(|r| r.0.clone())
        .unwrap_or_default()
}

fn method_not_allowed(path: &str, req_id: &str, allow: &'static str, detail: &str) -> Response {
    let mut resp = problem_response(
        StatusCode::METHOD_NOT_ALLOWED,
        "Method Not Allowed",
        detail,
        path,
        req_id,
        None,
    );
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    resp
}

fn plain_ok() -> Response {
    let mut resp = (StatusCode::OK, "ok").into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

fn json_ok(val: &serde_json::Value) -> Response {
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}
