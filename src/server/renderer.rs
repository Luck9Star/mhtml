//! Strict subprocess renderer: spawns the current `mhtml` binary with
//! `--no-config --no-unsafe-html`, enforces concurrency & output caps, and
//! kills the child process on timeout.

use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::cssfilter::{self, CssError};
use super::themes::{ThemeManager, ThemeRegError};

pub const DEFAULT_RENDER_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Default)]
pub struct RenderRequestOptions {
    pub theme: String,
    pub theme_css: String,
    pub toc: bool,
    pub toc_title: String,
    pub lang: String,
    pub mermaid: String,
    pub math: Option<bool>,
    pub highlight: Option<bool>,
    pub enhance: Option<bool>,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenderWarning {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct RenderOutput {
    pub html: Vec<u8>,
    pub warnings: Vec<RenderWarning>,
    pub theme: String,
    pub mhtml_version: String,
    pub mermaid_embedded: bool,
}

#[derive(Debug)]
pub enum RenderError {
    Theme(ThemeRegError),
    Css(CssError),
    Busy,
    Timeout,
    Failed(String),
    Internal(String),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderError::Theme(e) => write!(f, "{e}"),
            RenderError::Css(e) => write!(f, "{e}"),
            RenderError::Busy => write!(f, "render queue full or timed out"),
            RenderError::Timeout => write!(f, "render timed out"),
            RenderError::Failed(m) => write!(f, "mhtml rendering failed: {m}"),
            RenderError::Internal(m) => write!(f, "{m}"),
        }
    }
}

pub struct SubprocessRenderer {
    exe_path: PathBuf,
    mhtml_version: String,
    themes: Arc<ThemeManager>,
    sem: Arc<Semaphore>,
    render_timeout: Duration,
    queue_timeout: Duration,
}

impl SubprocessRenderer {
    pub fn new(
        exe_path: PathBuf,
        mhtml_version: String,
        themes: Arc<ThemeManager>,
        max_concurrent: usize,
        render_timeout: Duration,
        queue_timeout: Duration,
    ) -> Self {
        let conc = max_concurrent.max(1);
        let r_timeout = if render_timeout.is_zero() {
            DEFAULT_RENDER_TIMEOUT
        } else {
            render_timeout
        };
        let q_timeout = if queue_timeout.is_zero() {
            DEFAULT_QUEUE_TIMEOUT
        } else {
            queue_timeout
        };
        Self {
            exe_path,
            mhtml_version,
            themes,
            sem: Arc::new(Semaphore::new(conc)),
            render_timeout: r_timeout,
            queue_timeout: q_timeout,
        }
    }

