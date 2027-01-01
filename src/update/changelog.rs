use std::cmp::Ordering;

use super::{
    CURRENT_VERSION, SemVer, UpdateChannel, UpdateInfo,
    http::{UrlPolicy, http_get_with_accept},
    trim_version_prefix,
};

const MAX_API_BYTES: usize = 512 * 1024;
const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/nushydude/lightpad/releases?per_page=20";
const GITHUB_COMPARE_BASE: &str = "https://github.com/nushydude/lightpad/compare";
const GITHUB_COMPARE_API_BASE: &str = "https://api.github.com/repos/nushydude/lightpad/compare";
const GITHUB_ACCEPT_HEADER: &str = "Accept: application/vnd.github+json\r\n";
pub(super) const NO_RELEASE_NOTES: &str = "No release notes available for this version.";

pub(super) fn compare_web_url(from_version: &str, to_version: &str) -> String {
    let from = trim_version_prefix(from_version);
    let to = trim_version_prefix(to_version);
    format!("{GITHUB_COMPARE_BASE}/v{from}...v{to}")
}

pub(super) fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_bracket) = rest.find('[') {
        let after_bracket = &rest[open_bracket + 1..];
        let Some(mid) = after_bracket.find("](") else {
            out.push_str(&rest[..open_bracket + 1]);
            rest = after_bracket;
            continue;
        };
        let label = &after_bracket[..mid];
        if label.contains('[') || label.contains(']') {
            out.push_str(&rest[..open_bracket + 1]);
            rest = after_bracket;
            continue;
        }
        let after_mid = &after_bracket[mid + 2..];
        let Some(close_paren) = after_mid.find(')') else {
            out.push_str(&rest[..open_bracket + 1]);
            rest = after_bracket;
            continue;
        };
        out.push_str(&rest[..open_bracket]);
        out.push_str(label);
        rest = &after_mid[close_paren + 1..];
    }
    out.push_str(rest);
    out
}

fn strip_paired_marker(input: &str, marker: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(marker) {
        let after_start = &rest[start + marker.len()..];
        let Some(end) = after_start.find(marker) else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        out.push_str(&after_start[..end]);
        rest = &after_start[end + marker.len()..];
    }
    out.push_str(rest);
    out
}

fn strip_inline_markdown(input: &str) -> String {
    let no_links = strip_markdown_links(input);
    let no_bold_star = strip_paired_marker(&no_links, "**");
    let no_bold_under = strip_paired_marker(&no_bold_star, "__");
    strip_paired_marker(&no_bold_under, "`")
}

/// Converts GitHub release-note Markdown into clean, readable plain text for the
/// native update dialog while dropping redundant `Full Changelog` footer links.
pub fn format_markdown_notes(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;

    for raw_line in normalized.lines() {
        let trimmed_end = raw_line.trim_end();
        let trimmed = trimmed_end.trim_start();
        if trimmed.is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
            continue;
        }

        let lower_plain = strip_inline_markdown(trimmed).to_ascii_lowercase();
        if lower_plain.starts_with("full changelog:") {
            continue;
        }

        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with([' ', '\t']) {
            let heading = strip_inline_markdown(trimmed[hashes..].trim());
            if heading.is_empty() || heading.eq_ignore_ascii_case("What's Changed") {
                continue;
            }
            if !lines.is_empty() && !prev_blank {
                lines.push(String::new());
            }
            lines.push(heading);
            prev_blank = false;
            continue;
        }

        let indent = &trimmed_end[..trimmed_end.len() - trimmed.len()];
        let formatted_line = if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let item = strip_inline_markdown(rest.trim());
            if item.is_empty() {
                continue;
            }
            format!("{indent}• {item}")
        } else {
            let plain = strip_inline_markdown(trimmed);
            if plain.is_empty() {
                continue;
            }
            format!("{indent}{plain}")
        };
        lines.push(formatted_line);
        prev_blank = false;
    }

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn capitalize_first(input: &str) -> String {
    let mut chars = input.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out: String = first.to_uppercase().collect();
    out.push_str(chars.as_str());
    out
}

fn strip_trailing_version_tag(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(open) = trimmed.rfind(" (v") {
        if trimmed.ends_with(')') {
            let inner = &trimmed[open + 2..trimmed.len() - 1];
            if SemVer::parse(inner).is_ok() {
                return trimmed[..open].trim_end();
            }
        }
    }
    trimmed
}

fn format_commit_subject(subject: &str) -> Option<String> {
    let first_line = subject.lines().next().unwrap_or("").trim();
    if first_line.is_empty()
        || first_line.starts_with("Merge pull request")
        || first_line.starts_with("Merge branch")
    {
        return None;
    }
    let clean = strip_trailing_version_tag(first_line);
    if let Some((prefix, rest)) = clean.split_once(':') {
        let prefix = prefix.trim().strip_suffix('!').unwrap_or(prefix.trim());
        let (kind, scope) = match prefix.split_once('(') {
            Some((k, s)) if s.ends_with(')') => (k.trim(), Some(s[..s.len() - 1].trim())),
            _ => (prefix, None),
        };
        if !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_alphabetic()) {
            let desc = capitalize_first(rest.trim());
            if desc.is_empty() {
                return None;
            }
            return Some(match scope {
                Some(s) if !s.is_empty() => format!("• {s}: {desc}"),
                _ => format!("• {desc}"),
            });
        }
    }
    let desc = capitalize_first(clean);
    (!desc.is_empty()).then(|| format!("• {desc}"))
}

