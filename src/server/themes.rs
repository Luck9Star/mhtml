//! Built-in and server-registered CSS-only external themes.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeRegError {
    InvalidName(String),
    NotFound(String),
    UnsafeTheme(String),
}

impl fmt::Display for ThemeRegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ThemeRegError::InvalidName(m)
            | ThemeRegError::NotFound(m)
            | ThemeRegError::UnsafeTheme(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ThemeRegError {}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeInfo {
    pub name: String,
    pub source: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
}

struct BuiltinDef {
    name: &'static str,
    description: &'static str,
}

const BUILTIN_DEFS: &[BuiltinDef] = &[
    BuiltinDef {
        name: "enterprise",
        description: "Enterprise light/dark theme (mhtml-server built-in)",
    },
    BuiltinDef {
        name: "auto",
        description: "Follows system light/dark preference (mhtml built-in)",
    },
    BuiltinDef {
        name: "light",
        description: "Default light theme (mhtml built-in)",
    },
    BuiltinDef {
        name: "dark",
        description: "Default dark theme (mhtml built-in)",
    },
    BuiltinDef {
        name: "airmail",
        description: "Airmail editorial theme (mhtml built-in)",
    },
    BuiltinDef {
        name: "majolica",
        description: "Majolica decorative theme (mhtml built-in)",
    },
    BuiltinDef {
        name: "night-market",
        description: "Night market dark theme (mhtml built-in)",
    },
];

/// Validates a theme name against `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`.
pub fn validate_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Debug, Clone)]
pub struct ThemeManager {
    registered_dir: Option<PathBuf>,
}

impl ThemeManager {
    pub fn new(registered_dir: Option<&Path>) -> Result<Self, String> {
        let registered = match registered_dir {
            Some(p) if !p.as_os_str().is_empty() => {
                let abs = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::env::current_dir()
                        .map_err(|e| format!("resolve themes dir: {e}"))?
                        .join(p)
                };
                Some(abs)
            }
            _ => None,
        };
        Ok(Self {
            registered_dir: registered,
        })
    }

    pub fn check_ready(&self) -> Result<(), String> {
        if let Some(dir) = &self.registered_dir {
            fs::read_dir(dir).map_err(|e| format!("registered themes dir unreadable: {e}"))?;
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<ThemeInfo>, String> {
        let mut out: Vec<ThemeInfo> = BUILTIN_DEFS
            .iter()
            .map(|d| ThemeInfo {
                name: d.name.to_string(),
                source: "builtin",
                description: d.description.to_string(),
            })
            .collect();

        let Some(dir) = &self.registered_dir else {
            return Ok(out);
        };
        let entries = fs::read_dir(dir).map_err(|e| format!("read registered themes dir: {e}"))?;
        let mut reg_names = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !validate_name(&name) {
                continue;
            }
            if BUILTIN_DEFS.iter().any(|b| b.name == name) {
                continue;
            }
            if self.validate_registered_theme(&name).is_ok() {
                reg_names.push(name);
            }
        }
        reg_names.sort();
        for name in reg_names {
            out.push(ThemeInfo {
                name,
                source: "registered",
                description: "Server-registered CSS-only theme".to_string(),
            });
        }
        Ok(out)
    }

    /// Resolves a theme name to the value passed to `mhtml --theme`.
    pub fn resolve(&self, name: &str) -> Result<String, ThemeRegError> {
        if !validate_name(name) {
            return Err(ThemeRegError::InvalidName(format!(
                "invalid theme name: {name:?}"
            )));
        }
        if BUILTIN_DEFS.iter().any(|b| b.name == name) {
            return Ok(name.to_string());
        }
        if self.registered_dir.is_none() {
            return Err(ThemeRegError::NotFound(format!(
                "theme not found: {name:?}"
            )));
        }
        let path = self.validate_registered_theme(name)?;
        Ok(path.to_string_lossy().into_owned())
    }

    fn validate_registered_theme(&self, name: &str) -> Result<PathBuf, ThemeRegError> {
        let dir = self
            .registered_dir
            .as_ref()
            .ok_or_else(|| ThemeRegError::NotFound(format!("theme not found: {name:?}")))?;
        let root_real = fs::canonicalize(dir)
            .map_err(|_| ThemeRegError::NotFound(format!("theme not found: {name:?}")))?;
        let candidate = dir.join(name);
        let meta = fs::symlink_metadata(&candidate)
            .map_err(|_| ThemeRegError::NotFound(format!("theme not found: {name:?}")))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ThemeRegError::NotFound(format!(
                "theme not found: {name:?}"
            )));
        }
        let cand_real = fs::canonicalize(&candidate)
            .map_err(|_| ThemeRegError::NotFound(format!("theme not found: {name:?}")))?;
        let rel = cand_real.strip_prefix(&root_real).map_err(|_| {
            ThemeRegError::UnsafeTheme(
                "registered theme directory violates CSS-only safety policy: theme path escapes themes dir".into(),
            )
        })?;
        if rel.as_os_str().is_empty() || rel.components().count() != 1 {
            return Err(ThemeRegError::UnsafeTheme(
                "registered theme directory violates CSS-only safety policy: theme path escapes themes dir".into(),
            ));
        }

        let mut has_style_css = false;
        let entries = fs::read_dir(&cand_real).map_err(|e| {
            ThemeRegError::UnsafeTheme(format!(
                "registered theme directory violates CSS-only safety policy: {e}"
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| {
                ThemeRegError::UnsafeTheme(format!(
                    "registered theme directory violates CSS-only safety policy: {e}"
                ))
            })?;
            let ft = entry.file_type().map_err(|e| {
                ThemeRegError::UnsafeTheme(format!(
                    "registered theme directory violates CSS-only safety policy: {e}"
                ))
            })?;
            let fname = entry.file_name().to_string_lossy().into_owned();
            if ft.is_symlink() {
                return Err(ThemeRegError::UnsafeTheme(format!(
                    "registered theme directory violates CSS-only safety policy: symlinks not allowed in theme {name:?}"
                )));
            }
            if ft.is_dir() {
                return Err(ThemeRegError::UnsafeTheme(format!(
                    "registered theme directory violates CSS-only safety policy: subdirectories not allowed in CSS-only theme {name:?}"
                )));
            }
            if !ft.is_file() {
                return Err(ThemeRegError::UnsafeTheme(format!(
                    "registered theme directory violates CSS-only safety policy: non-regular file in theme {name:?}"
                )));
            }
            let is_css = Path::new(&fname)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("css"));
            if !is_css {
                return Err(ThemeRegError::UnsafeTheme(format!(
                    "registered theme directory violates CSS-only safety policy: only .css files allowed in registered theme {name:?} (found {fname:?})"
                )));
            }
            if fname == "style.css" {
                has_style_css = true;
            }
        }
        if !has_style_css {
            return Err(ThemeRegError::NotFound(format!(
                "theme not found: theme {name:?} missing style.css"
            )));
        }
        Ok(cand_real)
    }
}
