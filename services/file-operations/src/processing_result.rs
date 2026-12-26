//! Commit-only analysis publication on the existing Engine authority and writer lane.
//! Processing leases stay with the VM. Only an admitted current attempt may publish.
//! A processing DB receipt is definitive even when subsequent legitimate progress changes rows.
use crate::{
    config::Config,
    db,
    engine::Engine,
    files::{self, WriteGate},
    metadata,
    model::{self, AffectedStores, Error, ExecutionIntent, FailurePolicy, Plan, Request, Result},
    native::DomainSnapshot,
    review, shared_metadata,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    vid: String,
    path: String,
    size: u64,
    mtime_ns: String,
    stage: String,
    run_id: String,
    batch_id: String,
    lease_expires_at: f64,
    coordinator_generation: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    operation_id: String,
    scope: Value,
    version: String,
    task: Task,
    data: Value,
    #[serde(default)]
    next_stage: Option<String>,
    #[serde(default)]
    reference_input_version: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Evidence {
    gate: Value,
    vid: String,
    before: Option<Value>,
    after: Option<Value>,
    result: Value,
    #[serde(default)]
    group: Option<Value>,
}
fn invalid(message: &str) -> Error {
    Error::new(400, "invalid_processing_result", message)
}
fn stale(message: &str) -> Error {
    Error::new(409, "stale_processing_result", message)
}
fn required<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("缺少分析结果字段"))
}
fn submission(plan: &Plan) -> Result<Submission> {
    serde_json::from_value(
        plan.request
            .payload
            .clone()
            .ok_or_else(|| invalid("缺少结果"))?,
    )
    .map_err(|_| invalid("分析结果请求格式无效"))
}
pub fn canonical_person(name: &str, aliases: &Value) -> String {
    let mut current = name.to_owned();
    let mut seen = BTreeSet::new();
    while let Some(next) = aliases.get(&current).and_then(Value::as_str) {
        if !seen.insert(current.clone()) {
            break;
        }
        current = next.to_owned();
    }
    current
}

pub fn load_catalog(config: &Config, aliases: &Value) -> Result<Vec<String>> {
    let mut names = BTreeSet::new();
    let report = review::read(config, "report.json", json!({}))?.1;
    for person in report["identities"].as_array().into_iter().flatten() {
        if let Some(name) = person["name"].as_str().filter(|s| !s.is_empty()) {
            names.insert(canonical_person(name, aliases));
        }
    }
    for person in review::read(config, "people-manual.json", json!([]))?
        .1
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(name) = person["name"].as_str().filter(|s| !s.is_empty()) {
            names.insert(canonical_person(name, aliases));
        }
    }
    for doc in ["integration-queue.json", "archive-history.json"] {
        for row in review::read(config, doc, json!([]))?
            .1
            .as_array()
            .into_iter()
            .flatten()
        {
            if (doc == "archive-history.json" && row["undone"] == true)
                || crate::model::is_channel_row(row)
            {
                continue;
            }
            if let Some(name) = row["creator"].as_str().filter(|s| !s.is_empty()) {
                names.insert(canonical_person(name, aliases));
            }
        }
    }
    Ok(names.into_iter().collect())
}

pub fn load_legacy_names(config: &Config, vid: &str, aliases: &Value) -> Result<Vec<String>> {
    let report = review::read(config, "report.json", json!({}))?.1;
    let mut out = Vec::new();
    for person in report["identities"].as_array().into_iter().flatten() {
        let matched = person["vids"]
            .as_array()
            .is_some_and(|vids| vids.iter().any(|v| v["vid"].as_str() == Some(vid)));
        if matched && let Some(name) = person["name"].as_str().filter(|s| !s.is_empty()) {
            out.push(canonical_person(name, aliases));
        }
    }
    Ok(out)
}

pub fn folder_hints(file: &str, people: &[String]) -> Vec<Value> {
    let parts: Vec<String> = Path::new(file)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let tail = &parts[parts.len().saturating_sub(4)..];
    let text = tail.join(" ");
    let text_lower = text.to_lowercase();
    let text_bytes = text.as_bytes();
    let sorted: BTreeSet<&str> = people.iter().map(String::as_str).collect();
    let mut output = Vec::new();
    for name in sorted {
        if name.chars().count() < 2 {
            continue;
        }
        let matched = if name.is_ascii() {
            let needle = name.as_bytes();
            text_bytes
                .windows(needle.len())
                .enumerate()
                .any(|(i, window)| {
                    window.eq_ignore_ascii_case(needle)
                        && (i == 0 || !text_bytes[i - 1].is_ascii_alphanumeric())
                        && (i + needle.len() == text_bytes.len()
                            || !text_bytes[i + needle.len()].is_ascii_alphanumeric())
                })
        } else {
            text_lower.contains(&name.to_lowercase())
        };
        if matched {
            output.push(json!({
                "name": name,
                "source": "folder",
                "detail": "文件名或文件夹名称命中",
            }));
            if output.len() >= 10 {
                break;
            }
        }
    }
    output
}

const STRUCTURED_MYFANS_SUFFIXES: &[&str] = &[
    "さんのプライベートSNS_myfansマイファンズ",
    "_的私人SNS_myfans",
    "的私人SNS_myfans",
];

// Keep "_的私人SNS" before "的私人SNS" so `_creator_的私人SNS` splits on the underscore
// preceding the creator name and `title_的私人SNS` without a creator prefix does not match.
const TRUNCATED_MYFANS_SUFFIXES: &[&str] = &[
    "_的私人SNS",
    "的私人SNS",
    "さんのプライベートSNS",
];

const TG_PROMO_FILENAME_PHRASES: &[&str] = &[
    "cos全球cosplay女孩尽在电报tg@yijiqwq",
    "cosplay女孩尽在电报tg@yijiqwq",
    "cosplay电报tg@yijiqwq",
];

const STRUCTURED_CREATOR_STOPWORDS: &[&str] = &[
    "myfans",
    "マイファンズ",
    "private",
    "sns",
    "onlyfans",
    "fansly",
    "telegram",
    "tg",
    "cos",
    "cosplay",
    "coser",
    "song",
    "video",
    "videos",
    "clip",
    "sample",
    "omake",
    "mp4",
    "1080p",
    "720p",
    "4k",
    "inshot",
    "wechat",
    "rpreplay",
    "from-telegram",
    "yijiqwq",
    "mariobase",
    "马里奥小屋",
    "ysjof",
    "rewudingzh",
    "bierewo2",
    "jjzx08",
    "福利",
    "高清",
    "完整版",
    "自拍",
    "合集",
    "原版",
    "流出",
    "网红",
    "宵夜",
];

fn is_kana_or_cjk(c: char) -> bool {
    is_cjk(c)
        || ('\u{3040}'..='\u{30ff}').contains(&c)
        || ('\u{ff65}'..='\u{ff9f}').contains(&c)
}

fn is_sentence_punct(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '!' | '?' | '、' | '，' | ',')
}

fn is_date_like_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() == 8 && bytes.iter().all(|b| b.is_ascii_digit()) {
        return s.starts_with("19") || s.starts_with("20");
    }
    if bytes.len() == 6 && bytes.iter().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if bytes.len() == 10
        && (bytes[4] == b'-' || bytes[4] == b'_')
        && bytes[7] == bytes[4]
        && bytes[..4].iter().all(|b| b.is_ascii_digit())
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

fn strip_wrapped_digits(s: &str, open: char, close: char) -> Option<&str> {
    let inner_with_open = s.strip_suffix(close)?;
    let (head, digits) = inner_with_open.rsplit_once(open)?;
    if (1..=4).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(head)
    } else {
        None
    }
}

fn strip_delimited_digits(s: &str, delim: char) -> Option<&str> {
    let (head, digits) = s.rsplit_once(delim)?;
    if !head.is_empty()
        && (1..=4).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        Some(head)
    } else {
        None
    }
}

fn strip_trailing_file_index(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_end();
        if let Some(before) = strip_wrapped_digits(trimmed, '(', ')')
            .or_else(|| strip_wrapped_digits(trimmed, '（', '）'))
            .or_else(|| strip_delimited_digits(trimmed, '_'))
            .or_else(|| strip_delimited_digits(trimmed, '-'))
        {
            let next = before.trim_end();
            if next.is_empty() {
                return trimmed;
            }
            s = next;
        } else {
            return trimmed;
        }
    }
}

fn clean_tg_promo_side(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim();
        if let Some(before) = strip_wrapped_digits(trimmed, '(', ')')
            .or_else(|| strip_wrapped_digits(trimmed, '（', '）'))
        {
            s = before;
        } else {
            s = trimmed;
            break;
        }
    }
    let cleaned = s
        .trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '_' | '-' | '.' | '|' | '·' | '—' | '–' | '~' | '～')
        })
        .trim();
    if !cleaned.is_empty() && cleaned.bytes().all(|b| b.is_ascii_digit()) {
        ""
    } else {
        cleaned
    }
}

fn valid_tg_promo_creator(candidate: &str) -> bool {
    if candidate.is_empty() || is_telegram_watermark_text(candidate) {
        return false;
    }
    if candidate.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '/' | '\\' | '@' | '#' | '[' | ']' | '【' | '】' | '(' | ')' | '（' | '）'
            )
            || ('\x00'..='\x1f').contains(&c)
            || is_sentence_punct(c)
    }) {
        return false;
    }
    if has_domain_handle_suffix(candidate) {
        return false;
    }
    let lower = candidate.to_ascii_lowercase();
    if STRUCTURED_CREATOR_STOPWORDS.contains(&lower.as_str()) {
        return false;
    }
    if candidate.bytes().all(|b| b.is_ascii_digit())
        || (candidate.len() >= 8 && candidate.bytes().all(|b| b.is_ascii_hexdigit()))
        || is_date_like_token(candidate)
    {
        return false;
    }
    let count = candidate.chars().count();
    if candidate.chars().any(is_kana_or_cjk) {
        (2..=20).contains(&count)
    } else {
        (3..=40).contains(&count)
            && candidate.chars().all(is_handle_char)
            && candidate.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 2
    }
}

pub fn structured_filename_hints(file: &str) -> Vec<Value> {
    let base_name = file.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base_name.is_empty() {
        return Vec::new();
    }
    let stem = match base_name.rsplit_once('.') {
        Some((head, ext)) if !head.is_empty() && (1..=6).contains(&ext.len()) => head,
        _ => base_name,
    };
    let stem_lower = stem.to_ascii_lowercase();
    for suffix in STRUCTURED_MYFANS_SUFFIXES {
        let suffix_lower = suffix.to_ascii_lowercase();
        if !stem_lower.ends_with(&suffix_lower) {
            continue;
        }
        let before = &stem[..stem.len() - suffix.len()];
        let Some((_, raw_creator)) = before.rsplit_once('_') else {
            continue;
        };
        let creator = raw_creator.trim();
        let count = creator.chars().count();
        let valid = (2..=80).contains(&count)
            && !creator
                .chars()
                .any(|c| c == '/' || c == '\\' || ('\x00'..='\x1f').contains(&c))
            && creator.chars().any(|c| c.is_alphanumeric())
            && !STRUCTURED_CREATOR_STOPWORDS.contains(&creator.to_ascii_lowercase().as_str());
        if valid {
            return vec![json!({
                "name": creator,
                "source": "folder",
                "detail": "MyFans 文件名作者",
            })];
        }
    }

    let indexed_stem = strip_trailing_file_index(stem);
    let indexed_lower = indexed_stem.to_ascii_lowercase();
    for suffix in TRUNCATED_MYFANS_SUFFIXES {
        let suffix_lower = suffix.to_ascii_lowercase();
        if !indexed_lower.ends_with(&suffix_lower) {
            continue;
        }
        let before = &indexed_stem[..indexed_stem.len() - suffix.len()];
        let Some((_, raw_creator)) = before.rsplit_once('_') else {
            continue;
        };
        let creator = raw_creator.trim();
        let count = creator.chars().count();
        let valid = (2..=30).contains(&count)
            && !creator
                .chars()
                .any(|c| c == '/' || c == '\\' || ('\x00'..='\x1f').contains(&c) || is_sentence_punct(c))
            && creator.chars().any(|c| c.is_alphanumeric())
            && !STRUCTURED_CREATOR_STOPWORDS.contains(&creator.to_ascii_lowercase().as_str());
        if valid {
            return vec![json!({
                "name": creator,
                "source": "folder",
                "detail": "MyFans 文件名作者",
            })];
        }
    }

    for phrase in TG_PROMO_FILENAME_PHRASES {
        if let Some(pos) = stem_lower.find(phrase) {
            let before = clean_tg_promo_side(&stem[..pos]);
            let after = clean_tg_promo_side(&stem[pos + phrase.len()..]);
            if before.is_empty() ^ after.is_empty() {
                let candidate = if !before.is_empty() { before } else { after };
                if valid_tg_promo_creator(candidate) {
                    return vec![json!({
                        "name": candidate,
                        "source": "folder",
                        "detail": "搬运模板文件名作者",
                    })];
                }
            }
        }
    }
    Vec::new()
}

pub fn merge_folder_hints(mut base: Vec<Value>, extra: Vec<Value>) -> Vec<Value> {
    let mut seen: BTreeSet<String> = base
        .iter()
        .filter_map(|item| item["name"].as_str())
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for item in extra {
        if let Some(name) = item["name"].as_str().map(str::trim).filter(|s| !s.is_empty())
            && seen.insert(name.to_lowercase())
        {
            base.push(item);
        }
    }
    base
}

const DOMAIN_HANDLE_SUFFIXES: &[&str] = &[
    ".com", ".net", ".org", ".cn", ".jp", ".club", ".vip", ".tv", ".io", ".me", ".cc",
];

const NO_AT_HANDLE_STOPWORDS: &[&str] = &[
    "twitter",
    "onlyfans",
    "fansly",
    "instagram",
    "telegram",
    "com",
    "net",
    "org",
    "the",
    "and",
    "for",
    "vip",
    "sex",
    "xxx",
    "live",
    "video",
];

const URL_ACCOUNT_MARKERS: &[&str] = &[
    "onlyfans.com/",
    "onlyfans:com/",
    "onlyfans,com/",
    "onlyfans com/",
    "fansly.com/",
    "fansly:com/",
    "fansly,com/",
    "fansly com/",
    "twitter.com/",
    "x.com/",
    "patreon.com/",
    "instagram.com/",
    "umate.me/",
    "myfans.jp/",
    "myfans:jp/",
    "myfans,jp/",
    "myfans jp/",
    "myfansjp/",
    "candfans.jp/",
    "candfans:jp/",
    "candfans,jp/",
    "candfans jp/",
    "candfansjp/",
    "linktr.ee/",
    "linktr:ee/",
    "linktr,ee/",
    "linktr ee/",
    "linktree/",
];

const LINKTREE_ACCOUNT_MARKERS: &[&str] = &[
    "linktr.ee/",
    "linktr:ee/",
    "linktr,ee/",
    "linktr ee/",
    "linktree/",
];

const TRUNCATED_URL_ACCOUNT_MARKERS: &[&str] = &[
    "ansly.com/",
    "nsly.com/",
    "sly.com/",
    "nlyfans.com/",
    "lyfans.com/",
    "yfans.com/",
    "fans.com/",
    "ns.com/",
    "inktr.ee/",
    "inktr:ee/",
    "inktr,ee/",
    "inktr ee/",
];

const MULTI_PLATFORM_TOKENS: &[&str] = &[
    "instagram",
    "onlyfans",
    "candfans",
    "patreon",
    "twitter",
    "fansly",
    "myfans",
    "umate",
    "推特",
    "twi",
    "ins",
    "of",
    "tw",
    "ig",
    "推",
    "x",
];

const DROPPED_SLASH_FANSLY_MARKERS: &[&str] = &["fansly.com", "nsly.com", "sly.com"];

const PLATFORM_AT_PREFIXES: &[&str] = &[
    "onlyfans",
    "fansly",
    "twitter",
    "twi",
    "tw",
    "instagram",
    "ins",
    "ig",
    "推特",
    "推",
    "x",
];

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

fn is_kana(c: char) -> bool {
    ('\u{3040}'..='\u{30ff}').contains(&c)
}

fn is_cjk_or_kana(c: char) -> bool {
    is_cjk(c) || is_kana(c)
}

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_handle_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

fn has_domain_handle_suffix(handle: &str) -> bool {
    let lower = handle.to_ascii_lowercase();
    DOMAIN_HANDLE_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

fn valid_extracted_handle(handle: &str) -> bool {
    let handle = handle.trim_end_matches('.');
    let mut chars = handle.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    let count = 1 + chars.filter(|c| is_handle_char(*c)).count();
    count == handle.chars().count()
        && (3..=64).contains(&count)
        && !has_domain_handle_suffix(handle)
}

fn valid_no_at_handle(handle: &str) -> bool {
    let handle = handle.trim_end_matches('.');
    let count = handle.chars().count();
    if !(3..=64).contains(&count) || has_domain_handle_suffix(handle) {
        return false;
    }
    let Some(first) = handle.chars().next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == '_' || is_cjk(first)) {
        return false;
    }
    if !handle.chars().all(|c| is_handle_char(c) || is_cjk(c)) {
        return false;
    }
    let cjk_count = handle.chars().filter(|c| is_cjk(*c)).count();
    if cjk_count > 0 {
        cjk_count >= 2
    } else {
        let lower = handle.to_ascii_lowercase();
        count >= 4
            && handle.chars().any(|c| c.is_ascii_alphabetic())
            && !NO_AT_HANDLE_STOPWORDS.contains(&lower.as_str())
    }
}

fn take_handle_prefix(rest: &str) -> Option<String> {
    let handle: String = rest.chars().take_while(|c| is_handle_char(*c)).collect();
    let handle = handle.trim_end_matches('.');
    if valid_extracted_handle(handle) {
        Some(handle.to_owned())
    } else {
        None
    }
}

pub fn is_telegram_watermark_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for marker in ["telegram", "tg", "电报", "電報"] {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(marker) {
            let start = search_from + rel;
            let end = start + marker.len();
            let prev_ok = start == 0
                || !lower[..start]
                    .chars()
                    .next_back()
                    .is_some_and(is_ascii_word_char);
            let next_ok = end == lower.len()
                || !lower[end..]
                    .chars()
                    .next()
                    .is_some_and(is_ascii_word_char);
            if prev_ok && next_ok {
                return true;
            }
            search_from = start + marker.len().max(1);
        }
    }
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("t.me") {
        let start = search_from + rel;
        let prev_ok = start == 0
            || !lower[..start]
                .chars()
                .next_back()
                .is_some_and(is_ascii_word_char);
        if prev_ok {
            let after = &lower[start + 4..];
            if after.starts_with('/') || after.starts_with('\\') {
                return true;
            }
            let mut after_chars = after.chars();
            if let Some(ch) = after_chars.next()
                && matches!(ch, 'f' | 'l' | 'j')
                && after_chars.take(3).filter(|c| is_ascii_word_char(*c)).count() >= 3
            {
                return true;
            }
        }
        search_from = start + 4;
    }
    false
}

