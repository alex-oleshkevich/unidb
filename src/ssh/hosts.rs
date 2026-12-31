use std::path::{Path, PathBuf};

use crate::files;

const MAX_MEGABYTES: u64 = 1;
const MAX_HOSTS: usize = 500;
const MAX_FILES: usize = 100;

// The names a config gives to hosts, in its order. `ssh` itself has no way to list them
pub fn hosts(config: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut left = MAX_FILES;
    let dir = config.parent().unwrap_or(Path::new("/")).to_path_buf();
    read(config, &dir, &mut left, &mut found);

    found
}

fn read(path: &Path, dir: &Path, left: &mut usize, found: &mut Vec<String>) {
    // Files can include each other
    if *left == 0 {
        return;
    }
    *left -= 1;
    let Ok(bytes) = files::read(path, MAX_MEGABYTES) else {
        return;
    };

    for line in String::from_utf8_lossy(&bytes).lines() {
        let line = line.trim();
        let end = line
            .find(|next: char| next.is_whitespace() || next == '=')
            .unwrap_or(line.len());
        let (keyword, rest) = line.split_at(end);
        let values = rest
            .trim_start_matches(|next: char| next.is_whitespace() || next == '=')
            .split_whitespace()
            .take_while(|value| !value.starts_with('#'))
            .map(|value| value.trim_matches('"'));

        if keyword.eq_ignore_ascii_case("host") {
            for name in values.filter(|name| super::checked_host(name).is_ok()) {
                if found.len() < MAX_HOSTS && !found.iter().any(|other| other == name) {
                    found.push(name.to_string());
                }
            }
        } else if keyword.eq_ignore_ascii_case("include") {
            for pattern in values {
                for path in included(pattern, dir) {
                    read(&path, dir, left, found);
                }
            }
        }
    }
}

fn included(pattern: &str, dir: &Path) -> Vec<PathBuf> {
    let pattern = match pattern.strip_prefix("~/") {
        Some(rest) => dir.parent().unwrap_or(dir).join(rest),
        None => dir.join(pattern),
    };

    pattern
        .to_str()
        .and_then(|pattern| glob::glob(pattern).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .take(MAX_FILES)
        .collect()
}