fn parse_compare_commits(compare_json: &[u8]) -> Vec<String> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(compare_json) else {
        return Vec::new();
    };
    let Some(commits) = val.get("commits").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    commits
        .iter()
        .rev()
        .filter_map(|entry| entry.pointer("/commit/message").and_then(|v| v.as_str()))
        .filter_map(format_commit_subject)
        .collect()
}

pub(super) fn build_combined_changelog(
    current_version: &str,
    target: &UpdateInfo,
    releases_json: Option<&[u8]>,
    compare_json: Option<&[u8]>,
) -> (String, bool) {
    let cur = SemVer::parse(current_version).ok();
    let tgt = SemVer::parse(&target.version).ok();

    let mut matched: Vec<(SemVer, String, String)> = Vec::new();
    let mut has_empty_release = false;

    if let (Some(cur), Some(tgt), Some(bytes)) = (cur, tgt, releases_json) {
        if let Ok(serde_json::Value::Array(items)) =
            serde_json::from_slice::<serde_json::Value>(bytes)
        {
            for item in items {
                if item.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let is_pre = item
                    .get("prerelease")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if target.channel == UpdateChannel::Stable && is_pre {
                    continue;
                }
                let Some(tag) = item.get("tag_name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Ok(ver) = SemVer::parse(tag) else {
                    continue;
                };
                if ver.cmp_precedence(&cur) == Ordering::Greater
                    && ver.cmp_precedence(&tgt) != Ordering::Greater
                {
                    let ver_label = trim_version_prefix(tag).to_owned();
                    let body = item.get("body").and_then(|v| v.as_str()).unwrap_or("");
                    let formatted = format_markdown_notes(body);
                    if formatted.is_empty() {
                        has_empty_release = true;
                    }
                    matched.push((ver, ver_label, formatted));
                }
            }
        }
    }

    matched.sort_by(|a, b| b.0.cmp_precedence(&a.0));

    let non_empty: Vec<&(SemVer, String, String)> = matched
        .iter()
        .filter(|(_, _, body)| !body.is_empty())
        .collect();

    let needs_compare = matched.is_empty() || has_empty_release;
    if needs_compare {
        let commits = compare_json.map(parse_compare_commits).unwrap_or_default();
        if !commits.is_empty() {
            if non_empty.is_empty() {
                return (commits.join("\n"), needs_compare);
            }
            let mut parts: Vec<String> = non_empty
                .iter()
                .map(|(_, ver, body)| format!("v{ver}\n{body}"))
                .collect();
            parts.push(format!(
                "Changes since v{current_version}\n{}",
                commits.join("\n")
            ));
            return (parts.join("\n\n"), needs_compare);
        }
    }

    if !non_empty.is_empty() {
        let rendered = if non_empty.len() == 1 {
            non_empty[0].2.clone()
        } else {
            non_empty
                .iter()
                .map(|(_, ver, body)| format!("v{ver}\n{body}"))
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        return (rendered, needs_compare);
    }

    let fallback = format_markdown_notes(&target.notes);
    let text = if fallback.is_empty() {
        NO_RELEASE_NOTES.to_owned()
    } else {
        fallback
    };
    (text, needs_compare)
}

pub(super) fn enrich_update_changelog(info: &mut UpdateInfo) {
    info.compare_url = compare_web_url(CURRENT_VERSION, &info.version);
    let releases = http_get_with_accept(
        GITHUB_RELEASES_API,
        MAX_API_BYTES,
        Some(GITHUB_ACCEPT_HEADER),
        UrlPolicy::AnyHttps,
    )
    .ok();
    let (changelog, needs_compare) =
        build_combined_changelog(CURRENT_VERSION, info, releases.as_deref(), None);
    info.changelog = if releases.is_none() || needs_compare {
        let url = format!(
            "{GITHUB_COMPARE_API_BASE}/v{}...v{}",
            trim_version_prefix(CURRENT_VERSION),
            trim_version_prefix(&info.version),
        );
        let compare = http_get_with_accept(
            &url,
            MAX_API_BYTES,
            Some(GITHUB_ACCEPT_HEADER),
            UrlPolicy::AnyHttps,
        )
        .ok();
        if compare.is_some() {
            build_combined_changelog(
                CURRENT_VERSION,
                info,
                releases.as_deref(),
                compare.as_deref(),
            )
            .0
        } else {
            changelog
        }
    } else {
        changelog
    };
}
