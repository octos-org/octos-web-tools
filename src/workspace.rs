use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use eyre::{Result, WrapErr, bail, eyre};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Resolve the workspace root directory.
///
/// Precedence: explicit `--workspace` CLI flag -> `OCTOS_SESSION_WORKSPACE` env
/// (injected by `octos-harness` for stdio MCP servers) -> `std::env::current_dir()`.
pub fn resolve_workspace(cli_workspace: Option<PathBuf>) -> PathBuf {
    if let Some(p) = cli_workspace {
        return p;
    }
    if let Ok(env_ws) = std::env::var("OCTOS_SESSION_WORKSPACE") {
        let trimmed = env_ws.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir())
}

/// Return true when `raw` is a clean workspace-relative path with no traversal,
/// drive letters, backslashes, or root prefixes.
pub fn is_safe_relative(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.contains(['\\', ':'])
        && Path::new(raw)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Canonicalize `workspace` (creating it if absent) and ensure `rel` resolves
/// strictly inside it, rejecting path traversal and escaping symlinks.
pub fn resolve_dir_inside(workspace: &Path, rel: &str) -> Result<PathBuf> {
    if !is_safe_relative(rel) {
        bail!("path `{rel}` must be a clean workspace-relative path");
    }
    std::fs::create_dir_all(workspace)
        .wrap_err_with(|| format!("create workspace {}", workspace.display()))?;
    let canon_root = workspace
        .canonicalize()
        .wrap_err_with(|| format!("canonicalize workspace {}", workspace.display()))?;
    let target = canon_root.join(rel);
    std::fs::create_dir_all(&target).wrap_err_with(|| format!("create directory `{rel}`"))?;
    let canon_target = target
        .canonicalize()
        .wrap_err_with(|| format!("canonicalize `{rel}`"))?;
    if !canon_target.starts_with(&canon_root) {
        bail!("path `{rel}` escapes workspace");
    }
    Ok(canon_target)
}

/// Resolve an existing directory inside `workspace` without creating it.
pub fn resolve_existing_dir(workspace: &Path, raw: &str) -> Result<PathBuf> {
    let stripped = raw.trim().trim_start_matches("./");
    let canon_root = workspace
        .canonicalize()
        .wrap_err_with(|| format!("canonicalize workspace {}", workspace.display()))?;

    let mut candidates = Vec::new();
    if is_safe_relative(stripped) {
        candidates.push(canon_root.join(stripped));
        if let Some(slug) = Path::new(stripped).file_name().and_then(|n| n.to_str()) {
            candidates.push(canon_root.join("research").join(slug));
        }
    } else {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute() {
            candidates.push(p);
        }
    }

    for candidate in candidates {
        if candidate.is_dir() {
            let canon = candidate.canonicalize()?;
            if canon.starts_with(&canon_root) {
                return Ok(canon);
            }
        }
    }
    bail!("directory `{raw}` not found inside workspace")
}

/// Resolve an existing file inside `workspace`.
pub fn resolve_existing_file(workspace: &Path, rel: &str) -> Result<PathBuf> {
    if !is_safe_relative(rel) {
        bail!("path `{rel}` must be a clean workspace-relative path");
    }
    let canon_root = workspace.canonicalize()?;
    let canon = canon_root
        .join(rel)
        .canonicalize()
        .wrap_err_with(|| format!("file `{rel}` does not exist"))?;
    if !canon.starts_with(&canon_root) || !canon.is_file() {
        bail!("path `{rel}` must be a regular file inside workspace");
    }
    Ok(canon)
}

/// Atomically write `contents` to a workspace-relative path `rel`.
pub fn write_atomic(workspace: &Path, rel: &str, contents: &[u8]) -> Result<PathBuf> {
    if !is_safe_relative(rel) {
        bail!("path `{rel}` must be a clean workspace-relative path");
    }
    std::fs::create_dir_all(workspace)?;
    let canon_root = workspace.canonicalize()?;
    let dest = canon_root.join(rel);
    let parent = dest
        .parent()
        .ok_or_else(|| eyre!("path `{rel}` has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let canon_parent = parent.canonicalize()?;
    if !canon_parent.starts_with(&canon_root) {
        bail!("path `{rel}` escapes workspace");
    }
    let file_name = dest
        .file_name()
        .ok_or_else(|| eyre!("path `{rel}` has no file name"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = canon_parent.join(format!(".owt-{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, contents)?;
    let final_path = canon_parent.join(file_name);
    std::fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}

/// Convert a query string to a filesystem-safe slug (preserving Unicode words).
pub fn slugify(s: &str) -> String {
    let mut slug = String::with_capacity(s.len().min(80));
    for ch in s.chars().take(60) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if ch > '\x7f' && ch.is_alphanumeric() {
            slug.push(ch);
        } else if (ch == ' ' || ch == '-' || ch == '_' || ch == '/') && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "research".to_string()
    } else {
        trimmed
    }
}

/// Short filesystem-safe slug from a URL's hostname.
pub fn host_slug(raw_url: &str) -> String {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| {
                h.strip_prefix("www.")
                    .unwrap_or(h)
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect::<String>()
            })
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_writes_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_safe_relative("../escape.txt"));
        assert!(!is_safe_relative("/etc/passwd"));
        assert!(!is_safe_relative("a\\b"));
        assert!(is_safe_relative("research/topic/report.md"));

        assert!(write_atomic(dir.path(), "../escape.txt", b"bad").is_err());
        let p = write_atomic(dir.path(), "research/test/report.md", b"hello").unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), "hello");
    }

    #[test]
    fn slugify_handles_ascii_and_unicode() {
        assert_eq!(
            slugify("Rust Async Runtime 2026!"),
            "rust-async-runtime-2026"
        );
        assert_eq!(slugify("人工智能 监管"), "人工智能-监管");
        assert_eq!(slugify("   !!!   "), "research");
    }
}