fn find_marker_handle(
    trimmed: &str,
    lower: &str,
    markers: &[&str],
    allow_dot_before: bool,
) -> Option<String> {
    for marker in markers {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(marker) {
            let start = search_from + rel;
            let boundary_ok = start == 0
                || !trimmed[..start].chars().next_back().is_some_and(|c| {
                    is_ascii_word_char(c) || (!allow_dot_before && c == '.')
                });
            if boundary_ok && let Some(handle) = take_handle_prefix(&trimmed[start + marker.len()..]) {
                return Some(handle);
            }
            search_from = start + marker.len();
        }
    }
    None
}

fn extract_account_from_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || is_telegram_watermark_text(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    if let Some(handle) = find_marker_handle(trimmed, &lower, URL_ACCOUNT_MARKERS, false) {
        return Some(handle);
    }
    if let Some(handle) = find_marker_handle(trimmed, &lower, TRUNCATED_URL_ACCOUNT_MARKERS, true) {
        return Some(handle);
    }

    for marker in DROPPED_SLASH_FANSLY_MARKERS {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(marker) {
            let start = search_from + rel;
            let boundary_ok = start == 0
                || !trimmed[..start]
                    .chars()
                    .next_back()
                    .is_some_and(is_ascii_word_char);
            let after = &trimmed[start + marker.len()..];
            if boundary_ok
                && after.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && let Some(handle) = take_handle_prefix(after)
            {
                return Some(handle);
            }
            search_from = start + marker.len();
        }
    }

    if let Some(rest) = lower.starts_with("com/").then(|| &trimmed[4..])
        && rest.chars().all(is_handle_char)
        && let Some(handle) = take_handle_prefix(rest)
    {
        return Some(handle);
    }

    for prefix in PLATFORM_AT_PREFIXES {
        let mut search_from = 0usize;
        while let Some(rel_pos) = lower[search_from..].find(prefix) {
            let start = search_from + rel_pos;
            let boundary_ok = start == 0
                || !trimmed[..start]
                    .chars()
                    .next_back()
                    .is_some_and(is_ascii_word_char);
            if boundary_ok {
                let mut rest = trimmed[start + prefix.len()..].trim_start();
                if let Some(stripped) = rest
                    .strip_prefix(':')
                    .or_else(|| rest.strip_prefix('：'))
                    .or_else(|| rest.strip_prefix('='))
                    .or_else(|| rest.strip_prefix('·'))
                    .or_else(|| rest.strip_prefix('.'))
                {
                    rest = stripped.trim_start();
                }
                if let Some(after_at) = rest.strip_prefix('@')
                    && let Some(handle) = take_handle_prefix(after_at.trim_start())
                {
                    return Some(handle);
                }
            }
            search_from = start + prefix.len();
        }
    }

    for (idx, ch) in trimmed.char_indices() {
        if ch != '@' {
            continue;
        }
        let boundary_ok = idx == 0
            || !trimmed[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| is_ascii_word_char(c) || c == '.');
        if boundary_ok && let Some(handle) = take_handle_prefix(trimmed[idx + 1..].trim_start()) {
            return Some(handle);
        }
    }

    for prefix in ["twitter", "推特", "x"] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = lower[search_from..].find(prefix) {
            let start = search_from + rel_pos;
            let boundary_ok = start == 0
                || !trimmed[..start]
                    .chars()
                    .next_back()
                    .is_some_and(is_ascii_word_char);
            if boundary_ok {
                let rest = trimmed[start + prefix.len()..].trim_start();
                if let Some(after_sep) = rest
                    .strip_prefix(':')
                    .or_else(|| rest.strip_prefix('：'))
                    .or_else(|| rest.strip_prefix('·'))
                {
                    // Require immediate handle (no whitespace after separator) so "X: The" is ignored.
                    let candidate: String = after_sep
                        .chars()
                        .take_while(|c| is_handle_char(*c) || is_cjk(*c))
                        .collect();
                    let candidate = candidate.trim_end_matches('.');
                    if valid_no_at_handle(candidate) {
                        return Some(candidate.to_owned());
                    }
                }
            }
            search_from = start + prefix.len();
        }
    }

    if let Some(rest) = trimmed
        .strip_prefix("X.")
        .or_else(|| trimmed.strip_prefix("x."))
        && rest.chars().all(is_handle_char)
        && valid_no_at_handle(rest)
    {
        return Some(rest.trim_end_matches('.').to_owned());
    }

    if let Some(handle) = extract_multi_platform_colon_handle(trimmed) {
        return Some(handle);
    }

    None
}

fn has_multi_platform_prefix_before(before_colon: &str) -> bool {
    let mut cur = before_colon.trim_end_matches([' ', '\t']);
    let mut count = 0usize;
    loop {
        let cur_lower = cur.to_ascii_lowercase();
        let matched = MULTI_PLATFORM_TOKENS.iter().find(|&&tok| {
            cur_lower.ends_with(tok) && {
                let rem = &cur[..cur.len() - tok.len()];
                rem.chars()
                    .next_back()
                    .is_none_or(|c| !is_ascii_word_char(c))
            }
        });
        let Some(&tok) = matched else {
            return false;
        };
        count += 1;
        let rem = &cur[..cur.len() - tok.len()];
        let rem_trimmed = rem.trim_end_matches([' ', '\t']);
        if let Some(before_slash) = rem_trimmed.strip_suffix('/') {
            if count >= 5 {
                return false;
            }
            cur = before_slash.trim_end_matches([' ', '\t']);
        } else {
            let left_ok = rem
                .chars()
                .next_back()
                .is_none_or(|c| !is_ascii_word_char(c) && c != '/');
            return left_ok && count >= 2;
        }
    }
}

fn extract_multi_platform_colon_handle(trimmed: &str) -> Option<String> {
    for (colon_idx, ch) in trimmed.char_indices() {
        if ch != ':' && ch != '：' {
            continue;
        }
        if !has_multi_platform_prefix_before(&trimmed[..colon_idx]) {
            continue;
        }
        let after_colon = &trimmed[colon_idx + ch.len_utf8()..];
        let after_opt_at = after_colon.strip_prefix('@').unwrap_or(after_colon);
        let candidate: String = after_opt_at
            .chars()
            .take_while(|c| is_handle_char(*c) || is_cjk(*c))
            .collect();
        let candidate = candidate.trim_end_matches('.');
        if valid_no_at_handle(candidate) {
            return Some(candidate.to_owned());
        }
    }
    None
}

