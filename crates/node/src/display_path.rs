use std::path::Path;

/// Returns the current user's `$HOME` (or `%USERPROFILE%` on Windows) without a trailing slash.
pub(crate) fn current_home_dir() -> Option<String> {
    let raw = std::env::var("HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })?;
    let trimmed = raw.trim_end_matches(['/', '\\']).to_string();
    if trimmed.is_empty() || trimmed == "/" {
        None
    } else {
        Some(trimmed)
    }
}

/// Replaces a leading `home` prefix in `path_str` with `~` on a true path boundary.
pub(crate) fn abbreviate_home_str_with(path_str: &str, home: Option<&str>) -> String {
    let Some(raw_home) = home else {
        return path_str.to_string();
    };
    let home = raw_home.trim_end_matches(['/', '\\']);
    if home.is_empty() || home == "/" {
        return path_str.to_string();
    }
    if path_str == home {
        return "~".to_string();
    }
    if let Some(rest) = path_str.strip_prefix(home) {
        if rest.starts_with('/') || rest.starts_with('\\') {
            return format!("~{rest}");
        }
    }
    path_str.to_string()
}

/// Replaces a leading `$HOME` prefix in `path` with `~` for safe terminal and log output.
pub(crate) fn abbreviate_home_path(path: &Path) -> String {
    let rendered = path.display().to_string();
    let home = current_home_dir();
    abbreviate_home_str_with(&rendered, home.as_deref())
}
