//! JAV code/marker extraction, signal normalization, and read-only Peach ledger lookup.
use crate::{
    config::Config,
    db,
    model::{Error, Result},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use unicode_normalization::UnicodeNormalization;

const KNOWN_LONG_PREFIXES: &[&str] = &[
    "STARS", "START", "FSDSS", "DLDSS", "HUNTC", "HUNTB", "HUNTA", "HUNBL", "NHDTB", "NHDTA",
    "SVDVD", "MTALL", "SHIND", "KMHRS", "VANDR", "VSPDS", "URVRSP", "ORETD", "PRBYB", "S2MBD",
    "REBDB", "MXSPS", "SVSHA", "PRESTIGE",
];

const PREFIX_DENYLIST: &[&str] = &[
    "IMG", "VID", "MOV", "VIDEO", "DSC", "PXL", "REC", "DOC", "MSG", "RAW", "TMP", "MP4", "MKV",
    "AVI", "WMV", "WEBM", "H264", "H265", "X264", "X265", "HEVC", "AAC", "FPS", "UHD", "FHD",
    "HD", "SD", "HTTP", "HTTPS", "WWW", "COM", "NET", "ORG", "VIP", "SVIP", "LIVE", "SHOW",
    "CHAT", "FILE", "PART", "CLIP", "DATA", "FROM", "AGAD", "AQAD", "PHOTO", "AUDIO", "TRACK",
    "SCENE", "FRAME", "STAGE", "MODEL", "LEVEL", "VERSION", "VER", "REV", "DAY", "MON", "TUE",
    "WED", "THU", "FRI", "SAT", "SUN", "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG",
    "SEP", "OCT", "NOV", "DEC", "YAYA", "BELLA", "XMYAO", "MMM", "MM", "TX", "MD", "MDL", "MC",
    "MJ", "PPV",
];

fn normalize_nfkc_upper(raw: &str) -> String {
    raw.nfkc()
        .collect::<String>()
        .to_uppercase()
}

fn is_ascii_alpha(b: u8) -> bool {
    b.is_ascii_uppercase()
}

fn is_ascii_alnum(b: u8) -> bool {
    b.is_ascii_ascii_alnum_compat()
}

trait ByteExt {
    fn is_ascii_ascii_alnum_compat(self) -> bool;
}
impl ByteExt for u8 {
    fn is_ascii_ascii_alnum_compat(self) -> bool {
        self.is_ascii_uppercase() || self.is_ascii_digit()
    }
}

fn is_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !is_ascii_alnum(prev) && prev != b'@'
}

fn is_boundary_after(bytes: &[u8], idx: usize) -> bool {
    if idx >= bytes.len() {
        return true;
    }
    !is_ascii_alnum(bytes[idx])
}