pub fn is_restricted_unconfirmed_watermark(text: &str, platform: &str) -> bool {
    if platform.eq_ignore_ascii_case("Linktree") {
        return true;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() || is_telegram_watermark_text(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if find_marker_handle(trimmed, &lower, LINKTREE_ACCOUNT_MARKERS, false).is_some() {
        return true;
    }
    if find_marker_handle(trimmed, &lower, URL_ACCOUNT_MARKERS, false).is_some() {
        return false;
    }
    find_marker_handle(trimmed, &lower, TRUNCATED_URL_ACCOUNT_MARKERS, true).is_some()
        || extract_multi_platform_colon_handle(trimmed).is_some()
}

pub const CATALOG_TEXT_UNCONFIRMED_DETAIL_PREFIX: &str = "文字线索命中已有库人物（待核对）：";

const EDGE_PUNCT_CHARS: &[char] = &[
    '、', '。', '，', ',', '·', '~', '～', '—', '!', '！', '?', '？', '[', ']', '【', '】', '(',
    ')', '（', '）',
];

const DEFAULT_BLOCKED_CHANNEL_NAMES: &[&str] = &[
    "yijiqwq",
    "mariobase",
    "马里奥小屋",
    "ysjof",
    "rewudingzh",
    "bierewo2",
    "jjzx08",
];

const TEXT_CATALOG_STOPWORDS: &[&str] = &[
    "twitter",
    "onlyfans",
    "fansly",
    "instagram",
    "telegram",
    "com",
    "net",
    "org",
    "the",
    "and",
    "for",
    "vip",
    "sex",
    "xxx",
    "live",
    "video",
    "pornhub",
    "pornohub",
    "porno",
    "xvideos",
    "xnxx",
    "inshot",
    "capcut",
    "剪映",
    "预览频道",
    "fans",
    "only",
    "patreon",
    "tiktok",
    "coser",
    "cosplay",
    "hotwife",
    "official",
    "backup",
    "videos",
    "free",
    "ppv",
    "bts",
    "nsfw",
    "copy",
    "sample",
    "preview",
    "trailer",
    "full",
    "part",
    "1080p",
    "720p",
    "4k",
    "60fps",
    "myfans",
    "candfans",
    "umate",
    "linktree",
];

fn strip_outer_punct_and_whitespace(raw: &str) -> &str {
    raw.trim_matches(|c: char| c.is_whitespace() || EDGE_PUNCT_CHARS.contains(&c))
}

fn clean_handle_token(raw: &str, min_ascii_len: usize, allow_cjk: bool) -> Option<String> {
    let token = strip_outer_punct_and_whitespace(
        strip_outer_punct_and_whitespace(raw).trim_start_matches('@'),
    );
    if token.is_empty()
        || token == "."
        || token == ".."
        || token.chars().count() > 120
        || token
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\' || ('\x00'..='\x1f').contains(&c))
    {
        return None;
    }
    let han_count = token.chars().filter(|c| is_cjk(*c)).count();
    let cjk_kana_count = token.chars().filter(|c| is_cjk_or_kana(*c)).count();
    if cjk_kana_count > 0 {
        if !allow_cjk || (han_count < 2 && !(cjk_kana_count >= 3 && token.chars().count() >= 3)) {
            return None;
        }
        return Some(token.nfc().collect::<String>().to_lowercase());
    }
    let is_ascii_handle = token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && token.chars().any(|c| c.is_ascii_alphabetic())
        && token.chars().count() >= min_ascii_len;
    if is_ascii_handle {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

fn peel_catalog_text_key(raw: &str) -> Option<String> {
    let mut cur = raw.nfc().collect::<String>().trim().to_owned();
    let extra_trim = |c: char| {
        c.is_whitespace()
            || EDGE_PUNCT_CHARS.contains(&c)
            || matches!(c, ':' | '：' | ';' | '；' | '\'' | '"' | '“' | '”' | '‘' | '’')
    };
    let paired_brackets = [
        ('[', ']'),
        ('【', '】'),
        ('(', ')'),
        ('（', '）'),
        ('「', '」'),
        ('『', '』'),
    ];
    loop {
        let trimmed = cur.trim_matches(extra_trim);
        let mut next = trimmed.to_owned();
        for &(open, close) in &paired_brackets {
            if let Some(inner) = next
                .strip_prefix(open)
                .and_then(|rest| rest.strip_suffix(close))
            {
                next = inner.trim_matches(extra_trim).to_owned();
            }
        }
        if next == cur {
            break;
        }
        cur = next;
    }
    if cur.is_empty()
        || cur == "."
        || cur == ".."
        || cur.chars().count() > 120
        || cur
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\' || ('\x00'..='\x1f').contains(&c))
    {
        return None;
    }
    Some(cur.to_lowercase())
}

fn compact_ascii_catalog_key(norm: &str) -> Option<String> {
    if !norm.is_ascii()
        || norm.chars().count() < 5
        || !norm
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        || norm.chars().filter(|c| c.is_ascii_alphabetic()).count() < 2
    {
        return None;
    }
    let compact: String = norm.chars().filter(|&c| c != '_' && c != '-').collect();
    if compact.len() >= 5 {
        Some(compact)
    } else {
        None
    }
}

/// Separate read-only active creator index for exact `kind="text"` watermark matching.
/// Never alters `load_catalog()` or `folder_hints()`.
#[derive(Clone, Default)]
pub struct ActivePersonTextIndex {
    excluded: BTreeSet<String>,
    exact: BTreeMap<String, Option<String>>,
    ascii_compact: BTreeMap<String, Option<String>>,
}

impl ActivePersonTextIndex {
    fn insert_unique(map: &mut BTreeMap<String, Option<String>>, key: String, person: &str) {
        match map.get(&key) {
            None => {
                map.insert(key, Some(person.to_owned()));
            }
            Some(Some(existing)) if existing == person => {}
            Some(Some(_)) => {
                map.insert(key, None);
            }
            Some(None) => {}
        }
    }

    pub fn build(
        active_names: &[String],
        aliases: &Value,
        deleted: &BTreeSet<String>,
        channels: &BTreeSet<String>,
    ) -> Self {
        let nfc_lower = |s: &str| s.nfc().collect::<String>().trim().to_lowercase();
        let mut excluded: BTreeSet<String> = DEFAULT_BLOCKED_CHANNEL_NAMES
            .iter()
            .map(|s| nfc_lower(s))
            .collect();
        for name in deleted {
            let k = nfc_lower(name);
            if !k.is_empty() {
                excluded.insert(k);
            }
            let canon_k = nfc_lower(&canonical_person(name, aliases));
            if !canon_k.is_empty() {
                excluded.insert(canon_k);
            }
        }
        for name in channels {
            let k = nfc_lower(name);
            if !k.is_empty() {
                excluded.insert(k);
            }
        }

        let mut active_canon = BTreeSet::new();
        for raw in active_names {
            let raw_trimmed = raw.trim();
            if raw_trimmed.is_empty() || excluded.contains(&nfc_lower(raw_trimmed)) {
                continue;
            }
            let canon = canonical_person(raw_trimmed, aliases);
            let canon_trimmed = canon.trim();
            if canon_trimmed.is_empty() || excluded.contains(&nfc_lower(canon_trimmed)) {
                continue;
            }
            active_canon.insert(canon_trimmed.to_owned());
        }

        let mut index = Self::default();
        let mut add_term = |term: &str, canon: &str| {
            if let Some(norm) = peel_catalog_text_key(term) {
                Self::insert_unique(&mut index.exact, norm.clone(), canon);
                if let Some(compact) = compact_ascii_catalog_key(&norm) {
                    Self::insert_unique(&mut index.ascii_compact, compact, canon);
                }
            }
        };

        for canon in &active_canon {
            add_term(canon, canon);
        }
        for (old_name, _) in aliases.as_object().into_iter().flatten() {
            if old_name.trim().is_empty() || excluded.contains(&nfc_lower(old_name)) {
                continue;
            }
            let canon = canonical_person(old_name, aliases);
            if active_canon.contains(&canon) {
                add_term(old_name, &canon);
            }
        }
        index.excluded = excluded;
        index
    }

    pub fn lookup(&self, norm: &str) -> Option<&str> {
        if let Some(compact) = compact_ascii_catalog_key(norm)
            && matches!(self.ascii_compact.get(&compact), Some(None))
        {
            return None;
        }
        match self.exact.get(norm) {
            Some(Some(person)) => Some(person.as_str()),
            Some(None) => None,
            None => {
                let compact = compact_ascii_catalog_key(norm)?;
                match self.ascii_compact.get(&compact) {
                    Some(Some(person)) => Some(person.as_str()),
                    _ => None,
                }
            }
        }
    }
}

pub fn load_active_person_text_index(
    config: &Config,
    aliases: &Value,
) -> Result<ActivePersonTextIndex> {
    let mut names = load_catalog(config, aliases)?;
    match fs::read_dir(config.creators()) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() || ft.is_symlink() {
                    continue;
                }
                if let Some(name) = entry.file_name().to_str()
                    && !name.starts_with('.')
                    && !name.trim().is_empty()
                {
                    names.push(name.to_owned());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let deleted_doc = review::read(config, "people-deleted.json", json!({}))?.1;
    let mut deleted = BTreeSet::new();
    for (k, v) in deleted_doc.as_object().into_iter().flatten() {
        if !v.is_null() {
            deleted.insert(k.clone());
        }
    }
    for row in deleted_doc.as_array().into_iter().flatten() {
        if let Some(name) = row.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            deleted.insert(name.to_owned());
        }
    }

    let channels_doc = review::read(config, "channels-manual.json", json!([]))?.1;
    let mut channels = BTreeSet::new();
    for row in channels_doc.as_array().into_iter().flatten() {
        if let Some(name) = row["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            channels.insert(name.to_owned());
        }
    }
    let mappings_doc = review::read(config, "watermarks/mappings.json", json!({}))?.1;
    for entry in mappings_doc.as_object().into_iter().flatten().map(|(_, v)| v) {
        if entry["kind"].as_str() == Some("channel")
            && let Some(creator) = entry["creator"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            channels.insert(creator.to_owned());
        }
    }

    Ok(ActivePersonTextIndex::build(
        &names, aliases, &deleted, &channels,
    ))
}

fn normalized_watermark_handle_for(mark: &Value, allow_telegram: bool) -> Option<String> {
    let raw_text = mark["text"].as_str().unwrap_or("");
    if !allow_telegram
        && (mark["platform"].as_str() == Some("Telegram") || is_telegram_watermark_text(raw_text))
    {
        return None;
    }
    let raw_token = mark["token"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| mark["text"].as_str())
        .unwrap_or("");
    match mark["kind"].as_str() {
        Some("account") => {
            if let Some(handle) = clean_handle_token(raw_token, 3, true) {
                return Some(handle);
            }
            extract_account_from_text(raw_text).map(|h| h.to_ascii_lowercase())
        }
        Some("text") => extract_account_from_text(raw_text)
            .map(|h| h.to_ascii_lowercase())
            .or_else(|| clean_handle_token(raw_token, 4, true)),
        Some("person" | "channel" | "source") | None => extract_account_from_text(raw_text)
            .map(|h| h.to_ascii_lowercase())
            .or_else(|| clean_handle_token(raw_token, 3, true)),
        _ => None,
    }
}

pub fn normalized_watermark_handle(mark: &Value) -> Option<String> {
    normalized_watermark_handle_for(mark, false)
}

pub type HandleMappingIndex = BTreeMap<String, Option<Value>>;

pub fn handle_mapping_index(mappings: &Value) -> HandleMappingIndex {
    let mut index: BTreeMap<String, Option<Value>> = BTreeMap::new();
    let Some(map) = mappings.as_object() else {
        return index;
    };
    for entry in map.values() {
        let kind = entry["kind"].as_str();
        let valid_person = kind == Some("person")
            && entry["platform"].as_str() != Some("Telegram")
            && entry["creator"]
                .as_str()
                .is_some_and(|c| !c.trim().is_empty());
        let valid_source = kind == Some("source") && entry["platform"].as_str() != Some("Telegram");
        if !valid_person && !valid_source {
            continue;
        }
        let Some(handle) = normalized_watermark_handle_for(entry, false) else {
            continue;
        };
        match index.get(&handle) {
            None => {
                index.insert(handle, Some(entry.clone()));
            }
            Some(Some(existing)) => {
                let same_target = existing["kind"] == entry["kind"]
                    && existing["creator"] == entry["creator"];
                if !same_target {
                    index.insert(handle, None);
                }
            }
            Some(None) => {}
        }
    }
    index
}

pub fn candidates_from_text(
    watermark: &Value,
    mappings: &Value,
    folder: &[Value],
    aliases: &Value,
) -> Vec<Value> {
    let handle_index = handle_mapping_index(mappings);
    candidates_from_text_with_index(watermark, mappings, &handle_index, folder, aliases)
}

pub fn candidates_from_text_with_index(
    watermark: &Value,
    mappings: &Value,
    handle_index: &HandleMappingIndex,
    folder: &[Value],
    aliases: &Value,
) -> Vec<Value> {
    candidates_from_text_with_index_and_catalog(watermark, mappings, handle_index, folder, aliases, None)
}

// Only the leading filename word can be the byline. Directory names and later
// title words frequently identify a distributor, character or series instead.
fn filename_byline<'a>(path: &'a str, catalog: &ActivePersonTextIndex) -> Option<&'a str> {
    let stem = Path::new(path).file_stem()?.to_str()?;
    let name = stem.split(|c: char| !c.is_alphanumeric()).next()?;
    let norm = name.to_ascii_lowercase();
    if !(7..=120).contains(&name.len())
        || !name.is_ascii()
        || name.bytes().filter(u8::is_ascii_alphabetic).count() < 2
        || stem[name.len()..].starts_with('.')
        || TEXT_CATALOG_STOPWORDS.contains(&norm.as_str())
        || matches!(norm.as_str(), "cosplaytele" | "hololive" | "genshin")
        || catalog.excluded.contains(&norm)
        || catalog.exact.contains_key(&norm)
        || catalog.ascii_compact.contains_key(&norm)
    {
        return None;
    }
    Some(name)
}

pub fn candidates_from_text_with_index_and_catalog(
    watermark: &Value,
    mappings: &Value,
    handle_index: &HandleMappingIndex,
    folder: &[Value],
    aliases: &Value,
    active_index: Option<&ActivePersonTextIndex>,
) -> Vec<Value> {
    text_candidates_for_review(
        watermark,
        mappings,
        handle_index,
        folder,
        aliases,
        active_index,
        None,
    )
}

fn text_candidates_for_review(
    watermark: &Value,
    mappings: &Value,
    handle_index: &HandleMappingIndex,
    folder: &[Value],
    aliases: &Value,
    active_index: Option<&ActivePersonTextIndex>,
    review_path: Option<&str>,
) -> Vec<Value> {
    let mut result = folder.to_vec();
    let candidates_arr = watermark["candidates"].as_array();
    let telegram_tokens: BTreeSet<String> = candidates_arr
        .into_iter()
        .flatten()
        .filter(|mark| {
            mark["platform"].as_str() == Some("Telegram")
                && mark["key"]
                    .as_str()
                    .and_then(|k| mappings[k]["kind"].as_str())
                    != Some("person")
        })
        .filter_map(|mark| {
            mark["token"]
                .as_str()
                .or_else(|| mark["text"].as_str())
                .map(|s| s.trim().trim_start_matches('@').trim().to_lowercase())
                .filter(|s| !s.is_empty())
        })
        .collect();
    let mut has_confirmed_watermark = false;
    let mut resolved_mapping_mark_indices = BTreeSet::new();
    for (idx, mark) in candidates_arr.into_iter().flatten().enumerate() {
        let Some(key) = mark["key"].as_str() else {
            continue;
        };
        let mark_text = mark["text"].as_str().unwrap_or("");
        let is_tg_mark = mark["platform"].as_str() == Some("Telegram")
            || is_telegram_watermark_text(mark_text);
        let exact = &mappings[key];
        let fallback = if exact.is_null() && !is_tg_mark {
            let platform = mark["platform"].as_str().unwrap_or("unknown");
            normalized_watermark_handle(mark).and_then(|handle| {
                if platform == "unknown" && telegram_tokens.contains(&handle) {
                    return None;
                }
                handle_index.get(&handle).and_then(|opt| opt.as_ref())
            })
        } else {
            None
        };
        let mapping = if exact["kind"].as_str() == Some("channel") {
            resolved_mapping_mark_indices.insert(idx);
            &Value::Null
        } else if !exact.is_null() {
            resolved_mapping_mark_indices.insert(idx);
            exact
        } else if let Some(found) = fallback {
            resolved_mapping_mark_indices.insert(idx);
            found
        } else {
            exact
        };
        let map_kind = mapping["kind"].as_str();
        if map_kind == Some("source") || (is_tg_mark && map_kind != Some("person")) {
            continue;
        }
        if map_kind == Some("person")
            && let Some(creator) = mapping["creator"].as_str().filter(|s| !s.is_empty())
        {
            has_confirmed_watermark = true;
            result.push(json!({
                "name": canonical_person(creator, aliases),
                "source": "watermark",
                "confirmed": true,
                "key": key,
                "detail": mark["text"].as_str().unwrap_or(""),
            }));
        } else if mark["kind"].as_str() == Some("account") {
            let token = mark["token"]
                .as_str()
                .unwrap_or("")
                .trim_start_matches('@')
                .trim();
            let platform = mark["platform"].as_str().unwrap_or("unknown");
            if platform == "unknown" && telegram_tokens.contains(&token.to_lowercase()) {
                continue;
            }
            if !token.is_empty()
                && token != "."
                && token != ".."
                && token.chars().count() <= 120
                && !token
                    .chars()
                    .any(|c| c == '/' || c == '\\' || ('\x00'..='\x1f').contains(&c))
            {
                result.push(json!({
                    "name": token,
                    "source": "watermark",
                    "confirmed": false,
                    "key": key,
                    "detail": format!("账号尚未确认：{}", mark["text"].as_str().unwrap_or("")),
                }));
            }
        } else if let Some(handle) = mark["text"].as_str().and_then(extract_account_from_text)
            && !telegram_tokens.contains(&handle.to_lowercase())
            && !handle
                .chars()
                .any(|c| c == '/' || c == '\\' || ('\x00'..='\x1f').contains(&c))
        {
            result.push(json!({
                "name": handle,
                "source": "watermark",
                "confirmed": false,
                "key": key,
                "detail": format!("账号尚未确认：{}", mark["text"].as_str().unwrap_or("")),
            }));
        }
    }
    if let Some(catalog_index) = active_index
        && !has_confirmed_watermark
        && let Some(marks) = candidates_arr
    {
        let mut all_other_norms: Vec<(usize, String, Option<String>)> = Vec::new();
        for (other_idx, other) in marks.iter().enumerate() {
            let other_text = other["text"].as_str().unwrap_or("");
            let other_token = other["token"].as_str().unwrap_or("");
            let is_other_tg = other["platform"].as_str() == Some("Telegram")
                || is_telegram_watermark_text(other_text)
                || (other["platform"].as_str().unwrap_or("unknown") == "unknown"
                    && telegram_tokens.contains(
                        &other_token
                            .trim()
                            .trim_start_matches('@')
                            .trim()
                            .to_lowercase(),
                    ));
            if is_other_tg {
                continue;
            }
            for sample in [
                other_text,
                other_token.trim().trim_start_matches('@').trim(),
            ] {
                if let Some(n) = peel_catalog_text_key(sample) {
                    let c = compact_ascii_catalog_key(&n);
                    all_other_norms.push((other_idx, n, c));
                }
            }
            if let Some(extracted) = extract_account_from_text(other_text)
                && let Some(n) = peel_catalog_text_key(&extracted)
            {
                let c = compact_ascii_catalog_key(&n);
                all_other_norms.push((other_idx, n, c));
            }
        }
        let byline = review_path.and_then(|path| filename_byline(path, catalog_index));
        let mut exact = None;
        let mut substitutions = BTreeMap::new();
        for (idx, mark) in marks.iter().enumerate() {
            if resolved_mapping_mark_indices.contains(&idx)
                || mark["kind"].as_str() != Some("text")
            {
                continue;
            }
            let Some(key) = mark["key"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let mark_text = mark["text"].as_str().unwrap_or("");
            let mark_token = mark["token"].as_str().unwrap_or("");
            let platform = mark["platform"].as_str().unwrap_or("unknown");
            if platform == "Telegram"
                || is_telegram_watermark_text(mark_text)
                || (platform == "unknown"
                    && telegram_tokens.contains(
                        &mark_token
                            .trim()
                            .trim_start_matches('@')
                            .trim()
                            .to_lowercase(),
                    ))
                || extract_account_from_text(mark_text).is_some()
            {
                continue;
            }
            let raw_input = if !mark_text.trim().is_empty() {
                mark_text
            } else {
                mark_token
            };
            let Some(norm) = peel_catalog_text_key(raw_input) else {
                continue;
            };
            let norm_compact = compact_ascii_catalog_key(&norm);
            if TEXT_CATALOG_STOPWORDS.contains(&norm.as_str())
                || norm_compact
                    .as_deref()
                    .is_some_and(|c| TEXT_CATALOG_STOPWORDS.contains(&c))
            {
                continue;
            }
            let has_cjk_kana = norm.chars().any(is_cjk_or_kana);
            let norm_len = norm.chars().count();
            if has_cjk_kana {
                if norm_len < 3 {
                    continue;
                }
            } else if !norm.is_ascii()
                || norm_len < 5
                || !norm
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                || norm.chars().filter(|c| c.is_ascii_alphabetic()).count() < 2
            {
                continue;
            }
            let frames = review::number(&mark["frames"]).unwrap_or(0);
            let score = mark["score"].as_f64().unwrap_or(0.0);
            let min_frames = if has_cjk_kana { 3 } else { 2 };
            if frames < min_frames || score < 0.85 {
                continue;
            }
            let prefix_suppressed = all_other_norms.iter().any(|(other_idx, other_norm, other_compact)| {
                *other_idx != idx
                    && ((other_norm.chars().count() > norm_len && other_norm.starts_with(&norm))
                        || matches!(
                            (&norm_compact, other_compact),
                            (Some(nc), Some(oc)) if oc.len() > nc.len() && oc.starts_with(nc)
                        ))
            });
            if prefix_suppressed {
                continue;
            }
            if let Some(matched_person) = catalog_index.lookup(&norm) {
                result.push(json!({
                    "name": matched_person,
                    "source": "watermark",
                    "confirmed": false,
                    "key": key,
                    "detail": format!("{CATALOG_TEXT_UNCONFIRMED_DETAIL_PREFIX}{mark_text}"),
                }));
            } else if let Some(name) = byline
                && exact.is_none()
                && platform == "unknown"
                && norm.len() == name.len()
                && norm.bytes().all(|c| c.is_ascii_alphanumeric())
                && !catalog_index.excluded.contains(&norm)
            {
                // A single typo is insufficient. Two full-length readings with
                // different single substitutions cover every filename character.
                let mut mismatch = name
                    .bytes()
                    .zip(norm.bytes())
                    .enumerate()
                    .filter(|(_, (a, b))| !a.eq_ignore_ascii_case(b));
                match mismatch.next() {
                    None => exact = Some((key, raw_input)),
                    Some((position, _)) if name.len() >= 10 && mismatch.next().is_none() => {
                        substitutions.insert(position, (key, raw_input));
                    }
                    _ => {}
                }
            }
        }
        if result.is_empty()
            && let Some(name) = byline
        {
            if exact.is_some() || substitutions.len() < 2 {
                substitutions.clear();
            }
            for (key, text) in exact.into_iter().chain(substitutions.into_values()) {
                result.push(json!({
                    "name": name, "source": "watermark", "confirmed": false,
                    "key": key, "filename_match": true,
                    "detail": format!("文件名 {name} · 水印 {text}"),
                }));
            }
        }
    }
    result
}

pub fn can_skip_face(candidates: &[Value], legacy_names: &[String]) -> bool {
    let confirmed: BTreeSet<&str> = candidates
        .iter()
        .filter(|c| {
            !crate::model::is_channel_row(c)
                && c["source"].as_str() == Some("watermark")
                && c["confirmed"] == true
        })
        .filter_map(|c| c["name"].as_str())
        .collect();
    let mut others: BTreeSet<&str> = candidates
        .iter()
        .filter(|c| !crate::model::is_channel_row(c))
        .filter_map(|c| c["name"].as_str())
        .collect();
    for name in legacy_names {
        others.insert(name.as_str());
    }
    confirmed.len() == 1 && others.is_subset(&confirmed)
}

pub fn is_confirmed_jav_skip_face(jav: Option<&Value>, text_candidates: &[Value]) -> bool {
    let Some(sig) = jav else {
        return false;
    };
    if sig["detected"] != true {
        return false;
    }
    let has_code = sig["code"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_code {
        return false;
    }
    let has_markers = sig["markers"]
        .as_array()
        .is_some_and(|arr| !arr.is_empty());
    let has_intro_ocr = sig["sources"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("intro_ocr")));
    if !has_markers && !has_intro_ocr {
        return false;
    }
    !text_candidates
        .iter()
        .any(|c| !crate::model::is_channel_row(c))
}

pub fn resolve_candidates(candidates: &[Value]) -> Value {
    struct Entry {
        name: String,
        sources: Vec<String>,
        evidence: Vec<Value>,
        score: Option<f64>,
    }
    let mut grouped: Vec<Entry> = Vec::new();
    for candidate in candidates {
        if crate::model::is_channel_row(candidate) {
            continue;
        }
        let Some(name) = candidate["name"].as_str() else {
            continue;
        };
        let source = candidate["source"].as_str().unwrap_or("");
        let pos = if let Some(idx) = grouped
            .iter()
            .position(|e| e.name == name || e.name.eq_ignore_ascii_case(name))
        {
            idx
        } else {
            grouped.push(Entry {
                name: name.to_owned(),
                sources: Vec::new(),
                evidence: Vec::new(),
                score: None,
            });
            grouped.len() - 1
        };
        let entry = &mut grouped[pos];
        if entry.name != name
            && (matches!(source, "face" | "folder")
                || candidate["confirmed"] == true
                || (entry.name.bytes().all(|b| !b.is_ascii_uppercase())
                    && name.bytes().any(|b| b.is_ascii_uppercase())))
        {
            entry.name = name.to_owned();
        }
        if !source.is_empty() && !entry.sources.iter().any(|s| s == source) {
            entry.sources.push(source.to_owned());
        }
        entry.evidence.push(candidate.clone());
        if let Some(score) = candidate.get("score").and_then(Value::as_f64) {
            let current = entry.score.filter(|v| *v != 0.0).unwrap_or(0.0);
            entry.score = Some(current.max(score));
        }
    }
    let mut merge_into: Vec<Option<usize>> = vec![None; grouped.len()];
    for i in 0..grouped.len() {
        let is_unconfirmed_wm_only = grouped[i].sources.len() == 1
            && grouped[i].sources[0] == "watermark"
            && !grouped[i]
                .evidence
                .iter()
                .any(|ev| ev["source"].as_str() == Some("watermark") && ev["confirmed"] == true);
        if !is_unconfirmed_wm_only {
            continue;
        }
        let stem = grouped[i]
            .name
            .trim_end_matches(['_', '-', '.', ' '])
            .to_lowercase();
        let stem_len = stem.chars().count();
        if stem_len < 3 {
            continue;
        }
        let mut best_target = (0..grouped.len())
            .filter(|&j| {
                j != i
                    && grouped[j].sources.iter().any(|s| s == "watermark")
                    && {
                        let target_lower = grouped[j].name.to_lowercase();
                        target_lower.chars().count() > stem_len && target_lower.starts_with(&stem)
                    }
            })
            .max_by_key(|&j| (grouped[j].name.chars().count(), j));
        if best_target.is_none() && stem_len >= 4 {
            let mut cross_matches = (0..grouped.len()).filter(|&j| {
                j != i
                    && grouped[j]
                        .sources
                        .iter()
                        .any(|s| s == "face" || s == "folder")
                    && {
                        let target_lower = grouped[j].name.to_lowercase();
                        target_lower.chars().count() > stem_len && target_lower.starts_with(&stem)
                    }
            });
            if let Some(first) = cross_matches.next()
                && cross_matches.next().is_none()
            {
                best_target = Some(first);
            }
        }
        merge_into[i] = best_target;
    }
    if merge_into.iter().any(Option::is_some) {
        let mut merged_entries: Vec<Option<Entry>> = grouped.into_iter().map(Some).collect();
        for i in 0..merged_entries.len() {
            let Some(mut target) = merge_into[i] else {
                continue;
            };
            while let Some(next) = merge_into[target] {
                if next == target {
                    break;
                }
                target = next;
            }
            if target != i
                && let Some(source_entry) = merged_entries[i].take()
                && let Some(target_entry) = merged_entries[target].as_mut()
            {
                target_entry.evidence.extend(source_entry.evidence);
            }
        }
        grouped = merged_entries.into_iter().flatten().collect();
    }
    for entry in &mut grouped {
        for ev in &mut entry.evidence {
            if ev.is_object() {
                ev["name"] = json!(entry.name);
            }
        }
    }
    let is_confirmed_wm = |e: &Entry| {
        e.evidence
            .iter()
            .any(|ev| ev["source"].as_str() == Some("watermark") && ev["confirmed"] == true)
    };
    let is_wm = |e: &Entry| e.sources.iter().any(|s| s == "watermark");
    let is_folder = |e: &Entry| e.sources.iter().any(|s| s == "folder");
    grouped.sort_by(|a, b| {
        (!is_confirmed_wm(a))
            .cmp(&(!is_confirmed_wm(b)))
            .then_with(|| (!is_wm(a)).cmp(&(!is_wm(b))))
            .then_with(|| (!is_folder(a)).cmp(&(!is_folder(b))))
            .then_with(|| (-(a.score.unwrap_or(0.0))).total_cmp(&(-(b.score.unwrap_or(0.0)))))
            .then_with(|| {
                if is_wm(a) && is_wm(b) {
                    b.name.chars().count().cmp(&a.name.chars().count())
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    let confirmed_wm_count = grouped.iter().filter(|e| is_confirmed_wm(e)).count();
    let values: Vec<Value> = grouped
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "sources": e.sources,
                "evidence": e.evidence,
                "score": e.score,
            })
        })
        .collect();
    let (kind, suggested) = if values.is_empty() {
        ("none", Value::Null)
    } else if confirmed_wm_count == 1 || values.len() == 1 {
        ("suggested", json!(values[0]["name"]))
    } else {
        ("conflict", Value::Null)
    };
    json!({
        "candidates": values,
        "kind": kind,
        "suggested": suggested,
    })
}

pub fn re_resolve_task_data(data: &mut Value) {
    re_resolve_task_data_with_rules(data, None, None);
}

pub fn re_resolve_task_data_with_rules(
    data: &mut Value,
    mappings: Option<&Value>,
    aliases: Option<&Value>,
) {
    re_resolve_task_data_with_rules_and_index(data, mappings, None, aliases);
}

pub fn re_resolve_task_data_with_rules_and_index(
    data: &mut Value,
    mappings: Option<&Value>,
    handle_index: Option<&HandleMappingIndex>,
    aliases: Option<&Value>,
) {
    re_resolve_task_data_with_rules_and_index_for_path(None, data, mappings, handle_index, aliases);
}

pub fn re_resolve_task_data_with_rules_and_index_for_path(
    path: Option<&str>,
    data: &mut Value,
    mappings: Option<&Value>,
    handle_index: Option<&HandleMappingIndex>,
    aliases: Option<&Value>,
) {
    re_resolve_task_data_with_rules_and_index_for_path_and_catalog(
        path,
        data,
        mappings,
        handle_index,
        aliases,
        None,
    );
}

pub fn re_resolve_task_data_with_rules_and_index_for_path_and_catalog(
    path: Option<&str>,
    data: &mut Value,
    mappings: Option<&Value>,
    handle_index: Option<&HandleMappingIndex>,
    aliases: Option<&Value>,
    active_index: Option<&ActivePersonTextIndex>,
) {
    let apply_jav = |d: &mut Value| {
        if let Some(jav) = crate::jav::derive_jav_signal(path.unwrap_or(""), d) {
            d["jav"] = jav;
        } else if let Some(obj) = d.as_object_mut() {
            obj.remove("jav");
        }
    };
    let structured = path.map(structured_filename_hints).unwrap_or_default();
    let has_watermark = data["watermark"]["candidates"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty());
    if let Some(mappings) = mappings
        && (has_watermark || !structured.is_empty())
    {
        let existing_folder = data["folder"].as_array().cloned().unwrap_or_default();
        let folder_slice = merge_folder_hints(existing_folder, structured);
        if !folder_slice.is_empty() {
            data["folder"] = json!(folder_slice);
        }
        let empty_aliases = json!({});
        let aliases_val = aliases.unwrap_or(&empty_aliases);
        let owned_index;
        let idx = match handle_index {
            Some(existing) => existing,
            None => {
                owned_index = handle_mapping_index(mappings);
                &owned_index
            }
        };
        let fresh_text = text_candidates_for_review(
            &data["watermark"],
            mappings,
            idx,
            &folder_slice,
            aliases_val,
            active_index,
            path.filter(|_| data["face"]["matches"].as_array().is_none_or(Vec::is_empty)),
        );
        data["text_candidates"] = json!(fresh_text);
        let mut combined = fresh_text;
        if let Some(face_matches) = data["face"]["matches"].as_array() {
            combined.extend(face_matches.iter().cloned());
        }
        let resolved = resolve_candidates(&combined);
        data["candidates"] = resolved["candidates"].clone();
        data["kind"] = resolved["kind"].clone();
        data["suggested"] = resolved["suggested"].clone();
        if resolved["suggested_kind"].is_string() {
            data["suggested_kind"] = resolved["suggested_kind"].clone();
        } else if let Some(obj) = data.as_object_mut() {
            obj.remove("suggested_kind");
        }
        apply_jav(data);
        return;
    }
    let had_channel_state = data["suggested_kind"].as_str() == Some("channel")
        || data["candidates"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(crate::model::is_channel_row))
        || data["text_candidates"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(crate::model::is_channel_row));
    if let Some(tc) = data.get_mut("text_candidates").and_then(Value::as_array_mut) {
        tc.retain(|row| !crate::model::is_channel_row(row));
    }
    if let Some(obj) = data.as_object_mut() {
        obj.remove("suggested_kind");
    }
    let Some(candidates) = data["candidates"].as_array() else {
        apply_jav(data);
        return;
    };
    if candidates.is_empty() {
        apply_jav(data);
        return;
    }
    if !candidates.iter().all(|c| c["evidence"].is_array()) {
        if had_channel_state {
            let mut raw_flat: Vec<Value> = Vec::new();
            if let Some(text_candidates) = data["text_candidates"].as_array() {
                raw_flat.extend(text_candidates.iter().cloned());
            }
            if let Some(face_matches) = data["face"]["matches"].as_array() {
                raw_flat.extend(face_matches.iter().cloned());
            }
            let flat = if !raw_flat.is_empty() {
                raw_flat
            } else {
                candidates
                    .iter()
                    .filter(|c| !crate::model::is_channel_row(c))
                    .cloned()
                    .collect()
            };
            let resolved = resolve_candidates(&flat);
            data["candidates"] = resolved["candidates"].clone();
            data["kind"] = resolved["kind"].clone();
            data["suggested"] = resolved["suggested"].clone();
        }
        apply_jav(data);
        return;
    }
    let mut raw_flat: Vec<Value> = Vec::new();
    if let Some(text_candidates) = data["text_candidates"].as_array() {
        raw_flat.extend(text_candidates.iter().cloned());
    }
    if let Some(face_matches) = data["face"]["matches"].as_array() {
        raw_flat.extend(face_matches.iter().cloned());
    }
    let flat = if !raw_flat.is_empty() {
        raw_flat
    } else {
        candidates
            .iter()
            .filter(|c| !crate::model::is_channel_row(c))
            .filter_map(|c| c["evidence"].as_array())
            .flatten()
            .filter(|ev| !crate::model::is_channel_row(ev))
            .cloned()
            .collect()
    };
    if flat.is_empty() && !had_channel_state {
        apply_jav(data);
        return;
    }
    let resolved = resolve_candidates(&flat);
    data["candidates"] = resolved["candidates"].clone();
    data["kind"] = resolved["kind"].clone();
    data["suggested"] = resolved["suggested"].clone();
    if let Some(obj) = data.as_object_mut() {
        obj.remove("suggested_kind");
    }
    apply_jav(data);
}

fn resolve_stage_data(
    config: &Config,
    stage: &str,
    vid: &str,
    path: &str,
    data: &mut Value,
) -> Result<(String, bool)> {
    let aliases = review::read(config, "person-renames.json", json!({}))?.1;
    if stage == "text" {
        let people = load_catalog(config, &aliases)?;
        let folder = merge_folder_hints(
            folder_hints(path, &people),
            structured_filename_hints(path),
        );
        let mappings = review::read(config, "watermarks/mappings.json", json!({}))?.1;
        let handle_index = handle_mapping_index(&mappings);
        let active_index = load_active_person_text_index(config, &aliases)?;
        let text_candidates = candidates_from_text_with_index_and_catalog(
            &data["watermark"],
            &mappings,
            &handle_index,
            &folder,
            &aliases,
            Some(&active_index),
        );
        let legacy = load_legacy_names(config, vid, &aliases)?;
        let derived_jav = crate::jav::derive_jav_signal(path, data);
        let skip = can_skip_face(&text_candidates, &legacy)
            || is_confirmed_jav_skip_face(derived_jav.as_ref(), &text_candidates);
        let resolved = resolve_candidates(&text_candidates);
        let next = if skip { "review" } else { "face_queued" };
        data["folder"] = json!(folder);
        data["text_candidates"] = json!(text_candidates);
        data["text_complete"] = json!(true);
        data["face_skipped"] = json!(skip);
        data["ready"] = json!(skip);
        data["kind"] = resolved["kind"].clone();
        data["candidates"] = resolved["candidates"].clone();
        data["suggested"] = resolved["suggested"].clone();
        if resolved["suggested_kind"].is_string() {
            data["suggested_kind"] = resolved["suggested_kind"].clone();
        } else if let Some(obj) = data.as_object_mut() {
            obj.remove("suggested_kind");
        }
        if let Some(jav) = derived_jav {
            data["jav"] = jav;
        } else if let Some(obj) = data.as_object_mut() {
            obj.remove("jav");
        }
        Ok((next.to_owned(), skip))
    } else {
        if let Some(matches) = data["face"]["matches"].as_array_mut() {
            for m in matches {
                if let Some(name) = m["name"].as_str() {
                    m["name"] = json!(canonical_person(name, &aliases));
                }
            }
        }
        let mut combined = data["text_candidates"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(matches) = data["face"]["matches"].as_array() {
            combined.extend(matches.iter().cloned());
        }
        let resolved = resolve_candidates(&combined);
        data["face_complete"] = json!(true);
        data["ready"] = json!(true);
        data["kind"] = resolved["kind"].clone();
        data["candidates"] = resolved["candidates"].clone();
        data["suggested"] = resolved["suggested"].clone();
        if resolved["suggested_kind"].is_string() {
            data["suggested_kind"] = resolved["suggested_kind"].clone();
        } else if let Some(obj) = data.as_object_mut() {
            obj.remove("suggested_kind");
        }
        Ok(("review".to_owned(), false))
    }
}

pub fn evaluate_rules(body: &Value) -> Result<Value> {
    match body["op"].as_str() {
        Some("folder_hints") => {
            let file = body["file"].as_str().unwrap_or("");
            let people: Vec<String> = body["people"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            Ok(json!(folder_hints(file, &people)))
        }
        Some("structured_filename_hints") => {
            let file = body["file"].as_str().unwrap_or("");
            Ok(json!(structured_filename_hints(file)))
        }
        Some("re_resolve") => {
            let tasks = body["tasks"]
                .as_array()
                .ok_or_else(|| invalid("缺少 tasks 列表"))?;
            let mappings = if body["mappings"].is_object() {
                body["mappings"].clone()
            } else {
                json!({})
            };
            let aliases = if body["aliases"].is_object() {
                body["aliases"].clone()
            } else {
                json!({})
            };
            let active_index = body["active_people"].as_array().map(|arr| {
                let active_names: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                let deleted: BTreeSet<String> = body["deleted"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                let mut channels: BTreeSet<String> = body["channels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                for entry in mappings.as_object().into_iter().flatten().map(|(_, v)| v) {
                    if entry["kind"].as_str() == Some("channel")
                        && let Some(creator) = entry["creator"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        channels.insert(creator.to_owned());
                    }
                }
                ActivePersonTextIndex::build(&active_names, &aliases, &deleted, &channels)
            });
            let handle_index = handle_mapping_index(&mappings);
            let mut results = Vec::with_capacity(tasks.len());
            for task in tasks {
                let mut data = task["data"].clone();
                re_resolve_task_data_with_rules_and_index_for_path_and_catalog(
                    task["path"].as_str(),
                    &mut data,
                    Some(&mappings),
                    Some(&handle_index),
                    Some(&aliases),
                    active_index.as_ref(),
                );
                results.push(json!({
                    "vid": task["vid"],
                    "data": data,
                }));
            }
            Ok(json!(results))
        }
        Some("auto_watermark_eval") => crate::auto_watermark::evaluate_rules_preview(body),
        Some("candidates_from_text") => {
            let folder: Vec<Value> = body["folder"].as_array().cloned().unwrap_or_default();
            let aliases = if body["aliases"].is_object() {
                body["aliases"].clone()
            } else {
                json!({})
            };
            Ok(json!(candidates_from_text(
                &body["watermark"],
                &body["mappings"],
                &folder,
                &aliases,
            )))
        }
        Some("can_skip_face") => {
            let candidates: Vec<Value> = body["candidates"].as_array().cloned().unwrap_or_default();
            let legacy: Vec<String> = body["legacy_names"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            Ok(json!(can_skip_face(&candidates, &legacy)))
        }
        Some("resolve_candidates") => {
            let candidates: Vec<Value> = body["candidates"].as_array().cloned().unwrap_or_default();
            Ok(resolve_candidates(&candidates))
        }
        Some("stage") => {
            let base = Path::new(
                body["base"]
                    .as_str()
                    .ok_or_else(|| invalid("缺少 base 路径"))?,
            )
            .to_path_buf();
            let config = Config {
                bind: "127.0.0.1:0".into(),
                base: base.clone(),
                media: base.clone(),
                ledger: base.join("ledger.db"),
                token: None,
                fixture: None,
                parity_root: None,
            };
            let task = &body["task"];
            let stage = task["stage"].as_str().unwrap_or("text");
            let old = task["data"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .or_else(|| task["data"].as_object().map(|m| Value::Object(m.clone())))
                .unwrap_or_else(|| json!({}));
            let mut data = old.clone();
            if stage == "text" {
                if let Some(obj) = data.as_object_mut() {
                    obj.remove("face");
                    obj.remove("face_complete");
                }
                data["watermark"] = body["data"]["watermark"].clone();
            } else {
                data["face"] = body["data"]["face"].clone();
            }
            let (next_stage, _) = resolve_stage_data(
                &config,
                stage,
                task["vid"].as_str().unwrap_or(""),
                task["path"].as_str().unwrap_or(""),
                &mut data,
            )?;
            Ok(json!({
                "data": data,
                "next_stage": next_stage,
            }))
        }
        _ => Err(invalid("未知规则计算操作")),
    }
}

pub fn validate(r: &Request) -> Result<()> {
    model::validate_id(&r.id)?;
    if !r.files.is_empty()
        || !r.person.is_empty()
        || !r.filename.is_empty()
        || r.target_person.is_some()
        || r.target_folder.is_some()
    {
        return Err(invalid("分析发布不能包含媒体操作"));
    }
    let s: Submission =
        serde_json::from_value(r.payload.clone().ok_or_else(|| invalid("缺少结果"))?)
            .map_err(|_| invalid("分析结果请求格式无效"))?;
    model::validate_id(&s.task.run_id)?;
    if s.operation_id != r.id
        || s.task.run_id != r.id
        || !matches!(s.task.stage.as_str(), "text" | "face")
        || s.next_stage
            .as_deref()
            .is_some_and(|n| !matches!(n, "review" | "face_queued"))
        || s.scope["vids"] != json!([s.task.vid])
        || s.version.is_empty()
        || !s.task.lease_expires_at.is_finite()
        || s.task.coordinator_generation.is_empty()
    {
        return Err(invalid("执行编号、阶段或范围无效"));
    }
    if s.task.stage == "text" && s.scope["all_watermark_rules"] != true {
        return Err(invalid("文字分析必须绑定完整账号规则快照"));
    }
    if s.task.stage == "face"
        && (s.next_stage.as_deref().is_some_and(|n| n != "review")
            || s.reference_input_version
                .as_deref()
                .is_none_or(str::is_empty))
    {
        return Err(invalid("人脸分析缺少参考输入版本"));
    }
    let data = s
        .data
        .as_object()
        .ok_or_else(|| invalid("分析数据不是对象"))?;
    const KEYS: &[&str] = &[
        "watermark",
        "folder",
        "text_candidates",
        "text_complete",
        "face_skipped",
        "face",
        "face_complete",
        "ready",
        "kind",
        "candidates",
        "suggested",
    ];
    if data.keys().any(|k| !KEYS.contains(&k.as_str()))
        || (s.task.stage == "text" && !s.data["watermark"].is_object())
        || (data.contains_key("text_complete") && s.data["text_complete"] != true)
        || (data.contains_key("ready")
            && (!s.data["ready"].is_boolean()
                || s.next_stage
                    .as_deref()
                    .is_some_and(|n| s.data["ready"] != json!(n == "review"))))
        || (data.contains_key("face_skipped") && !s.data["face_skipped"].is_boolean())
        || (data.contains_key("candidates") && !s.data["candidates"].is_array())
        || (data.contains_key("kind")
            && !matches!(
                s.data["kind"].as_str(),
                Some("none" | "suggested" | "conflict")
            ))
    {
        return Err(invalid("结果包含非分析字段或不一致的就绪状态"));
    }
    if s.task.stage == "face"
        && (!s.data["face"].is_object()
            || (data.contains_key("face_complete") && s.data["face_complete"] != true)
            || (data.contains_key("face_skipped") && s.data["face_skipped"] != false))
    {
        return Err(invalid("人脸阶段结果不完整"));
    }
    Ok(())
}
pub fn plan(_config: &Config, r: Request) -> Result<Plan> {
    validate(&r)?;
    Ok(Plan {
        id: r.id.clone(),
        action: r.action.clone(),
        person: String::new(),
        target_person: String::new(),
        request: r,
        version: String::new(),
        files: vec![],
        total_bytes: 0,
        directories: vec![],
        metadata_version: String::new(),
        ledger_version: String::new(),
        execution: Some(ExecutionIntent {
            scopes: vec![],
            failure_policy: FailurePolicy::StopIrreversible,
            stores: AffectedStores {
                faces: false,
                jobs: true,
                ledger: false,
            },
            data: json!({"publication_schema":1,"commit_only":true}),
            result: json!({}),
        }),
    })
}
pub fn snapshot() -> DomainSnapshot {
    DomainSnapshot {
        metadata: metadata::Snapshot {
            record_deltas: vec![],
            artifact_documents: vec![],
            faces_delta: None,
            jobs_delta: None,
        },
        ledger: None,
    }
}
pub fn execute(engine: &mut Engine, body: Value) -> Result<Value> {
    let id = required(&body, "operation_id")?.to_owned();
    model::validate_id(&id)?;
    let request = Request {
        id,
        action: "processing-result".into(),
        person: String::new(),
        files: vec![],
        filename: String::new(),
        target_person: None,
        target_folder: None,
        payload: Some(body),
    };
    let plan: Plan = serde_json::from_value(engine.preview(request)?)?;
    if engine
        .store
        .get(&plan.id)?
        .is_some_and(|r| matches!(r.status.as_str(), "recovery_needed" | "rolling_back"))
    {
        engine.reconcile_request(plan.request.clone(), Some(plan.version.clone()))?;
    }
    engine.apply(plan.request, plan.version)
}
fn open(config: &Config) -> Result<rusqlite::Connection> {
    db::open(&config.base.join("processing/processing.db"))
}
fn open_readonly(config: &Config) -> Result<rusqlite::Connection> {
    db::open_readonly(&config.base.join("processing/processing.db"))
}
fn receipt(
    conn: &rusqlite::Connection,
    id: &str,
    signature: Option<&str>,
) -> Result<Option<Value>> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='_face_admin_processing_results')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT signature,result FROM _face_admin_processing_results WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(sig, raw)| {
        if signature.is_some_and(|s| s != sig) {
            return Err(stale("发布回执与原请求不一致"));
        }
        Ok(serde_json::from_str(&raw)?)
    })
    .transpose()
}
fn row(conn: &rusqlite::Connection, sql: &str, id: &str) -> Result<Value> {
    db::rows(conn, sql, [id])?
        .into_iter()
        .next()
        .ok_or_else(|| stale("任务或执行记录已不存在"))
}
fn current_db(conn: &rusqlite::Connection, s: &Submission) -> Result<Value> {
    let t = row(conn, "SELECT * FROM tasks WHERE vid=?", &s.task.vid)?;
    for (key, expected) in [
        ("vid", &s.task.vid),
        ("path", &s.task.path),
        ("mtime_ns", &s.task.mtime_ns),
        ("stage", &s.task.stage),
        ("run_id", &s.task.run_id),
        ("batch_id", &s.task.batch_id),
        ("coordinator_generation", &s.task.coordinator_generation),
    ] {
        if t[key] != *expected {
            return Err(stale("任务租约、路径或执行阶段已变化"));
        }
    }
    let now: f64 = conn.query_row("SELECT unixepoch('now','subsec')", [], |r| r.get(0))?;
    if review::number(&t["size"]) != Some(s.task.size as i64)
        || review::number(&t["manual"]) != Some(0)
        // A heartbeat can extend this same run after its immutable request was built.
        // The live row fences expiry, while run ID and generation fence replacement.
        || s.task.lease_expires_at <= 0.0
        || t["lease_expires_at"]
            .as_f64()
            .is_none_or(|expiry| expiry <= now || expiry < s.task.lease_expires_at)
    {
        return Err(stale("任务已由人工接管或租约已失效"));
    }
    let generation: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key='coordinator_generation'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let current_gen = generation
        .map(|g| match serde_json::from_str::<Value>(&g) {
            Ok(Value::String(s)) => s,
            Ok(Value::Number(n)) => n.to_string(),
            _ => g.trim_matches('"').to_string(),
        })
        .unwrap_or_default();
    if current_gen != s.task.coordinator_generation {
        return Err(stale("协调器已更换执行代次"));
    }
    let run = row(
        conn,
        "SELECT * FROM processing_runs WHERE id=?",
        &s.task.run_id,
    )?;
    if run["vid"] != s.task.vid
        || run["batch_id"] != s.task.batch_id
        || run["stage"] != s.task.stage
        || run["status"] != "running"
    {
        return Err(stale("执行回执已结束或不属于此任务"));
    }
    let members = db::rows(
        conn,
        "SELECT * FROM batch_items WHERE batch_id=? AND vid=?",
        params![s.task.batch_id, s.task.vid],
    )?;
    if members.len() != 1
        || members[0]["path"] != s.task.path
        || review::number(&members[0]["size"]) != Some(s.task.size as i64)
        || members[0]["mtime_ns"] != s.task.mtime_ns
        || review::number(&members[0]["excluded"]) != Some(0)
    {
        return Err(stale("批次成员或文件版本已变化"));
    }
    Ok(t)
}
fn current_external(config: &Config, s: &Submission) -> Result<()> {
    // validate() binds the scope to this one video. Rebuild the reader at each publication gate.
    let vids = BTreeSet::from([s.task.vid.clone()]);
    let reader = shared_metadata::MaterialReader::new_for_vids(config, Some(&vids))?;
    if reader.handled(&s.task.vid) {
        return Err(stale("视频已由人工处理"));
    }
    if reader.source_changed(config, &s.task.vid, &s.task.path) {
        return Err(stale("稳定视频编号的当前路径已变化"));
    }
    let stat = review::safe_source(config, &s.task.path)?;
    if stat.len() != s.task.size || files::mtime_ns(&stat) != s.task.mtime_ns {
        return Err(stale("源文件指纹已变化"));
    }
    shared_metadata::verify_material_version(reader.state(config, &s.scope)?, &s.version)?;
    if let Some(version) = &s.reference_input_version
        && shared_metadata::analysis_state(config)?["version"] != *version
    {
        return Err(stale("参考模型输入已变化"));
    }
    Ok(())
}
fn current(conn: &rusqlite::Connection, config: &Config, s: &Submission) -> Result<Value> {
    let t = current_db(conn, s)?;
    current_external(config, s)?;
    Ok(t)
}
pub fn artifact_hash(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    if fs::canonicalize(path)? != path || !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("特征缓存路径无效"));
    }
    let mut file = fs::File::open(path)?;
    let before = file.metadata()?;
    if before.len() > 256 * 1024 * 1024 {
        return Err(invalid("特征缓存超过 256 MiB"));
    }
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    let after = file.metadata()?;
    if files::identity(&before) != files::identity(&after)
        || files::identity(&after) != files::identity(&fs::metadata(path)?)
    {
        return Err(stale("读取期间特征缓存已改变"));
    }
    Ok(format!("{:x}", digest.finalize()))
}
/// Reference-building token includes receipt-backed and legacy cache bytes for assigned videos.
/// Legacy identity/NPZ compatibility validation remains with the model loader.
pub fn assigned_reference_inputs(config: &Config) -> Result<Value> {
    let queue = review::read(config, "integration-queue.json", json!([]))?.1;
    let history = review::read(config, "archive-history.json", json!([]))?.1;
    reference_inputs_for(config, &assigned_vids(&queue, &history))
}

pub(crate) fn assigned_vids(queue: &Value, history: &Value) -> BTreeSet<String> {
    let queued = queue.as_array().into_iter().flatten();
    let archived = history
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["undone"] != true);
    queued
        .chain(archived)
        .filter(|r| r["file_state"] != "staged" && !crate::model::is_channel_row(r))
        .filter_map(|r| r["vid"].as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn reference_inputs_for(config: &Config, assigned: &BTreeSet<String>) -> Result<Value> {
    if assigned.is_empty() {
        return Ok(json!([]));
    }
    use sha2::{Digest, Sha256};
    let mut out = vec![];
    for vid in assigned {
        let name = format!("{:x}.npz", Sha256::digest(vid.as_bytes()));
        let path = config.base.join("processing/faces").join(name);
        let digest = match artifact_hash(&path) {
            Ok(value) => json!(value),
            Err(e) if e.code == "source_changed" => json!({"missing":true}),
            Err(e) => return Err(e),
        };
        out.push(json!({"vid":vid,"legacy_cache":path,"digest":digest}));
    }
    if !config.base.join("processing/processing.db").exists() {
        return Ok(Value::Array(out));
    }
    let conn = open_readonly(config)?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='_face_admin_processing_results')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(Value::Array(out));
    }
    let attempts_dir = config.base.join("processing/attempts");
    let mut by_vid: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    let mut query = conn.prepare(
        "SELECT id,json_extract(result,'$.vid'),result FROM _face_admin_processing_results WHERE json_type(result,'$.vid')='text' AND json_type(result,'$.data.face.feature_cache')='text' ORDER BY id",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let vid: String = row.get(1)?;
        if !assigned.contains(&vid) {
            continue;
        }
        let id: String = row.get(0)?;
        let raw: String = row.get(2)?;
        let result: Value = serde_json::from_str(&raw)?;
        if let Some(path) = result["data"]["face"]["feature_cache"].as_str() {
            if !Path::new(path).starts_with(&attempts_dir) {
                continue;
            }
            let digest = match artifact_hash(Path::new(path)) {
                Ok(v) => json!(v),
                Err(e) if e.code == "source_changed" => json!({"missing":true}),
                Err(e) => return Err(e),
            };
            by_vid.entry(vid).or_default().push(json!({
                "id": id,
                "task": result["task"],
                "source_identity": result["source_identity"],
                "face_version": result["data"]["face"]["version"],
                "path": path,
                "expected": result["data"]["face"]["feature_cache_sha256"],
                "current": digest,
            }));
        }
    }
    for vid in assigned {
        if let Some(entries) = by_vid.remove(vid) {
            out.extend(entries);
        }
    }
    Ok(Value::Array(out))
}
fn artifact(
    config: &Config,
    conn: &rusqlite::Connection,
    s: &Submission,
    old: &Value,
    path: &str,
    field: &str,
) -> Result<()> {
    let p = Path::new(path);
    let root = config.base.join("processing/attempts");
    let relative = match p.strip_prefix(&root) {
        Ok(r) => r,
        Err(_) => {
            // Old caches are accepted only as exact previously visible task evidence.
            if field == "feature_cache" && old["face"][field] == path
                || field == "thumbs"
                    && old["face"]["thumbs"]
                        .as_array()
                        .is_some_and(|a| a.contains(&json!(path)))
            {
                return Ok(());
            }
            return Err(invalid("分析附件超出执行产物目录"));
        }
    };
    let parts: Vec<_> = relative.components().collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        || fs::canonicalize(p)? != p
        || !fs::metadata(p)?.is_file()
    {
        return Err(invalid("分析附件路径无效"));
    }
    let attempt = parts[0]
        .as_os_str()
        .to_str()
        .ok_or_else(|| invalid("附件执行编号无效"))?;
    model::validate_id(attempt)?;
    if attempt != s.task.run_id {
        let saved =
            receipt(conn, attempt, None)?.ok_or_else(|| stale("缓存附件尚未通过原生发布"))?;
        for key in ["vid", "path", "size", "mtime_ns"] {
            if saved["task"][key] != serde_json::to_value(&s.task)?[key] {
                return Err(stale("缓存附件属于其他文件版本"));
            }
        }
        if saved["data"]["face"]["version"] != s.data["face"]["version"] {
            return Err(stale("缓存模型版本已变化"));
        }
        if field == "feature_cache" && saved["data"]["face"][field] != path
            || field == "thumbs"
                && !saved["data"]["face"]["thumbs"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!(path)))
        {
            return Err(stale("缓存附件不在原发布范围"));
        }
    }
    Ok(())
}
fn prepare_data(
    config: &Config,
    conn: &rusqlite::Connection,
    s: &Submission,
    task: &Value,
) -> Result<(Value, Option<Value>, String)> {
    let old = review::task_data(task)?;
    let mut data = s.data.clone();
    if s.task.stage == "text" {
        data.as_object_mut().unwrap().remove("face");
        data.as_object_mut().unwrap().remove("face_complete");
    } else {
        if old["text_complete"] != true || !old["watermark"].is_object() {
            return Err(stale("人脸结果不能覆盖文字阶段证据"));
        }
        for field in [
            "watermark",
            "folder",
            "text_candidates",
            "text_complete",
            "face_skipped",
        ] {
            if s.data.get(field).is_some_and(|v| v != &old[field]) {
                return Err(stale("人脸结果不能覆盖文字阶段证据"));
            }
            data[field] = old[field].clone();
        }
        required(&data["face"], "version")?;
        required(&data["face"], "reference_version")?;
        if let Some(path) = data["face"]["feature_cache"].as_str() {
            artifact(config, conn, s, &old, path, "feature_cache")?;
            if data["face"]["feature_cache_sha256"] != artifact_hash(Path::new(path))? {
                return Err(stale("特征缓存内容校验失败"));
            }
        }
        for value in data["face"]["thumbs"]
            .as_array()
            .ok_or_else(|| invalid("缩略图列表无效"))?
        {
            artifact(
                config,
                conn,
                s,
                &old,
                value.as_str().ok_or_else(|| invalid("缩略图路径无效"))?,
                "thumbs",
            )?
        }
        for candidate in data["face"]["matches"]
            .as_array()
            .ok_or_else(|| invalid("人脸候选列表无效"))?
        {
            if let Some(path) = candidate["thumb"].as_str() {
                artifact(config, conn, s, &old, path, "thumbs")?
            }
        }
    }
    let watermark = &data["watermark"];
    if !watermark.is_object()
        || watermark["vid"] != s.task.vid
        || watermark["path"] != s.task.path
        || watermark["size"].as_u64() != Some(s.task.size)
        || watermark["mtime_ns"] != s.task.mtime_ns
        || watermark["status"] != "done"
        || !watermark["candidates"].is_array()
    {
        return Err(invalid("文字证据与源文件不匹配"));
    }
    required(watermark, "pipeline")?;
    if let Some(attempt) = watermark["artifact_attempt"].as_str() {
        model::validate_id(attempt)?;
        if attempt != s.task.run_id {
            let previous =
                receipt(conn, attempt, None)?.ok_or_else(|| stale("文字缓存尚未发布"))?;
            // A face refresh inherits the task's separately receipted visual evidence.
            // It must still match every field in the original OCR receipt.
            let mut expected = previous["data"]["watermark"].clone();
            let overlay = &watermark["static_overlay"];
            if s.task.stage == "face"
                && expected["static_overlay"].is_null()
                && let Some(id) = overlay["artifact_attempt"].as_str()
            {
                let accepted = receipt(conn, id, None)?.ok_or_else(|| stale("缺少叠图回执"))?;
                if accepted["accepted"] != true || accepted["stage"] != "static_overlay"
                    || accepted["vid"] != s.task.vid
                {
                    return Err(stale("叠图回执无效"));
                }
                expected["static_overlay"] = accepted["data"]["watermark"]["static_overlay"].clone();
            }
            if expected != *watermark {
                return Err(stale("文字缓存与回执不一致"));
            }
        }
    } else if old["watermark"] != *watermark
        && document(config)?.get(&s.task.vid) != Some(watermark)
    {
        return Err(invalid("文字产物缺少执行编号"));
    }
    for candidate in watermark["candidates"].as_array().unwrap() {
        let key = required(candidate, "key")?;
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("文字候选编号无效"));
        }
        if let Some(evidence) = candidate["evidence"].as_str() {
            if !evidence.ends_with(".jpg")
                || !evidence
                    .trim_end_matches(".jpg")
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                return Err(invalid("文字证据路径无效"));
            }
            let path = if let Some(attempt) = watermark["artifact_attempt"].as_str() {
                config
                    .base
                    .join("processing/attempts")
                    .join(attempt)
                    .join("watermarks/evidence")
                    .join(evidence)
            } else {
                config.base.join("watermarks/evidence").join(evidence)
            };
            if fs::canonicalize(&path)? != path || !fs::metadata(&path)?.is_file() {
                return Err(invalid("文字证据附件无效"));
            }
        }
    }
    let (next_stage, skip) =
        resolve_stage_data(config, &s.task.stage, &s.task.vid, &s.task.path, &mut data)?;
    if s.task.stage == "text" {
        if s.data
            .get("face_skipped")
            .is_some_and(|v| v != &json!(skip))
            || s.data.get("ready").is_some_and(|v| v != &json!(skip))
            || s.next_stage.as_deref().is_some_and(|n| n != next_stage)
        {
            return Err(invalid("文字阶段完成标记不一致"));
        }
    } else {
        data["face_skipped"] = json!(false);
    }
    let input = data["face"]["unknown_group_input"].clone();
    if let Some(face) = data.get_mut("face").and_then(Value::as_object_mut) {
        face.remove("unknown_group_input");
    }
    let group = if !input.is_null() {
        if s.task.stage != "face"
            || input["version"] != data["face"]["version"]
            || !data["face"]["matches"].as_array().unwrap().is_empty()
        {
            return Err(invalid("未知人脸分组输入不匹配"));
        }
        let vector = input["embedding"]
            .as_array()
            .filter(|v| v.len() == 512)
            .ok_or_else(|| invalid("人脸向量必须为 512 维"))?;
        let mut vector: Vec<f32> = vector
            .iter()
            .map(|v| {
                v.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f as f32)
                    .filter(|f| f.is_finite())
                    .ok_or_else(|| invalid("无效人脸向量"))
            })
            .collect::<Result<_>>()?;
        let norm = vector
            .iter()
            .map(|x| (*x as f64).powi(2))
            .sum::<f64>()
            .sqrt();
        if norm < 1e-9 {
            return Err(invalid("人脸向量为零"));
        }
        for x in &mut vector {
            *x = (*x as f64 / norm) as f32;
        }
        let mut handled = BTreeSet::new();
        for name in ["integration-queue.json", "archive-history.json"] {
            for r in review::read(config, name, json!([]))?.1.as_array().unwrap() {
                if name == "archive-history.json" && r["undone"] == true {
                    continue;
                }
                if let Some(id) = r["vid"].as_str() {
                    handled.insert(id.to_owned());
                }
            }
        }
        let mut active = BTreeSet::new();
        for row in db::rows(
            conn,
            "SELECT vid,data FROM tasks WHERE stage IN ('review','face') AND manual=0 AND json_extract(data,'$.kind')='none'",
            [],
        )? {
            if !row["vid"].as_str().is_some_and(|id| handled.contains(id))
                && let Some(id) = review::task_data(&row)?["face"]["unknown_group"].as_str()
            {
                active.insert(id.to_owned());
            }
        }
        let mut best = 0.60f64;
        let mut chosen = None;
        for row in db::rows(
            conn,
            "SELECT * FROM face_groups WHERE version=? ORDER BY id",
            [required(&input, "version")?],
        )? {
            if !row["id"].as_str().is_some_and(|id| active.contains(id)) {
                continue;
            }
            let bytes: Vec<u8> = serde_json::from_value(row["embedding"]["$blob"].clone())?;
            if bytes.len() != 2048 {
                return Err(Error::new(
                    503,
                    "analysis_contract",
                    "已保存的人脸分组向量无效",
                ));
            }
            let other: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
                .collect();
            if other.iter().any(|x| !x.is_finite()) {
                return Err(Error::new(503, "analysis_contract", "人脸分组向量损坏"));
            }
            let norm = other
                .iter()
                .map(|x| (*x as f64).powi(2))
                .sum::<f64>()
                .sqrt();
            if norm < 1e-9 {
                continue;
            }
            let score = vector
                .iter()
                .zip(&other)
                .map(|(a, b)| *a as f64 * *b as f64)
                .sum::<f64>()
                / norm;
            if score >= best {
                best = score;
                chosen = row["id"].as_str().map(str::to_owned)
            }
        }
        if let Some(id) = chosen {
            data["face"]["unknown_group"] = json!(id);
            None
        } else {
            let id = model::hash(&json!([
                s.task.vid,
                s.task.mtime_ns,
                input["version"],
                s.task.run_id
            ]))[..16]
                .to_owned();
            data["face"]["unknown_group"] = json!(id);
            Some(json!({"id":id,"version":input["version"],"embedding":vector}))
        }
    } else {
        if data["face"].is_object() {
            data["face"]["unknown_group"] = Value::Null;
        }
        None
    };
    if data["face"].is_object() {
        data["face"]["source_identity"] =
            files::identity(&review::safe_source(config, &s.task.path)?);
    }
    Ok((data, group, next_stage))
}
fn document(config: &Config) -> Result<Value> {
    Ok(review::read(config, "watermarks/results.json", json!({}))?.1)
}
fn patch_document(config: &Config, e: &Evidence, rollback: bool) -> Result<()> {
    let expected = if rollback { &e.after } else { &e.before };
    let target = if rollback { &e.before } else { &e.after };
    if expected == target {
        return Ok(());
    }
    let mut current = document(config)?;
    let actual = current.get(&e.vid).cloned();
    if actual == *target {
        return Ok(());
    }
    if actual != *expected {
        return Err(stale("当前视频文字结果已被外部改变，保留现场"));
    }
    if let Some(value) = target {
        current[&e.vid] = value.clone();
    } else {
        current.as_object_mut().unwrap().remove(&e.vid);
    }
    let path = config.base.join("watermarks/results.json");
    fs::create_dir_all(path.parent().unwrap())?;
    files::atomic_write(&path, serde_json::to_string_pretty(&current)?.as_bytes())
}
fn finish(engine: &mut Engine, plan: &Plan, e: &Evidence) -> Result<Value> {
    let result = receipt(&open_readonly(&engine.config)?, &plan.id, Some(&plan.version))?
        .ok_or_else(|| Error::new(503, "outcome_unknown", "分析事务回执尚未确认"))?;
    // No task before/after comparison: a later stage, coordinator restart or human action is valid.
    if e.after.is_some() && document(&engine.config)?.get(&e.vid).cloned() != e.after {
        return Err(Error::new(
            503,
            "recovery_required",
            "已提交分析的文字发布结果被外部改变",
        ));
    }
    crate::fault::checkpoint(&engine.config, "processing_final_receipt_intent")?;
    engine.store.complete(plan, &result)?;
    Ok(result)
}
fn resolve(
    engine: &mut Engine,
    plan: &Plan,
    e: &Evidence,
    gate: WriteGate,
    cause: Option<Error>,
) -> Result<Value> {
    let result = (|| {
        if receipt(&open_readonly(&engine.config)?, &plan.id, Some(&plan.version))?.is_some() {
            return finish(engine, plan, e);
        }
        patch_document(&engine.config, e, true)?;
        let failure = Error::new(
            409,
            "publication_aborted",
            format!(
                "分析结果未提交，原文字结果已保留：{}",
                cause
                    .as_ref()
                    .map(|e| e.error.as_str())
                    .unwrap_or("发布进程中断")
            ),
        );
        engine.store.rolled_back(&plan.id, &failure)?;
        Err(failure)
    })();
    match result {
        Ok(value) => {
            gate.release()?;
            if value["next_stage"] == "review" || value["data"]["ready"] == true {
                engine.notify_auto_archive(&e.vid);
            }
            Ok(value)
        }
        Err(e)
            if e.status == 409
                && engine
                    .store
                    .get(&plan.id)?
                    .is_some_and(|r| r.status == "rolled_back") =>
        {
            gate.release()?;
            Err(e)
        }
        Err(e) => {
            let failure = Error::new(
                503,
                "recovery_required",
                format!("分析发布需要核对，保留写锁：{}", e.error),
            );
            engine.store.fail(&plan.id, &failure, true)?;
            Err(failure)
        }
    }
}
pub fn recover(engine: &mut Engine, plan: &Plan, gate: WriteGate) -> Result<()> {
    let e: Evidence = serde_json::from_value(
        engine
            .store
            .evidence(&plan.id)?
            .ok_or_else(|| stale("缺少分析发布证据"))?,
    )?;
    match resolve(engine, plan, &e, gate, None) {
        Ok(_) => Ok(()),
        Err(e) if e.code == "publication_aborted" => Ok(()),
        Err(e) => Err(e),
    }
}
pub fn apply(engine: &mut Engine, plan: &Plan, gate: WriteGate) -> Result<Value> {
    let s = submission(plan)?;
    // Phase 1: prepare and verify without holding a processing.db write lock.
    let (e, prepared_task_data) = {
        let ro = match open_readonly(&engine.config) {
            Ok(c) => c,
            Err(e) => {
                gate.release()?;
                return Err(e);
            }
        };
        let prepared = (|| -> Result<(Evidence, Value)> {
            let task = current(&ro, &engine.config, &s)?;
            let task_data = task["data"].clone();
            let (data, group, next_stage) = prepare_data(&engine.config, &ro, &s, &task)?;
            let before = document(&engine.config)?.get(&s.task.vid).cloned();
            let after = if s.task.stage == "text" {
                Some(data["watermark"].clone())
            } else {
                before.clone()
            };
            Ok((
                Evidence {
                    gate: gate.evidence()?,
                    vid: s.task.vid.clone(),
                    before,
                    after,
                    group,
                    result: json!({"ok":true,"accepted":true,"id":plan.id,"vid":s.task.vid,"run_id":s.task.run_id,"stage":s.task.stage,"next_stage":next_stage,"task":s.task,"source_identity":files::identity(&review::safe_source(&engine.config,&s.task.path)?),"data":data}),
                },
                task_data,
            ))
        })();
        match prepared {
            Ok(v) => v,
            Err(error) => {
                drop(ro);
                gate.release()?;
                return Err(error);
            }
        }
    };
    if let Err(error) = engine.store.admit(plan, serde_json::to_value(&e)?) {
        let failure = Error::new(
            503,
            "recovery_required",
            format!("分析意图持久化结果未知：{error}"),
        );
        let _ = engine.store.fail(&plan.id, &failure, true);
        return Err(failure);
    }
    let attempted = (|| -> Result<()> {
        crate::fault::checkpoint(&engine.config, "processing_admitted")?;
        engine.store.step(
            &plan.id,
            "running",
            "processing_json_intent",
            json!({"vid":s.task.vid}),
        )?;
        patch_document(&engine.config, &e, false)?;
        crate::fault::checkpoint(&engine.config, "processing_json_published")?;
        // Re-check external state & feature cache before acquiring the short DB write lock.
        current_external(&engine.config, &s)?;
        let data = &e.result["data"];
        let next_stage = required(&e.result, "next_stage")?;
        if let Some(path) = data["face"]["feature_cache"].as_str()
            && data["face"]["feature_cache_sha256"] != artifact_hash(Path::new(path))?
        {
            return Err(stale("发布期间特征缓存已变化"));
        }
        let mut conn = open(&engine.config)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let latest_task = current_db(&tx, &s)?;
        if latest_task["data"] != prepared_task_data {
            return Err(stale("任务分析数据在发布期间已变化"));
        }
        let now: f64 = tx.query_row("SELECT unixepoch('now','subsec')", [], |r| r.get(0))?;
        let execution = if s.task.stage == "face" {
            data["face"]["execution"].clone()
        } else {
            data["watermark"]["execution"].clone()
        };
        let execution = if execution.is_object() {
            execution
        } else {
            json!({"backend":"unknown","cache_reused":true})
        };
        tx.execute(
            "UPDATE tasks SET data=?,stage=?,error=NULL,next_retry=0,updated_at=? WHERE vid=?",
            params![serde_json::to_string(data)?, next_stage, now, s.task.vid],
        )?;
        if tx.execute("UPDATE processing_runs SET status='done',error=NULL,finished_at=?,execution=? WHERE id=? AND status='running'",params![now,serde_json::to_string(&execution)?,s.task.run_id])?!=1{return Err(stale("执行回执已结束"))}
        let text = data["text_complete"] == true;
        let skipped = data["face_skipped"] == true;
        let face = data["face_complete"] == true;
        let ready = data["ready"] == true;
        tx.execute("UPDATE batch_items SET text_done=?,face_required=?,face_done=?,face_skipped=?,completed=?,completed_at=CASE WHEN ? THEN ? ELSE NULL END WHERE batch_id=? AND vid=? AND completed=0",params![text,if text{Some(!skipped)}else{None},face,skipped,ready,ready,now,s.task.batch_id,s.task.vid])?;
        tx.execute(
            "INSERT INTO events(at,vid,kind,message) VALUES(?,?,?,?)",
            params![
                now,
                s.task.vid,
                if ready { "ready" } else { "stage_complete" },
                if ready {
                    "分析完成，等待人工确认"
                } else {
                    "文字线索完成，等待人脸分析"
                }
            ],
        )?;
        if let Some(group) = &e.group {
            let vector: Vec<f32> = serde_json::from_value(group["embedding"].clone())?;
            let bytes: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
            tx.execute(
                "INSERT INTO face_groups(id,version,embedding) VALUES(?,?,?)",
                params![required(group, "id")?, required(group, "version")?, bytes],
            )?;
        }
        let has_receipt_table: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_face_admin_processing_results')",
            [],
            |r| r.get(0),
        )?;
        if !has_receipt_table {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS _face_admin_processing_results(id TEXT PRIMARY KEY,signature TEXT NOT NULL,result TEXT NOT NULL); CREATE INDEX IF NOT EXISTS idx_proc_results_vid ON _face_admin_processing_results(json_extract(result,'$.vid'));")?;
        }
        tx.execute(
            "INSERT INTO _face_admin_processing_results(id,signature,result) VALUES(?,?,?)",
            params![plan.id, plan.version, serde_json::to_string(&e.result)?],
        )?;
        crate::fault::checkpoint(&engine.config, "processing_db_commit_intent")?;
        tx.commit()?;
        drop(conn);
        crate::fault::checkpoint(&engine.config, "processing_db_committed")?;
        Ok(())
    })();
    resolve(engine, plan, &e, gate, attempted.err())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_filename_byline_requires_independent_watermark_support() {
        let resolve = |file: &str, readings: &[&str], face: Value, mappings: Value| {
            let marks: Vec<_> = readings
                .iter()
                .map(|text| {
                    json!({
                        "key":text, "kind":"text", "text":text, "token":text,
                        "platform":"unknown", "frames":2, "score":0.91
                    })
                })
                .collect();
            evaluate_rules(&json!({
                "op":"re_resolve", "active_people":["KnownArtist"], "channels":["SomeChannel"],
                "deleted":["GoneArtist"], "mappings":mappings, "tasks":[{
                    "path":file, "data":{"kind":"none","watermark":{"candidates":marks},"face":{"matches":face}}
                }]
            })).unwrap()[0]["data"].clone()
        };
        let read = |file: &str, marks: &[&str]| resolve(file, marks, json!([]), json!({}));
        for file in [
            "DreamlikeUwU cosplay Sakamata Chloe (1).mp4",
            "DreamlikeUwU_cosplay_Genshin_4.mp4",
        ] {
            let data = read(file, &["Oreaml", "Dreamlikeuwu", "ikelwu"]);
            assert_eq!(data["suggested"], "DreamlikeUwU");
            assert_eq!(data["kind"], "suggested");
            let evidence = &data["candidates"][0]["evidence"][0];
            assert_eq!(evidence["filename_match"], true);
            assert_eq!(evidence["confirmed"], false);
            assert!(!can_skip_face(
                data["text_candidates"].as_array().unwrap(),
                &[]
            ));
        }
        let file = "DreamlikeUwU_cosplay_Genshin_2.mp4";
        let corrected = read(file, &["Oreamlikeuwu", "Dreamlikeuwt"]);
        assert_eq!(corrected["suggested"], "DreamlikeUwU");
        assert_eq!(
            corrected["candidates"][0]["evidence"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for marks in [
            vec!["Oreamlikeuwu"],
            vec!["Oreamlikeuwu", "Xreamlikeuwu"],
            vec!["Oreaml", "ikelwu"],
        ] {
            assert_eq!(read(file, &marks)["kind"], "none");
        }
        for word in [
            "onlyfans",
            "myfans",
            "patreon",
            "cosplay",
            "hololive",
            "genshin",
            "cosplaytele.com",
            "Oreaml",
            "ikelwu",
            "SomeChannel",
            "GoneArtist",
            "MarioBase",
            "12345678",
        ] {
            assert_eq!(
                read(&format!("{word} (1).mp4"), &[word])["kind"],
                "none",
                "{word}"
            );
        }
        assert_eq!(
            read("From-SomeArtist/1 (1).mp4", &["SomeArtist"])["kind"],
            "none"
        );
        assert_eq!(
            read("AnotherArtist_clip.mp4", &["anotherartist"])["suggested"],
            "AnotherArtist"
        );
        assert_eq!(
            read("KnownArtist_clip.mp4", &["knownartist"])["suggested"],
            "KnownArtist"
        );
        let face = json!([{"name":"KnownArtist","source":"face","score":0.85}]);
        assert_eq!(
            resolve(file, &["Dreamlikeuwu"], face, json!({}))["suggested"],
            "KnownArtist"
        );
        let source = json!({"Dreamlikeuwu":{"kind":"source"}});
        assert_eq!(
            resolve(file, &["Dreamlikeuwu"], json!([]), source)["kind"],
            "none"
        );
        let known = json!({"OtherMark":{"kind":"person","creator":"KnownArtist"}});
        assert_eq!(
            resolve(file, &["Dreamlikeuwu", "OtherMark"], json!([]), known)["suggested"],
            "KnownArtist"
        );
    }

    #[test]
    fn folder_hints_and_unconfirmed_handle_cannot_skip_faces() {
        let hints = folder_hints("/media/Alice/movie.mp4", &["Alice".into()]);
        assert_eq!(hints[0]["name"], "Alice");
        assert!(!can_skip_face(&hints, &[]));
        let mark = json!({
            "candidates": [{
                "key": "a",
                "text": "@Alice",
                "token": "@Alice",
                "platform": "unknown",
                "kind": "account"
            }]
        });
        let proposed = candidates_from_text(&mark, &json!({}), &hints, &json!({}));
        assert!(!can_skip_face(&proposed, &[]));
        let confirmed = candidates_from_text(
            &mark,
            &json!({"a": {"kind": "person", "creator": "Alice"}}),
            &hints,
            &json!({}),
        );
        assert!(can_skip_face(&confirmed, &[]));
        assert!(!can_skip_face(&confirmed, &["Bob".into()]));
        let mut with_bob = confirmed.clone();
        with_bob.push(json!({"name": "Bob", "source": "folder"}));
        assert!(!can_skip_face(&with_bob, &[]));
        assert_eq!(
            candidates_from_text(&mark, &json!({"a": {"kind": "source"}}), &[], &json!({})),
            Vec::<Value>::new()
        );
    }

    #[test]
    fn multiple_candidates_resolve_with_watermark_priority() {
        let resolved = resolve_candidates(&[
            json!({"name": "Bob", "source": "folder"}),
            json!({"name": "Alice", "source": "watermark", "confirmed": true}),
            json!({"name": "Alice", "source": "face", "score": 0.6}),
        ]);
        assert_eq!(resolved["kind"], "suggested");
        assert_eq!(resolved["suggested"], "Alice");
        let candidates = resolved["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["name"], "Alice");
        assert_eq!(candidates[0]["score"], 0.6);
        assert_eq!(candidates[1]["name"], "Bob");

        let multi_wm = resolve_candidates(&[
            json!({"name": "Bob", "source": "watermark"}),
            json!({"name": "Alice", "source": "watermark"}),
        ]);
        assert_eq!(multi_wm["kind"], "conflict");
        assert!(multi_wm["suggested"].is_null());

        let multi_face = resolve_candidates(&[
            json!({"name": "Bob", "source": "face", "score": 0.55}),
            json!({"name": "Alice", "source": "face", "score": 0.62}),
        ]);
        assert_eq!(multi_face["kind"], "conflict");
        assert!(multi_face["suggested"].is_null());
        assert_eq!(resolve_candidates(&[])["kind"], "none");
    }

    #[test]
    fn re_resolve_uses_text_candidates_and_cross_source_prefix_merge() {
        // When an alias rewrite changes "Hime" -> "hime_tsu" in text_candidates,
        // re_resolve_task_data must recover it even if old candidates merged evidence to "Hime_".
        let mut data = json!({
            "kind": "suggested",
            "suggested": "Hime_",
            "candidates": [{
                "name": "Hime_",
                "sources": ["watermark"],
                "score": null,
                "evidence": [
                    {"name": "Hime_", "source": "watermark", "confirmed": false, "key": "k1", "detail": "fansly.com/Hime_"},
                    {"name": "Hime_", "source": "watermark", "confirmed": false, "key": "k2", "detail": "fansly.com/Hime"}
                ]
            }],
            "text_candidates": [
                {"name": "hime_tsu", "source": "watermark", "confirmed": false, "key": "k2", "detail": "fansly.com/Hime"},
                {"name": "Hime_", "source": "watermark", "confirmed": false, "key": "k1", "detail": "fansly.com/Hime_"}
            ],
            "face": {"matches": []}
        });
        re_resolve_task_data(&mut data);
        assert_eq!(data["kind"], "suggested");
        assert_eq!(data["suggested"], "hime_tsu");
        let cands = data["candidates"].as_array().unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["name"], "hime_tsu");
        assert_eq!(cands[0]["evidence"].as_array().unwrap().len(), 2);

        // Unique cross-source prefix merge: cocop -> cocopie0218 (folder + face), preserving truthful sources.
        let cross = resolve_candidates(&[
            json!({"name": "cocop", "source": "watermark", "confirmed": false, "key": "k3", "detail": "onlyfans@cocop"}),
            json!({"name": "cocopie0218", "source": "folder", "detail": "文件名命中"}),
            json!({"name": "cocopie0218", "source": "face", "score": 0.79}),
        ]);
        assert_eq!(cross["kind"], "suggested");
        assert_eq!(cross["suggested"], "cocopie0218");
        let cross_cands = cross["candidates"].as_array().unwrap();
        assert_eq!(cross_cands.len(), 1);
        assert_eq!(cross_cands[0]["sources"], json!(["folder", "face"]));
        assert_eq!(cross_cands[0]["evidence"].as_array().unwrap().len(), 3);

        // Ambiguous prefix across multiple face/folder targets must not blindly merge;
        // unconfirmed watermark vs differing face/folder candidates truthfully enters conflict.
        let ambiguous = resolve_candidates(&[
            json!({"name": "luna", "source": "watermark", "confirmed": false, "key": "k4", "detail": "OnlyFans.com/luna"}),
            json!({"name": "luna_bunny", "source": "face", "score": 0.7}),
            json!({"name": "LunaAoki", "source": "folder", "detail": "文件名命中"}),
        ]);
        assert_eq!(ambiguous["kind"], "conflict");
        assert!(ambiguous["suggested"].is_null());
        assert_eq!(ambiguous["candidates"].as_array().unwrap().len(), 3);

        // Single unconfirmed watermark with no other candidates stays suggested.
        let solo_unconfirmed_wm = resolve_candidates(&[
            json!({"name": "solo_mark", "source": "watermark", "confirmed": false, "key": "k5", "detail": "OnlyFans.com/solo_mark"}),
        ]);
        assert_eq!(solo_unconfirmed_wm["kind"], "suggested");
        assert_eq!(solo_unconfirmed_wm["suggested"], "solo_mark");

        // Unconfirmed watermark vs differing face candidate must enter conflict instead of hiding face objection.
        let wm_vs_face = resolve_candidates(&[
            json!({"name": "raw_handle", "source": "watermark", "confirmed": false, "key": "k6", "detail": "@raw_handle"}),
            json!({"name": "Alice", "source": "face", "score": 0.78}),
        ]);
        assert_eq!(wm_vs_face["kind"], "conflict");
        assert!(wm_vs_face["suggested"].is_null());
    }

    #[test]
    fn assigned_reference_inputs_single_pass_preserves_vid_and_id_order() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-assigned-ref-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("processing/attempts/run-b")).unwrap();
        fs::create_dir_all(base.join("processing/attempts/run-a")).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base: base.clone(),
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        fs::write(
            base.join("integration-queue.json"),
            json!([{"vid": "vid-2"}, {"vid": "vid-1"}]).to_string(),
        )
        .unwrap();
        let feat_a = base.join("processing/attempts/run-a/features.npz");
        let feat_b = base.join("processing/attempts/run-b/features.npz");
        fs::write(&feat_a, b"npz-a").unwrap();
        fs::write(&feat_b, b"npz-b").unwrap();

        let conn = rusqlite::Connection::open(base.join("processing/processing.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE _face_admin_processing_results(id TEXT PRIMARY KEY, signature TEXT NOT NULL, result TEXT NOT NULL);",
        )
        .unwrap();
        for (id, vid, path) in [
            ("id-2", "vid-1", feat_b.to_string_lossy().to_string()),
            ("id-1", "vid-1", feat_a.to_string_lossy().to_string()),
            ("id-3", "vid-2", feat_b.to_string_lossy().to_string()),
            ("id-unassigned", "vid-999", feat_a.to_string_lossy().to_string()),
        ] {
            let rec = json!({
                "vid": vid,
                "task": {"vid": vid},
                "source_identity": {"size": "5"},
                "data": {"face": {"version": "v1", "feature_cache": path, "feature_cache_sha256": "expected"}},
            });
            conn.execute(
                "INSERT INTO _face_admin_processing_results VALUES(?,'sig',?)",
                params![id, rec.to_string()],
            )
            .unwrap();
        }
        let rows = assigned_reference_inputs(&config).unwrap();
        let arr = rows.as_array().unwrap();
        // 2 legacy_cache entries (vid-1, vid-2) + 3 receipt entries ordered (vid-1: id-1, id-2), (vid-2: id-3)
        assert_eq!(arr.len(), 5);
        assert_eq!(arr[0]["vid"], "vid-1");
        assert!(arr[0].get("legacy_cache").is_some());
        assert_eq!(arr[1]["vid"], "vid-2");
        assert!(arr[1].get("legacy_cache").is_some());
        assert_eq!(arr[2]["id"], "id-1");
        assert_eq!(arr[3]["id"], "id-2");
        assert_eq!(arr[4]["id"], "id-3");
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_checks_one_fresh_history_snapshot_per_phase() {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("face-publication-{}", uuid::Uuid::new_v4()));
        let config = Config {
            base: root.join("base"),
            media: root.join("media"),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: Some(root.clone()),
            parity_root: None,
        };
        fs::create_dir_all(&config.base).unwrap();
        fs::create_dir_all(config.media.join("pikpak")).unwrap();
        fs::write(root.join(".fixture-marker"), "publication-test").unwrap();
        let path = config.media.join("pikpak/a.mp4");
        fs::write(&path, b"a").unwrap();
        let db = rusqlite::Connection::open(config.base.join("faces.db")).unwrap();
        db.execute_batch("CREATE TABLE videos(vid TEXT PRIMARY KEY, path TEXT)")
            .unwrap();
        db.execute("INSERT INTO videos VALUES('v',?)", [path.to_str()])
            .unwrap();
        let scope = json!({"vids":["v"]});
        let version = shared_metadata::material_state(&config, &scope).unwrap()["version"].clone();
        let sub: Submission = serde_json::from_value(json!({
            "operation_id":"test", "scope":scope, "version":version, "data":{},
            "task":{"vid":"v", "path":path, "size":1, "stage":"text",
                "mtime_ns":files::mtime_ns(&fs::metadata(&path).unwrap()),
                "run_id":"test", "batch_id":"batch", "lease_expires_at":1.0, "coordinator_generation":"g"}
        })).unwrap();
        review::HISTORY_READS.set(0);
        current_external(&config, &sub).unwrap();
        let reads = review::HISTORY_READS.get();
        fs::write(config.base.join("archive-history.json"), r#"[{"vid":"v"}]"#).unwrap();
        assert_eq!(
            current_external(&config, &sub).unwrap_err().code,
            "stale_processing_result"
        );
        drop(db);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(reads, 1);
    }

    #[test]
    fn current_db_rejects_lease_expiry_at_commit_boundary() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("face-pr-lease-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&media).unwrap();
        let config = Config {
            base: base.clone(),
            media,
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let conn = crate::processing_scheduler::open_or_init(&config).unwrap();
        let now: f64 = conn
            .query_row("SELECT unixepoch('now','subsec')", [], |r| r.get(0))
            .unwrap();
        let future_lease = now + 120.0;
        conn.execute(
            "INSERT OR REPLACE INTO settings VALUES('coordinator_generation','\"gen-1\"')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks(vid,path,name,size,mtime_ns,stage,retry_stage,batch_id,created_at,updated_at,run_id,lease_expires_at,coordinator_generation) VALUES('v1','/tmp/v1.mp4','v1.mp4',10,'100','text','text','b1',?,?, 'run-1', ?, 'gen-1')",
            params![now, now, future_lease],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO batch_items(batch_id,vid,name,path,size,mtime_ns,added_at) VALUES('b1','v1','v1.mp4','/tmp/v1.mp4',10,'100',?)",
            [now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO processing_runs(id,vid,name,batch_id,stage,started_at,status) VALUES('run-1','v1','v1.mp4','b1','text',?,'running')",
            [now],
        )
        .unwrap();
        let sub = Submission {
            operation_id: "op-1".into(),
            scope: json!({"vids":["v1"]}),
            version: "v".into(),
            reference_input_version: None,
            task: Task {
                vid: "v1".into(),
                path: "/tmp/v1.mp4".into(),
                size: 10,
                mtime_ns: "100".into(),
                stage: "text".into(),
                run_id: "run-1".into(),
                batch_id: "b1".into(),
                lease_expires_at: future_lease,
                coordinator_generation: "gen-1".into(),
            },
            data: json!({}),
            next_stage: None,
        };
        assert!(current_db(&conn, &sub).is_ok());
        let beat = crate::processing_scheduler::heartbeat(
            &config,
            &json!({"run_ids": ["run-1"], "capacity": 2}),
        )
        .unwrap();
        assert_eq!(beat["renewed"], json!(["run-1"]));
        assert!(beat["lease_expires_at"].as_f64().unwrap() > future_lease);
        assert!(current_db(&conn, &sub).is_ok());
        // Simulate concurrent lease revocation between Phase 1 read and Phase 3 commit.
        conn.execute("UPDATE tasks SET lease_expires_at=? WHERE vid='v1'", [now - 1.0])
            .unwrap();
        let err = current_db(&conn, &sub).unwrap_err();
        assert_eq!(err.status, 409);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn suppresses_telegram_twin_handles_and_allows_text_watermark_rules() {
        let wm = json!({
            "candidates": [
                {"key": "k-tg", "kind": "account", "platform": "Telegram", "token": "ZYFLS66", "text": "TG@ZYFLS66"},
                {"key": "k-bare", "kind": "account", "platform": "unknown", "token": "@ZYFLS66", "text": "@ZYFLS66"},
                {"key": "k-of", "kind": "account", "platform": "OnlyFans", "token": "real_actor", "text": "OnlyFans.com/real_actor"},
                {"key": "k-dom", "kind": "text", "platform": "unknown", "token": "xiaogoupro.com", "text": "xiaogoupro.com"}
            ]
        });
        let cands = candidates_from_text(&wm, &json!({}), &[], &json!({}));
        let names: Vec<_> = cands.iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(names, vec!["real_actor"]);

        // Once explicitly mapped in mappings.json, even text watermarks promote cleanly to confirmed person candidates.
        let mappings = json!({
            "k-dom": {"key": "k-dom", "kind": "person", "creator": "xiaogoupro", "text": "xiaogoupro.com", "token": "xiaogoupro.com", "platform": "unknown"}
        });
        let mapped = candidates_from_text(&wm, &mappings, &[], &json!({}));
        let mapped_names: Vec<_> = mapped.iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(mapped_names, vec!["real_actor", "xiaogoupro"]);
    }

    #[test]
    fn normalized_handle_fallback_resolves_variants_and_re_resolve_drops_telegram_twin() {
        let mappings = json!({
            "k-acc": {
                "key": "k-acc",
                "kind": "person",
                "creator": "一只顶美",
                "platform": "unknown",
                "token": "@YIZHIDINGMEI777",
                "text": "@YIZHIDINGMEI777"
            }
        });
        let mut data = json!({
            "folder": [],
            "watermark": {
                "candidates": [
                    {"key": "k-tg", "kind": "account", "platform": "Telegram", "token": "dyytk", "text": "TG@dyytk"},
                    {"key": "k-tg-bare", "kind": "account", "platform": "unknown", "token": "@dyytk", "text": "@dyytk"},
                    {"key": "k-plain", "kind": "text", "platform": "unknown", "token": "YIZHIDINGMEI777", "text": "YIZHIDINGMEI777"},
                    {"key": "k-prefixed", "kind": "text", "platform": "unknown", "token": "唯一X:@YIZHIDINGMEI777", "text": "唯一X:@YIZHIDINGMEI777"}
                ]
            },
            "text_candidates": [
                {"name": "dyytk", "source": "watermark", "confirmed": false, "key": "k-tg-bare", "detail": "@dyytk"}
            ],
            "face": {
                "matches": [
                    {"name": "Derail777", "source": "face", "score": 0.65, "detail": "人脸"}
                ]
            },
            "candidates": [
                {"name": "dyytk", "sources": ["watermark"], "evidence": [{"name": "dyytk", "source": "watermark", "confirmed": false, "key": "k-tg-bare", "detail": "@dyytk"}]},
                {"name": "Derail777", "sources": ["face"], "evidence": [{"name": "Derail777", "source": "face", "score": 0.65, "detail": "人脸"}]}
            ],
            "kind": "conflict",
            "suggested": null
        });
        re_resolve_task_data_with_rules(&mut data, Some(&mappings), Some(&json!({})));
        assert_eq!(data["kind"], "suggested");
        assert_eq!(data["suggested"], "一只顶美");
        let cand_names: Vec<_> = data["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert!(!cand_names.contains(&"dyytk"));
        assert!(cand_names.contains(&"一只顶美"));

        // Ambiguous handle mappings across different creators never trigger handle fallback.
        let ambiguous = json!({
            "k1": {"key": "k1", "kind": "person", "creator": "Alice", "platform": "unknown", "token": "@sharedhandle", "text": "@sharedhandle"},
            "k2": {"key": "k2", "kind": "person", "creator": "Bob", "platform": "unknown", "token": "sharedhandle", "text": "sharedhandle"}
        });
        let idx = handle_mapping_index(&ambiguous);
        assert_eq!(idx.get("sharedhandle").and_then(|v| v.as_ref()), None);
    }

    #[test]
    fn recovers_truncated_urls_prefixed_handles_and_suppresses_telegram_typos() {
        // 1. Real repro from From-摸鱼评论区-AgADjRMAAmIqgVU/1 (12).mp4: fansly + sly.comAyame -> Ayame
        let mut ayame_data = json!({
            "folder": [],
            "watermark": {
                "candidates": [
                    {"key": "k-fansly", "kind": "text", "platform": "unknown", "token": "fansly", "text": "fansly"},
                    {"key": "k-ayame", "kind": "text", "platform": "unknown", "token": "sly.comAyame", "text": "sly.comAyame"}
                ]
            },
            "text_candidates": [],
            "face": {"matches": []},
            "candidates": [],
            "kind": "none",
            "suggested": null
        });
        re_resolve_task_data_with_rules(&mut ayame_data, Some(&json!({})), Some(&json!({})));
        assert_eq!(ayame_data["kind"], "suggested");
        assert_eq!(ayame_data["suggested"], "Ayame");

        // 2. Fallback handle index resolution on truncated URLs
        let mappings = json!({
            "k-milk": {"key": "k-milk", "kind": "person", "creator": "milkimind", "platform": "OnlyFans", "token": "milkimind", "text": "OnlyFans.com/milkimind"},
            "k-mihu": {"key": "k-mihu", "kind": "person", "creator": "米胡桃", "platform": "Fansly", "token": "meehutao", "text": "fansly.com/meehutao"}
        });
        let mapped_wm = json!({
            "candidates": [
                {"key": "k-trunc1", "kind": "text", "platform": "unknown", "token": "ns.com/milkimind", "text": "ns.com/milkimind"},
                {"key": "k-trunc2", "kind": "text", "platform": "unknown", "token": "nsly.com/meehutao", "text": "nsly.com/meehutao"}
            ]
        });
        let mapped_cands = candidates_from_text(&mapped_wm, &mappings, &[], &json!({}));
        assert_eq!(mapped_cands.len(), 2);
        assert_eq!(mapped_cands[0]["confirmed"], true);
        assert_eq!(mapped_cands[0]["name"], "milkimind");
        assert_eq!(mapped_cands[1]["confirmed"], true);
        assert_eq!(mapped_cands[1]["name"], "米胡桃");

        // 3. Various recovered forms
        for (raw, expected) in [
            ("com/Ayame", "Ayame"),
            ("OnlyFans:com/demifairytw", "demifairytw"),
            ("https://myfansjp/ne_6i", "ne_6i"),
            ("https://myfans,jp/ne_6i", "ne_6i"),
            ("umate.me/Minimmm2006", "Minimmm2006"),
            ("twi@kicoQAQ", "kicoQAQ"),
            ("tw@ill", "ill"),
            ("推特/iNS:@FortuneCutieoo", "FortuneCutieoo"),
            ("推特搜小号[@FortuneCutie01]", "FortuneCutie01"),
            ("メインX→@marin_shibuki", "marin_shibuki"),
            ("X:SLEEPSBG", "SLEEPSBG"),
            ("X·SLEEPSBG", "SLEEPSBG"),
            ("X.SLEEPSBG", "SLEEPSBG"),
            ("X:kkyyds98", "kkyyds98"),
            ("X:深情小K", "深情小K"),
        ] {
            let wm = json!({
                "candidates": [{"key": "k", "kind": "text", "platform": "unknown", "token": raw, "text": raw}]
            });
            let cands = candidates_from_text(&wm, &json!({}), &[], &json!({}));
            assert_eq!(cands.len(), 1, "expected 1 candidate for {raw}");
            assert_eq!(cands[0]["name"], expected, "for {raw}");
        }

        // 4. X:kkyyds98 + OCR typo X:kkyyds9日 -> only kkyyds98 extracted, so kind=suggested (not conflict)
        let mut x_pair = json!({
            "folder": [],
            "watermark": {
                "candidates": [
                    {"key": "k1", "kind": "text", "platform": "unknown", "token": "X:kkyyds98", "text": "X:kkyyds98"},
                    {"key": "k2", "kind": "text", "platform": "unknown", "token": "X:kkyyds9日", "text": "X:kkyyds9日"}
                ]
            },
            "face": {"matches": []},
            "candidates": [],
            "kind": "none",
            "suggested": null
        });
        re_resolve_task_data_with_rules(&mut x_pair, Some(&json!({})), Some(&json!({})));
        assert_eq!(x_pair["kind"], "suggested");
        assert_eq!(x_pair["suggested"], "kkyyds98");

        // 5. Telegram OCR typos and non-account noise produce zero candidates
        for noise in [
            "电报:tme/ldxs12",
            "电报:tmeldxs12",
            "t.mefdianzinvyou999",
            "唯一电报号ququ2003",
            "ooyq@aas.com/papaxmama",
            "InshOt",
            "sifangds.com",
            "https://19tv.tv",
            "X: The",
            "https://myfansjp/ne",
            "X:PIC",
        ] {
            let wm = json!({
                "candidates": [{"key": "k", "kind": "text", "platform": "unknown", "token": noise, "text": noise}]
            });
            let cands = candidates_from_text(&wm, &json!({}), &[], &json!({}));
            assert!(cands.is_empty(), "expected no candidates for {noise}, got {cands:?}");
        }
    }

    #[test]
    fn structured_myfans_filename_hints_extract_creators_and_re_resolve_without_ocr() {
        for (path, expected_creator) in [
            (
                "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区-20241105T161050256Z/本編は30秒後からです🎀裸エプロン_ティナ💎さんのプライベートSNS_myfansマイファンズ.mp4",
                "ティナ💎",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区-20240921T120559546Z/myfans_可愛い女子大生_しんさんのプライベートSNS_myfansマイファンズ.mp4",
                "しん",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区/sample_ﾐﾙさんのプライベートSNS_myfansマイファンズ.mp4",
                "ﾐﾙ",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区/OL風コスプレだよ〜💖ミニスカタイ_ししゅうちゃん_的私人SNS_myfans.mp4",
                "ししゅうちゃん",
            ),
        ] {
            let hints = structured_filename_hints(path);
            assert_eq!(hints.len(), 1, "expected 1 hint for {path}");
            assert_eq!(hints[0]["name"], expected_creator);
            assert_eq!(hints[0]["source"], "folder");
        }

        for non_creator_path in [
            "/mnt/media2/pikpak/My Telegram/myfans240610卑猥なおっぱいの変態お姉さんを拘束して.mp4",
            "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区-AgADjRMAAmIqgVU/1 (10).mp4",
        ] {
            assert!(structured_filename_hints(non_creator_path).is_empty());
        }

        // Live re-resolve on an existing none/empty-OCR task promotes immediately without OCR rescan.
        let path = "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区/OL風コスプレだよ〜💖_ししゅうちゃん_的私人SNS_myfans.mp4";
        let mut data = json!({
            "folder": [],
            "watermark": {"candidates": []},
            "text_candidates": [],
            "face": {"matches": []},
            "candidates": [],
            "kind": "none",
            "suggested": null
        });
        re_resolve_task_data_with_rules_and_index_for_path(
            Some(path),
            &mut data,
            Some(&json!({})),
            None,
            Some(&json!({})),
        );
        assert_eq!(data["kind"], "suggested");
        assert_eq!(data["suggested"], "ししゅうちゃん");
        assert_eq!(data["candidates"][0]["sources"], json!(["folder"]));
        let tc = data["text_candidates"].as_array().unwrap();
        assert!(!can_skip_face(tc, &[]));

        // Dedup: if catalog folder_hints already matched "しん", merging does not duplicate it.
        let existing_folder = folder_hints(
            "/mnt/media2/pikpak/My Telegram/myfans_可愛い_しんさんのプライベートSNS_myfansマイファンズ.mp4",
            &["しん".to_owned()],
        );
        let merged = merge_folder_hints(
            existing_folder,
            structured_filename_hints(
                "/mnt/media2/pikpak/My Telegram/myfans_可愛い_しんさんのプライベートSNS_myfansマイファンズ.mp4",
            ),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["name"], "しん");
    }

    #[test]
    fn confirmed_jav_skips_face_unless_creator_candidate_or_missing_code() {
        let confirmed_jav = json!({
            "detected": true,
            "code": "SONE-855",
            "markers": ["IPPA", "NO.1STYLE"],
            "sources": ["intro_ocr", "watermark"]
        });
        assert!(is_confirmed_jav_skip_face(Some(&confirmed_jav), &[]));
        assert!(is_confirmed_jav_skip_face(
            Some(&confirmed_jav),
            &[json!({"name": "SomeChannel", "source": "watermark", "target_kind": "channel"})]
        ));

        let missing_code = json!({
            "detected": true,
            "code": null,
            "markers": ["IPPA"],
            "sources": ["watermark"]
        });
        assert!(!is_confirmed_jav_skip_face(Some(&missing_code), &[]));

        let filename_only = json!({
            "detected": true,
            "code": "MIKR-031",
            "markers": [],
            "sources": ["filename"]
        });
        assert!(!is_confirmed_jav_skip_face(Some(&filename_only), &[]));

        assert!(!is_confirmed_jav_skip_face(
            Some(&confirmed_jav),
            &[json!({"name": "Alice", "source": "folder"})]
        ));
    }

    #[test]
    fn truncated_onlyfans_linktree_multi_platform_extract_and_guard() {
        for (raw, expected) in [
            ("nlyfans.com/hanimepuppi", Some("hanimepuppi")),
            ("linktr.ee/PicoPuppy", Some("PicoPuppy")),
            ("inktr.ee/PicoPuppy", Some("PicoPuppy")),
            ("linktree/PicoPuppy", Some("PicoPuppy")),
            ("https://Linktr.ee/dognine", Some("dognine")),
            ("FANSLY/OF/UMATE:demifairytw", Some("demifairytw")),
            ("OF/Fansly:@alice_01", Some("alice_01")),
        ] {
            assert_eq!(
                extract_account_from_text(raw).as_deref(),
                expected,
                "extract_account_from_text({raw:?})"
            );
        }

        for noise in [
            "OnlyFans.com/",
            "y.com/npxvip",
            "Plain:text",
            "OF/X: the video",
            "OF/X:video",
            "OF/TG:channel_bot",
            "16/9:1080p",
        ] {
            assert_eq!(
                extract_account_from_text(noise),
                None,
                "expected None for {noise:?}"
            );
        }

        assert!(!is_restricted_unconfirmed_watermark("onlyfans.com/alice", "OnlyFans"));
        assert!(!is_restricted_unconfirmed_watermark("fansly.com/alice", "Fansly"));
        assert!(is_restricted_unconfirmed_watermark("nlyfans.com/hanimepuppi", "unknown"));
        assert!(is_restricted_unconfirmed_watermark("linktr.ee/PicoPuppy", "unknown"));
        assert!(is_restricted_unconfirmed_watermark("https://Linktr.ee/dognine", "Linktree"));
        assert!(is_restricted_unconfirmed_watermark("inktr.ee/PicoPuppy", "unknown"));
        assert!(is_restricted_unconfirmed_watermark("FANSLY/OF/UMATE:demifairytw", "unknown"));
    }

    #[test]
    fn tg_promo_and_truncated_myfans_filename_hints_and_live_re_resolve() {
        for (path, expected, expected_detail) in [
            (
                "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区/cos全球Cosplay女孩尽在电报TG@yijiqwq hanimepuppi.mp4",
                "hanimepuppi",
                "搬运模板文件名作者",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/阿曼达Cosplay电报TG@yijiqwq (6).mp4",
                "阿曼达",
                "搬运模板文件名作者",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/阿曼达Cosplay电报TG@yijiqwq (11).mp4",
                "阿曼达",
                "搬运模板文件名作者",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/From-异世界摸鱼协会/クライナー大好き美少女とのどエロい_しん_的私人SNS.mp4",
                "しん",
                "MyFans 文件名作者",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/From-异世界摸鱼协会/♡押してから見てくれると嬉しいです_なぎ_的私人SNS_2.mp4",
                "なぎ",
                "MyFans 文件名作者",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/From-异世界摸鱼协会/お昼ご飯作ってたのに勝手におちんち_ﾐﾙ的私人SNS.mp4",
                "ﾐﾙ",
                "MyFans 文件名作者",
            ),
            (
                "/mnt/media2/pikpak/My Telegram/タイトル_テスト花子さんのプライベートSNS (1).mp4",
                "テスト花子",
                "MyFans 文件名作者",
            ),
        ] {
            let hints = structured_filename_hints(path);
            assert_eq!(hints.len(), 1, "expected 1 hint for {path}");
            assert_eq!(hints[0]["name"], expected);
            assert_eq!(hints[0]["source"], "folder");
            assert_eq!(hints[0]["detail"], expected_detail);
        }

        for non_creator in [
            "/mnt/media2/pikpak/My Telegram/TG@yijiqwq (7).mp4",
            "/mnt/media2/pikpak/My Telegram/tg@yijiqwq song (3).mp4",
            "/mnt/media2/pikpak/My Telegram/[Tg@MarioBase]5_6105033386898752360.mp4",
            "/mnt/media2/pikpak/My Telegram/#网红 #宵夜 电报搜@rewudingzh.mp4",
            "/mnt/media2/pikpak/My Telegram/From-异世界摸鱼协会/🔥プレミアムプラン限定動画🔥_【エ_烈_的私人SNS.mp4",
            "/mnt/media2/pikpak/My Telegram/DreamlikeUwU cosplay Sakamata Chloe - Hololive (1).mp4",
            "/mnt/media2/pikpak/My Telegram/myfans240610_abc.mp4",
            "/mnt/media2/pikpak/My Telegram/VID_20240327_191029_385.mp4",
            "/mnt/media2/pikpak/My Telegram/标题_包含句号。的句子_的私人SNS.mp4",
            "/mnt/media2/pikpak/My Telegram/title_的私人SNS.mp4",
        ] {
            assert!(
                structured_filename_hints(non_creator).is_empty(),
                "expected empty hints for {non_creator}"
            );
        }

        // Full face:c30103452a05948a live case: merges folder TG promo + truncated nlyfans.com/ watermark into unconfirmed hanimepuppi
        let path = "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区/cos全球Cosplay女孩尽在电报TG@yijiqwq hanimepuppi.mp4";
        let mut data = json!({
            "folder": [],
            "watermark": {
                "candidates": [
                    {
                        "key": "k-nly",
                        "kind": "text",
                        "platform": "unknown",
                        "token": "nlyfans.com/hanimepuppi",
                        "text": "nlyfans.com/hanimepuppi",
                        "frames": 6
                    },
                    {
                        "key": "k-tg",
                        "kind": "account",
                        "platform": "Telegram",
                        "token": "yijiqwq",
                        "text": "TG@yijiqwq",
                        "frames": 8
                    }
                ]
            },
            "text_candidates": [],
            "face": {"matches": [], "unknown_group": "c30103452a05948a"},
            "candidates": [],
            "kind": "none",
            "suggested": null
        });
        re_resolve_task_data_with_rules_and_index_for_path(
            Some(path),
            &mut data,
            Some(&json!({})),
            None,
            Some(&json!({})),
        );
        assert_eq!(data["kind"], "suggested");
        assert_eq!(data["suggested"], "hanimepuppi");
        assert_eq!(data["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(
            data["candidates"][0]["sources"],
            json!(["folder", "watermark"])
        );
        let tc = data["text_candidates"].as_array().unwrap();
        assert!(tc.iter().all(|c| c["confirmed"] != true));
        assert!(!can_skip_face(tc, &[]));
    }

    #[test]
    fn cjk_edge_punct_handle_mapping_index_and_conflict_guard() {
        let aliases = json!({});
        let mappings = json!({
            "k_xi": {
                "key": "k_xi",
                "kind": "person",
                "creator": "XMYao1998",
                "platform": "unknown",
                "token": "汐梦瑶",
                "text": "汐梦瑶"
            },
            "k_tg": {
                "key": "k_tg",
                "kind": "person",
                "creator": "WrongPerson",
                "platform": "Telegram",
                "token": "MarioBase",
                "text": "t.me/MarioBase"
            }
        });
        let idx = handle_mapping_index(&mappings);

        let wm_punct = json!({
            "candidates": [
                {"key": "k_xi_punct", "kind": "text", "platform": "unknown", "token": "汐梦瑶、", "text": "汐梦瑶、", "frames": 4, "score": 0.96}
            ]
        });
        let cands = candidates_from_text_with_index(&wm_punct, &mappings, &idx, &[], &aliases);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["name"], "XMYao1998");
        assert_eq!(cands[0]["confirmed"], true);

        // Single Han char + punct must NOT match CJK handle index
        let wm_short = json!({
            "candidates": [
                {"key": "k_one", "kind": "text", "platform": "unknown", "token": "汐、", "text": "汐、", "frames": 4, "score": 0.96}
            ]
        });
        assert!(candidates_from_text_with_index(&wm_short, &mappings, &idx, &[], &aliases).is_empty());

        // Ambiguous CJK handles across different creators -> cleared in index
        let conflict_mappings = json!({
            "k_xi_1": {"key": "k_xi_1", "kind": "person", "creator": "XMYao1998", "platform": "unknown", "token": "汐梦瑶", "text": "汐梦瑶"},
            "k_xi_2": {"key": "k_xi_2", "kind": "person", "creator": "OtherGirl", "platform": "unknown", "token": "汐梦瑶、", "text": "汐梦瑶、"}
        });
        let conflict_idx = handle_mapping_index(&conflict_mappings);
        assert!(
            candidates_from_text_with_index(&wm_punct, &json!({}), &conflict_idx, &[], &aliases).is_empty(),
            "conflicting CJK handles must drop from handle index"
        );
    }

    #[test]
    fn active_person_text_index_option_b_gates_and_folder_hints_isolation() {
        let root = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("proc-opt-b-{}", uuid::Uuid::new_v4()));
        let base = root.join("base");
        let media = root.join("media");
        fs::create_dir_all(base.join("watermarks")).unwrap();
        let creators_dir = media.join("pikpak/creators");
        for name in [
            "VERONICA0804",
            "DemiFairyTW",
            "terebi_cos",
            "Ayame",
            "miaomiaowu33",
            "raikun325",
            "Maniacccccc",
            "Ririsu",
            "RirisuA",
            "RirisuAmano",
            "thenightcat",
            "rio",
            "Ay",
            "fans",
            "Copy",
            "换妻",
            "玉米",
            "白城",
            "一二三",
            "麻豆传媒映画",
            "MarioBase",
            "Lartoria",
            "chloe",
            "马里奥小屋",
            "AlphaBeta",
            "alpha_beta",
        ] {
            fs::create_dir_all(creators_dir.join(name)).unwrap();
        }
        fs::write(
            base.join("people-deleted.json"),
            json!({"Lartoria": {"operation": "op-del"}}).to_string(),
        )
        .unwrap();
        fs::write(
            base.join("channels-manual.json"),
            json!([{"name": "MarioBase"}, {"name": "麻豆传媒映画"}]).to_string(),
        )
        .unwrap();
        fs::write(
            base.join("person-renames.json"),
            json!({"Sakamata Chloe": "chloe"}).to_string(),
        )
        .unwrap();
        fs::write(base.join("watermarks/mappings.json"), json!({}).to_string()).unwrap();

        let config = Config {
            base: base.clone(),
            media: media.clone(),
            ledger: root.join("ledger.db"),
            bind: "127.0.0.1:0".into(),
            token: None,
            fixture: None,
            parity_root: None,
        };
        let aliases = json!({"Sakamata Chloe": "chloe"});

        // Isolation: load_catalog & folder_hints must NOT pick up pikpak/creators inbox traps.
        let catalog_people = load_catalog(&config, &aliases).unwrap();
        assert!(!catalog_people.iter().any(|p| p == "VERONICA0804" || p == "马里奥小屋"));
        assert!(
            folder_hints(
                "/tmp/media/pikpak/My Telegram/From-马里奥小屋-仓库/v.mp4",
                &catalog_people
            )
            .is_empty()
        );
        assert!(
            folder_hints(
                "/tmp/media/pikpak/Sakamata Chloe/v.mp4",
                &catalog_people
            )
            .is_empty()
        );

        let active_index = load_active_person_text_index(&config, &aliases).unwrap();
        let mappings = json!({
            "k_ririsu_amano": {"key": "k_ririsu_amano", "kind": "person", "creator": "RirisuAmano", "platform": "unknown", "token": "RirisuAmano", "text": "RirisuAmano"}
        });
        let idx = handle_mapping_index(&mappings);

        // Positive promotions
        for (text, frames, expected) in [
            ("VERONICA0804", 2, "VERONICA0804"),
            ("[DemiFairyTW]", 3, "DemiFairyTW"),
            ("terebicos", 2, "terebi_cos"),
            ("Ayame", 2, "Ayame"),
            ("miaomiaowu33", 2, "miaomiaowu33"),
            ("raikun325", 2, "raikun325"),
            ("Maniacccccc", 2, "Maniacccccc"),
            ("一二三", 3, "一二三"),
        ] {
            let wm = json!({
                "candidates": [{"key": format!("k_{text}"), "kind": "text", "platform": "unknown", "token": text, "text": text, "frames": frames, "score": 0.90}]
            });
            let cands = candidates_from_text_with_index_and_catalog(
                &wm,
                &mappings,
                &idx,
                &[],
                &aliases,
                Some(&active_index),
            );
            assert_eq!(cands.len(), 1, "expected 1 candidate for {text}: {cands:?}");
            assert_eq!(cands[0]["name"], expected);
            assert_eq!(cands[0]["confirmed"], false);
            assert!(
                cands[0]["detail"]
                    .as_str()
                    .unwrap()
                    .starts_with(CATALOG_TEXT_UNCONFIRMED_DETAIL_PREFIX)
            );
            assert!(!can_skip_face(&cands, &[]));
        }

        // Negative gates: length, stopwords, channels, deleted, frame/score, domains, ambiguity
        for (text, frames, score) in [
            ("rio", 5, 0.99),
            ("Ay", 5, 0.99),
            ("fans", 5, 0.99),
            ("Copy", 5, 0.99),
            ("换妻", 5, 0.99),
            ("玉米", 5, 0.99),
            ("白城", 5, 0.99),
            ("一二三", 2, 0.99),       // CJK needs >= 3 frames
            ("VERONICA0804", 1, 0.99), // ASCII needs >= 2 frames
            ("VERONICA0804", 3, 0.80), // needs score >= 0.85
            ("麻豆传媒映画", 5, 0.99), // channel excluded
            ("MarioBase", 5, 0.99),    // channel excluded
            ("Lartoria", 5, 0.99),     // deleted excluded
            ("thenightcat.club", 5, 0.99), // domain not stripped
            ("AlphaBeta", 5, 0.99),    // ambiguous AlphaBeta vs alpha_beta
        ] {
            let wm = json!({
                "candidates": [{"key": format!("k_neg_{text}"), "kind": "text", "platform": "unknown", "token": text, "text": text, "frames": frames, "score": score}]
            });
            let cands = candidates_from_text_with_index_and_catalog(
                &wm,
                &mappings,
                &idx,
                &[],
                &aliases,
                Some(&active_index),
            );
            assert!(cands.is_empty(), "expected 0 candidates for {text} (f={frames}, s={score}), got {cands:?}");
        }

        // mp4_ (27): confirmed RirisuAmano suppresses unconfirmed prefix Ririsu
        let wm_27 = json!({
            "candidates": [
                {"key": "k_ririsu_amano", "kind": "text", "platform": "unknown", "token": "RirisuAmano", "text": "RirisuAmano", "frames": 4, "score": 0.95},
                {"key": "k_ririsu", "kind": "text", "platform": "unknown", "token": "Ririsu", "text": "Ririsu", "frames": 5, "score": 0.95}
            ]
        });
        let cands_27 = candidates_from_text_with_index_and_catalog(
            &wm_27,
            &mappings,
            &idx,
            &[],
            &aliases,
            Some(&active_index),
        );
        assert_eq!(cands_27.len(), 1);
        assert_eq!(cands_27[0]["name"], "RirisuAmano");
        assert_eq!(cands_27[0]["confirmed"], true);

        // mp4_ (52): longer RirisuAm suppresses shorter RirisuA prefix
        let wm_52 = json!({
            "candidates": [
                {"key": "k_ra", "kind": "text", "platform": "unknown", "token": "RirisuA", "text": "RirisuA", "frames": 3, "score": 0.95},
                {"key": "k_ram", "kind": "text", "platform": "unknown", "token": "RirisuAm", "text": "RirisuAm", "frames": 2, "score": 0.90}
            ]
        });
        let cands_52 = candidates_from_text_with_index_and_catalog(
            &wm_52,
            &mappings,
            &idx,
            &[],
            &aliases,
            Some(&active_index),
        );
        assert!(cands_52.is_empty(), "longer RirisuAm must suppress RirisuA: {cands_52:?}");

        fs::remove_dir_all(root).unwrap();
    }
}