    pub async fn render(
        &self,
        markdown: Vec<u8>,
        opt: RenderRequestOptions,
    ) -> Result<RenderOutput, RenderError> {
        let theme_name = if opt.theme.is_empty() {
            "auto".to_string()
        } else {
            opt.theme.clone()
        };
        let theme_arg = self
            .themes
            .resolve(&theme_name)
            .map_err(RenderError::Theme)?;

        if !opt.theme_css.is_empty() {
            cssfilter::validate(&opt.theme_css).map_err(RenderError::Css)?;
        }

        let _permit = tokio::time::timeout(self.queue_timeout, self.sem.acquire())
            .await
            .map_err(|_| RenderError::Busy)?
            .map_err(|_| RenderError::Internal("semaphore closed".into()))?;

        let mut args: Vec<String> = vec![
            "-".into(),
            "-".into(),
            "--no-config".into(),
            "--no-unsafe-html".into(),
            "--theme".into(),
            theme_arg,
        ];

        // Keep temp dir alive until the child finishes.
        let _tmp_dir = if !opt.theme_css.is_empty() {
            let td = tempfile::Builder::new()
                .prefix("mhtml-css-")
                .tempdir()
                .map_err(|e| RenderError::Internal(format!("create temp css dir: {e}")))?;
            let css_path = td.path().join("inline.css");
            std::fs::write(&css_path, opt.theme_css.as_bytes())
                .map_err(|e| RenderError::Internal(format!("write temp css file: {e}")))?;
            args.push("--css".into());
            args.push(css_path.to_string_lossy().into_owned());
            Some(td)
        } else {
            None
        };

        if opt.toc {
            args.push("--toc".into());
        }
        if !opt.toc_title.is_empty() {
            args.push("--toc-title".into());
            args.push(opt.toc_title);
        }
        if !opt.lang.is_empty() {
            args.push("--lang".into());
            args.push(opt.lang);
        }
        if opt.mermaid == "false" {
            args.push("--no-mermaid".into());
        }
        if opt.math == Some(false) {
            args.push("--no-math".into());
        }
        if opt.highlight == Some(false) {
            args.push("--no-highlight".into());
        }
        if opt.enhance == Some(false) {
            args.push("--no-enhance".into());
        }
        if !opt.title.is_empty() {
            args.push("--title".into());
            args.push(opt.title);
        }

        let mut cmd = Command::new(&self.exe_path);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| RenderError::Internal(format!("spawn mhtml worker: {e}")))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| RenderError::Internal("worker stdin missing".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RenderError::Internal("worker stdout missing".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RenderError::Internal("worker stderr missing".into()))?;

        let work = async {
            let write_fut = async move {
                let _ = stdin.write_all(&markdown).await;
                let _ = stdin.shutdown().await;
            };
            let read_out_fut = read_limited(stdout, MAX_OUTPUT_BYTES);
            let read_err_fut = read_limited(stderr, MAX_STDERR_BYTES);
            let (_, out_res, err_res) = tokio::join!(write_fut, read_out_fut, read_err_fut);
            let status = child
                .wait()
                .await
                .map_err(|e| RenderError::Internal(format!("wait mhtml worker: {e}")))?;
            Ok::<_, RenderError>((status, out_res, err_res))
        };

        let (status, out_res, err_res) = match tokio::time::timeout(self.render_timeout, work).await
        {
            Ok(res) => res?,
            Err(_) => {
                // `child` is dropped with `kill_on_drop(true)` when `work` is dropped.
                return Err(RenderError::Timeout);
            }
        };

        let (html, out_overflow) =
            out_res.map_err(|e| RenderError::Internal(format!("read worker stdout: {e}")))?;
        let (stderr_bytes, _) =
            err_res.map_err(|e| RenderError::Internal(format!("read worker stderr: {e}")))?;

        if out_overflow {
            return Err(RenderError::Failed(format!(
                "rendered HTML exceeds {MAX_OUTPUT_BYTES} bytes"
            )));
        }

        let stderr_str = String::from_utf8_lossy(&stderr_bytes);
        if !status.success() {
            let msg = stderr_str.trim();
            if msg.is_empty() {
                return Err(RenderError::Failed(format!("exit status {status}")));
            }
            return Err(RenderError::Failed(msg.to_string()));
        }

        let warnings = parse_warnings(&stderr_str);
        let mermaid_embedded =
            contains_bytes(&html, b"Ondine.create") || contains_bytes(&html, b"window.Ondine");

        Ok(RenderOutput {
            html,
            warnings,
            theme: theme_name,
            mhtml_version: self.mhtml_version.clone(),
            mermaid_embedded,
        })
    }
}

async fn read_limited<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut overflow = false;
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if !overflow {
            let remaining = limit.saturating_sub(buf.len());
            if n > remaining {
                buf.extend_from_slice(&chunk[..remaining]);
                overflow = true;
            } else {
                buf.extend_from_slice(&chunk[..n]);
            }
        }
    }
    Ok((buf, overflow))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn parse_warnings(stderr: &str) -> Vec<RenderWarning> {
    let mut out = Vec::new();
    for raw in stderr.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("warning:") else {
            continue;
        };
        let rest = rest.trim_start();
        if let Some(after_line) = rest.strip_prefix("line ")
            && let Some((num_str, msg)) = after_line.split_once(':')
            && let Ok(n) = num_str.trim().parse::<usize>()
        {
            out.push(RenderWarning {
                line: Some(n),
                message: msg.trim().to_string(),
            });
            continue;
        }
        if !rest.is_empty() {
            out.push(RenderWarning {
                line: None,
                message: rest.to_string(),
            });
        }
    }
    out
}