fn contains_token_word(upper: &str, token: &str) -> bool {
    let ub = upper.as_bytes();
    let tb = token.as_bytes();
    if tb.is_empty() || ub.len() < tb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = upper[start..].find(token) {
        let abs = start + pos;
        let end = abs + tb.len();
        let before_ok = abs == 0 || !is_ascii_alnum(ub[abs - 1]);
        let after_ok = end >= ub.len() || !is_ascii_alnum(ub[end]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn match_no1_style(upper: &str) -> bool {
    let bytes = upper.as_bytes();
    let mut i = 0;
    while i + 7 <= bytes.len() {
        if &bytes[i..i + 2] == b"NO" {
            let mut j = i + 2;
            if j < bytes.len() && bytes[j] == b'.' {
                j += 1;
            }
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'1' {
                j += 1;
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                if bytes[j..].starts_with(b"STYLE") {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn match_sod_create(upper: &str) -> bool {
    let bytes = upper.as_bytes();
    let mut i = 0;
    while i + 9 <= bytes.len() {
        if &bytes[i..i + 3] == b"SOD" && (i == 0 || !is_ascii_alnum(bytes[i - 1])) {
            let mut j = i + 3;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if bytes[j..].starts_with(b"CREATE")
                && (j + 6 >= bytes.len() || !is_ascii_alnum(bytes[j + 6]))
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

pub fn extract_jav_codes(text: &str, require_separator: bool) -> Vec<String> {
    let upper = normalize_nfkc_upper(text);
    if upper.is_empty() {
        return vec![];
    }
    let bytes = upper.as_bytes();
    let mut codes = Vec::new();
    let mut seen = BTreeSet::new();
    let mut masked = vec![false; bytes.len()];

    let mut push_code = |code: String| {
        if seen.insert(code.clone()) {
            codes.push(code);
        }
    };

    // Match FC2-PPV-1234567 first and mask matched spans so PPV-1234567 is never emitted.
    let mut i = 0;
    while i + 8 <= bytes.len() {
        if &bytes[i..i + 3] == b"FC2" && is_boundary_before(bytes, i) {
            let mut j = i + 3;
            if j < bytes.len() && matches!(bytes[j], b'-' | b'_' | b' ') {
                j += 1;
            }
            if j + 3 <= bytes.len() && &bytes[j..j + 3] == b"PPV" {
                j += 3;
                if j < bytes.len() && matches!(bytes[j], b'-' | b'_' | b' ') {
                    j += 1;
                }
                let d_start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let d_len = j - d_start;
                if (5..=7).contains(&d_len) && is_boundary_after(bytes, j) {
                    let digits = &upper[d_start..j];
                    push_code(format!("FC2-PPV-{digits}"));
                    for m in &mut masked[i..j] {
                        *m = true;
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }

    let max_prefix = if require_separator { 6 } else { 5 };
    let mut pos = 0;
    while pos < bytes.len() {
        if masked[pos] || !is_ascii_alpha(bytes[pos]) || !is_boundary_before(bytes, pos) {
            pos += 1;
            continue;
        }
        let mut p_end = pos;
        while p_end < bytes.len() && !masked[p_end] && is_ascii_alpha(bytes[p_end]) {
            p_end += 1;
        }
        let p_len = p_end - pos;
        if !(2..=max_prefix).contains(&p_len) {
            pos = p_end;
            continue;
        }
        let mut d_start = p_end;
        let has_sep = if d_start < bytes.len() && !masked[d_start] {
            if require_separator {
                if matches!(bytes[d_start], b'-' | b'_') {
                    d_start += 1;
                    true
                } else {
                    false
                }
            } else if matches!(bytes[d_start], b'-' | b'_' | b' ') {
                d_start += 1;
                true
            } else {
                false
            }
        } else {
            false
        };
        if require_separator && !has_sep {
            pos = p_end;
            continue;
        }
        let mut d_end = d_start;
        while d_end < bytes.len() && !masked[d_end] && bytes[d_end].is_ascii_digit() {
            d_end += 1;
        }
        let d_len = d_end - d_start;
        if (3..=5).contains(&d_len) && is_boundary_after(bytes, d_end) {
            let prefix = &upper[pos..p_end];
            let digits = &upper[d_start..d_end];
            let year_like = d_len == 4
                && (digits.starts_with("19") || digits.starts_with("20"))
                && !matches!(prefix.len(), 3 | 4);
            let handle_echo = if require_separator
                && prefix.len() >= 5
                && !KNOWN_LONG_PREFIXES.contains(&prefix)
            {
                let trimmed_digits = digits.trim_start_matches('0');
                let stripped = if trimmed_digits.is_empty() {
                    "0"
                } else {
                    trimmed_digits
                };
                let echo = format!("{prefix}{stripped}");
                contains_token_word(&upper, &echo)
            } else {
                false
            };
            if !PREFIX_DENYLIST.contains(&prefix) && !year_like && !handle_echo {
                push_code(format!("{prefix}-{digits}"));
            }
        }
        pos = p_end;
    }

    codes
}

pub fn extract_code_from_filename(name: &str) -> Option<String> {
    extract_jav_codes(name, true).into_iter().next()
}

pub fn detect_markers_from_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let normalized: Vec<String> = texts
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(normalize_nfkc_upper)
        .collect();
    let mut markers = Vec::new();
    let mut seen = BTreeSet::new();
    let push = |seen: &mut BTreeSet<String>, markers: &mut Vec<String>, label: &str| {
        if seen.insert(label.to_owned()) {
            markers.push(label.to_owned());
        }
    };

    for t in &normalized {
        if contains_token_word(t, "IPPA") {
            push(&mut seen, &mut markers, "IPPA");
        }
        if match_no1_style(t) {
            push(&mut seen, &mut markers, "NO.1STYLE");
        }
        if contains_token_word(t, "MOODYZ") {
            push(&mut seen, &mut markers, "MOODYZ");
        }
        if contains_token_word(t, "IDEAPOCKET") || t.contains("アイポケ") {
            push(&mut seen, &mut markers, "IDEAPOCKET");
        }
        if contains_token_word(t, "MADONNA") {
            push(&mut seen, &mut markers, "MADONNA");
        }
        if contains_token_word(t, "FALENO") {
            push(&mut seen, &mut markers, "FALENO");
        }
        if contains_token_word(t, "PRESTIGE") {
            push(&mut seen, &mut markers, "PRESTIGE");
        }
        if contains_token_word(t, "ATTACKERS") {
            push(&mut seen, &mut markers, "ATTACKERS");
        }
        if t.contains("JABLE.TV") {
            push(&mut seen, &mut markers, "Jable.tv");
        }
        if t.contains("98T.LA") {
            push(&mut seen, &mut markers, "98T.LA");
        }
        if t.contains("98堂") || t.contains("色花堂") {
            push(&mut seen, &mut markers, "98堂");
        }
        if match_sod_create(t) {
            push(&mut seen, &mut markers, "SOD CREATE");
        }
        if t.contains("JAVPLAYER") || t.contains("JAV PLAYER") || t.contains("MODIFIED WITH JAV") {
            push(&mut seen, &mut markers, "JavPlayer");
        }
    }

    if seen.contains("IPPA") {
        for t in &normalized {
            let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
            let cb = compact.as_bytes();
            let mut i = 0;
            while i + 6 <= cb.len() {
                if cb[i] == b'0'
                    && cb[i..i + 6].iter().all(|b| b.is_ascii_digit())
                    && (i == 0 || !cb[i - 1].is_ascii_digit())
                    && (i + 6 >= cb.len() || !cb[i + 6].is_ascii_digit())
                {
                    push(&mut seen, &mut markers, &compact[i..i + 6]);
                    i += 6;
                    continue;
                }
                i += 1;
            }
        }
    }

    markers
}

pub fn detect_markers_from_watermark(watermark: &Value) -> Vec<String> {
    let texts: Vec<&str> = watermark["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect();
    detect_markers_from_texts(texts)
}

fn combine_subtitle_hint(has_u: bool, has_c: bool) -> Option<&'static str> {
    match (has_u, has_c) {
        (true, true) => Some("UC"),
        (true, false) => Some("U"),
        (false, true) => Some("C"),
        (false, false) => None,
    }
}

fn filename_subtitle_flags(name: &str) -> (bool, bool) {
    let upper = normalize_nfkc_upper(name);
    let stem = Path::new(&upper)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&upper);
    let has_c = upper.contains("中文字幕")
        || upper.contains("中文硬字幕")
        || stem.ends_with("-C")
        || stem.ends_with("_C")
        || stem.contains("-C ")
        || stem.contains("_C ")
        || stem.ends_with("-UC")
        || stem.ends_with("_UC")
        || stem.contains("-UC ")
        || stem.contains("_UC ");
    let has_u = upper.contains("JAVPLAYER")
        || upper.contains("无码")
        || upper.contains("無碼")
        || stem.ends_with("-U")
        || stem.ends_with("_U")
        || stem.contains("-U ")
        || stem.contains("_U ")
        || stem.ends_with("-UC")
        || stem.ends_with("_UC")
        || stem.contains("-UC ")
        || stem.contains("_UC ");
    (has_u, has_c)
}

pub fn derive_jav_signal(path: &str, data: &Value) -> Option<Value> {
    let file_name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    let fn_code = extract_code_from_filename(file_name);
    let (fn_u, fn_c) = filename_subtitle_flags(file_name);

    let stored_jav = if data["watermark"]["jav"]["detected"] == true {
        Some(&data["watermark"]["jav"])
    } else if data["jav"]["detected"] == true {
        Some(&data["jav"])
    } else {
        None
    };

    if let Some(existing) = stored_jav {
        let mut out = existing.clone();
        if out["code"].as_str().is_none_or(str::is_empty)
            && let Some(code) = &fn_code
        {
            out["code"] = json!(code);
            let mut sources: Vec<String> = out["sources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            if !sources.iter().any(|s| s == "filename") {
                sources.push("filename".to_owned());
            }
            out["sources"] = json!(sources);
        }
        let cur_sub = out["subtitle_hint"].as_str().unwrap_or("");
        let has_u = cur_sub == "U" || cur_sub == "UC" || fn_u;
        let has_c = cur_sub == "C" || cur_sub == "UC" || fn_c;
        if let Some(sub) = combine_subtitle_hint(has_u, has_c) {
            out["subtitle_hint"] = json!(sub);
        }
        return Some(out);
    }

    let markers = detect_markers_from_watermark(&data["watermark"]);
    let short_uncorroborated_long_prefix = markers.is_empty()
        && fn_code.as_ref().is_some_and(|code| {
            !code.starts_with("FC2-PPV-")
                && code
                    .split_once('-')
                    .is_some_and(|(p, _)| p.len() >= 5 && !KNOWN_LONG_PREFIXES.contains(&p))
                && data["watermark"]["duration"]
                    .as_f64()
                    .is_some_and(|d| d < 1800.0)
        });
    let fn_code = if short_uncorroborated_long_prefix {
        None
    } else {
        fn_code
    };
    if markers.is_empty() && fn_code.is_none() {
        return None;
    }

    let mut sources = Vec::new();
    if fn_code.is_some() {
        sources.push("filename");
    }
    if !markers.is_empty() {
        sources.push("watermark");
    }

    let marker_c = markers.iter().any(|m| m == "98T.LA" || m == "98堂");
    let marker_u = markers.iter().any(|m| m == "JavPlayer");
    let sub_hint = combine_subtitle_hint(fn_u || marker_u, fn_c || marker_c);

    Some(json!({
        "detected": true,
        "code": fn_code,
        "subtitle_hint": sub_hint,
        "markers": markers,
        "sources": sources,
    }))
}

pub fn canonicalize_code(raw: &str) -> Result<String> {
    let trimmed = raw.nfkc().collect::<String>().trim().to_uppercase();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() < 2
        || trimmed.len() > 32
        || !trimmed.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(Error::new(400, "invalid_request", "番号格式无效"));
    }
    Ok(trimmed)
}

pub fn lookup_peach(config: &Config, codes: &[String]) -> Result<Value> {
    let mut normalized_codes = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in codes {
        let code = canonicalize_code(raw)?;
        if !code.is_empty() && seen.insert(code.clone()) {
            normalized_codes.push(code);
        }
    }

    let mut code_map = serde_json::Map::new();
    if config.ledger.exists() && !normalized_codes.is_empty() {
        let conn = db::open_readonly(&config.ledger)?;
        for code in &normalized_codes {
            let assets = db::rows(
                &conn,
                "SELECT id, code, location, path, size, duration, studio, catalog_title \
                 FROM asset WHERE UPPER(COALESCE(code,''))=?1 AND disposal IS NULL \
                 AND LOWER(REPLACE(COALESCE(path,''), '\\', '/')) NOT LIKE '%/pikpak/%' \
                 ORDER BY id LIMIT 10",
                [code],
            )?;
            let mut performers = BTreeSet::new();
            let mut asset_rows = Vec::with_capacity(assets.len());
            for asset in &assets {
                let asset_id = db::integer(&asset["id"])?;
                let perf_rows = db::rows(
                    &conn,
                    "SELECT DISTINCT e.canonical_name \
                     FROM asset_entity ae JOIN entity e ON ae.entity_id=e.id \
                     WHERE ae.asset_id=?1 AND e.kind='performer' ORDER BY e.canonical_name",
                    [asset_id],
                )?;
                let mut item_performers = Vec::new();
                for pr in perf_rows {
                    if let Some(name) = pr["canonical_name"].as_str() {
                        performers.insert(name.to_owned());
                        item_performers.push(name.to_owned());
                    }
                }
                let mut row = asset.clone();
                row["id"] = json!(asset_id);
                if let Ok(sz) = db::integer(&asset["size"]) {
                    row["size"] = json!(sz);
                }
                row["performers"] = json!(item_performers);
                asset_rows.push(row);
            }
            code_map.insert(
                code.clone(),
                json!({
                    "exists": !asset_rows.is_empty(),
                    "assets": asset_rows,
                    "performers": performers.into_iter().collect::<Vec<_>>(),
                }),
            );
        }
    } else {
        for code in &normalized_codes {
            code_map.insert(
                code.clone(),
                json!({"exists": false, "assets": [], "performers": []}),
            );
        }
    }

    let mut folders = BTreeSet::new();
    let jav_root = config.jav();
    if jav_root.is_dir()
        && let Ok(entries) = fs::read_dir(&jav_root)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            if let Ok(ft) = entry.file_type()
                && !ft.is_symlink()
                && ft.is_dir()
            {
                folders.insert(name_str.to_owned());
            }
        }
    }

    let mut ordered_folders = Vec::new();
    if folders.remove("Telegram-未整理") {
        ordered_folders.push("Telegram-未整理".to_owned());
    }
    ordered_folders.extend(folders);

    let mut matched_performers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (code, val) in &code_map {
        if let Some(perfs) = val["performers"].as_array() {
            for p in perfs.iter().filter_map(Value::as_str) {
                matched_performers
                    .entry(p.to_owned())
                    .or_default()
                    .push(code.clone());
            }
        }
    }

    Ok(json!({
        "ok": true,
        "default_folder": "Telegram-未整理",
        "folders": ordered_folders,
        "codes": Value::Object(code_map),
        "matched_performers": matched_performers,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_jav_codes_and_rejects_false_positives() {
        assert_eq!(extract_jav_codes("MIKR031", false), vec!["MIKR-031"]);
        assert_eq!(
            extract_jav_codes("IPZZ_751_同学会夜_中文字幕.mp4", true),
            vec!["IPZZ-751"]
        );
        assert_eq!(
            extract_jav_codes("FC2-PPV-1550394.mp4", true),
            vec!["FC2-PPV-1550394"]
        );
        assert!(extract_jav_codes("video_2025-11-10.mp4", true).is_empty());
        assert!(extract_jav_codes("#yaya-728 #stripchat", true).is_empty());
        assert!(extract_jav_codes("X@yum_707", true).is_empty());
        assert!(extract_jav_codes("MDL_0010_1.mp4", true).is_empty());
        assert!(extract_jav_codes("MARIN-076 marin76.mp4", true).is_empty());
        assert_eq!(extract_jav_codes("STARS-123 stars123.mp4", true), vec!["STARS-123"]);
    }

    #[test]
    fn derives_jav_signal_for_legacy_ippa_and_filename_items() {
        let legacy_ippa = json!({
            "watermark": {
                "candidates": [{"text": "IPPA", "score": 0.996}]
            }
        });
        let sig = derive_jav_signal(
            "/mnt/media2/pikpak/My Telegram/From-Tg/clip.mp4",
            &legacy_ippa,
        )
        .unwrap();
        assert_eq!(sig["detected"], true);
        assert_eq!(sig["markers"], json!(["IPPA"]));
        assert_eq!(sig["code"], Value::Null);

        let uc_signal = derive_jav_signal(
            "/mnt/media2/pikpak/My Telegram/From-Tg/sone855.mp4",
            &json!({
                "watermark": {
                    "candidates": [
                        {"text": "IPPA", "score": 0.99},
                        {"text": "Modified with JavPlayer", "score": 0.95},
                        {"text": "www.98T.LA", "score": 0.98},
                    ]
                }
            }),
        )
        .unwrap();
        assert_eq!(uc_signal["subtitle_hint"], "UC");
        assert!(uc_signal["markers"].as_array().unwrap().contains(&json!("JavPlayer")));

        let short_handle = derive_jav_signal(
            "/mnt/media2/pikpak/My Telegram/From-摸鱼评论区/ALICE-012.mp4",
            &json!({
                "watermark": {
                    "duration": 900.0,
                    "candidates": []
                }
            }),
        );
        assert!(short_handle.is_none());

        let bare_sod = json!({
            "watermark": {
                "candidates": [{"text": "SOD", "score": 0.9}]
            }
        });
        assert!(derive_jav_signal("/mnt/media2/pikpak/My Telegram/clip.mp4", &bare_sod).is_none());
    }

    #[test]
    fn canonicalizes_and_validates_user_codes() {
        assert_eq!(canonicalize_code("  mikr-031 ").unwrap(), "MIKR-031");
        assert_eq!(canonicalize_code("").unwrap(), "");
        assert!(canonicalize_code("../etc").is_err());
        assert!(canonicalize_code("MIKR/031").is_err());
    }
}
