//! Resolution persists intent only, using the same local metadata transaction as review.
use crate::{
    archive,
    config::Config,
    files,
    model::{Error, Result},
    record_store::{DocId, RecordDelta, RecordKey},
    review::{self, Prepared},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub fn alternate_name_with_index(name: &str, vid: &str, index: usize) -> String {
    use sha2::{Digest, Sha256};
    let p = Path::new(name);
    let digest = format!("{:x}", Sha256::digest(vid.as_bytes()));
    let tag = if index <= 1 {
        digest[..8].to_owned()
    } else {
        format!("{}-{index}", &digest[..8])
    };
    let ext = p
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty());
    let suffix = match ext {
        Some(ext) => format!(" (保留两份-{tag}).{ext}"),
        None => format!(" (保留两份-{tag})"),
    };
    let mut stem = p
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    while !stem.is_empty() && stem.len() + suffix.len() > 240 {
        stem.pop();
    }
    format!("{stem}{suffix}")
}
pub fn alternate_name(name: &str, vid: &str) -> String {
    alternate_name_with_index(name, vid, 1)
}
pub(crate) fn target_dir(config: &Config, target_kind: &str, name: &str) -> PathBuf {
    if target_kind == "channel" {
        config.channels().join(name)
    } else {
        config.creators().join(name)
    }
}
pub(crate) fn existing_target_entries(
    config: &Config,
    target_kind: &str,
    name: &str,
    filename: &str,
    dir_cache: &mut BTreeMap<PathBuf, BTreeMap<String, Vec<PathBuf>>>,
) -> Result<Vec<PathBuf>> {
    let target_path = target_dir(config, target_kind, name);
    let target_dirs = files::cached_case_insensitive_entries(dir_cache, &target_path)?;
    let mut matches = vec![];
    for dir in target_dirs {
        matches.extend(files::cached_case_insensitive_entries(
            dir_cache,
            &dir.join(filename),
        )?);
    }
    matches.sort();
    matches.dedup();
    if matches.is_empty() && target_path.join(filename).symlink_metadata().is_ok() {
        matches.push(target_path.join(filename));
    }
    Ok(matches)
}
pub(crate) fn unique_alternate_name_for(
    config: &Config,
    target_kind: &str,
    name: &str,
    original_name: &str,
    vid: &str,
    reserved_targets: &BTreeSet<String>,
    dir_cache: &mut BTreeMap<PathBuf, BTreeMap<String, Vec<PathBuf>>>,
) -> Result<String> {
    let base_dir = target_dir(config, target_kind, name);
    for index in 1..=1000usize {
        let candidate = alternate_name_with_index(original_name, vid, index);
        let candidate_key = files::folded_path(&base_dir.join(&candidate));
        if !reserved_targets.contains(&candidate_key)
            && existing_target_entries(config, target_kind, name, &candidate, dir_cache)?
                .is_empty()
        {
            validate_name(&candidate, original_name)?;
            return Ok(candidate);
        }
    }
    Err(Error::conflict("目标目录同名文件过多，无法生成保留两份文件名"))
}
pub fn validate_name(name: &str, original: &str) -> Result<()> {
    files::validate_name(name)?;
    if Path::new(name).extension().map(|s| s.to_ascii_lowercase())
        != Path::new(original)
            .extension()
            .map(|s| s.to_ascii_lowercase())
    {
        return Err(Error::new(400, "invalid_request", "请保留视频原来的扩展名"));
    }
    Ok(())
}
pub fn prepare(config: &Config, body: &Value) -> Result<Prepared> {
    let ids = review::vids(&body["vids"])?;
    let kind = body["kind"]
        .as_str()
        .filter(|s| ["rename", "stage-duplicate", "clear"].contains(s))
        .ok_or_else(|| Error::new(400, "invalid_request", "请选择处理方式"))?;
    let current = archive::preview(config)?;
    archive::validate_selected_rows(
        config,
        body,
        &current,
        &ids,
        "文件状态已变化，请刷新后重新选择",
    )?;
    let selected = current["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| ids.iter().any(|id| r["vid"] == *id))
        .collect::<Vec<_>>();
    if selected.len() != ids.len() {
        return Err(Error::conflict("部分任务已不在待归档中，请刷新"));
    }
    if kind != "clear"
        && selected.iter().any(|r| {
            !["duplicate", "conflict", "dupe-target"]
                .iter()
                .any(|s| r["status"] == *s)
                && r["resolution"].is_null()
        })
    {
        return Err(Error::conflict("只可为同名文件选择处理方式"));
    }
    if kind == "stage-duplicate"
        && selected.iter().any(|r| {
            r["original_size"].as_u64().unwrap_or(0) == 0
                || r["size"].as_u64().unwrap_or(0) == 0
                || r["src"].is_null()
        })
    {
        return Err(Error::conflict(
            "目标路径缺少可保留的常规文件，无法将源文件移入回收站；请选择保留两份",
        ));
    }
    let mut reserved_targets = BTreeSet::new();
    for row in current["rows"].as_array().unwrap() {
        if ids.iter().any(|id| row["vid"] == *id) || row["operation"] == "stage-duplicate" {
            continue;
        }
        if let Some(dst) = row["dst"].as_str() {
            reserved_targets.insert(files::folded_path(Path::new(dst)));
        }
        if let Some(orig) = row["original_dst"].as_str()
            && row["status"] != "ok"
        {
            reserved_targets.insert(files::folded_path(Path::new(orig)));
        }
    }
    let mut dir_cache = BTreeMap::new();
    let (_, mut queue) = review::read(config, "integration-queue.json", json!([]))?;
    let mut record_deltas = Vec::new();
    for item in queue.as_array_mut().unwrap() {
        let Some(row) = selected.iter().find(|r| r["vid"] == item["vid"]) else {
            continue;
        };
        let before = item.clone();
        item.as_object_mut().unwrap().remove("resolution");
        if kind == "rename" {
            let creator = row["creator"]
                .as_str()
                .ok_or_else(|| Error::conflict("人物或频道名无效"))?;
            let target_kind = crate::model::target_kind_str(&row["target_kind"]);
            let orig_name = row["name"].as_str().unwrap();
            let filename = if ids.len() == 1 && body.get("name").is_some() {
                let custom = body["name"]
                    .as_str()
                    .ok_or_else(|| Error::new(400, "invalid_request", "文件名无效"))?
                    .to_owned();
                validate_name(&custom, orig_name)?;
                let dst_key = files::folded_path(&target_dir(config, target_kind, creator).join(&custom));
                if reserved_targets.contains(&dst_key) {
                    return Err(Error::conflict(
                        "所选路径仍存在冲突，请换一个文件名或刷新检查",
                    ));
                }
                reserved_targets.insert(dst_key);
                custom
            } else {
                let generated = unique_alternate_name_for(
                    config,
                    target_kind,
                    creator,
                    orig_name,
                    row["vid"].as_str().unwrap(),
                    &reserved_targets,
                    &mut dir_cache,
                )?;
                reserved_targets.insert(files::folded_path(
                    &target_dir(config, target_kind, creator).join(&generated),
                ));
                generated
            };
            validate_name(&filename, orig_name)?;
            item["resolution"] = json!({"kind":"rename","name":filename});
        } else if kind == "stage-duplicate" {
            item["resolution"] = json!({"kind":"stage-duplicate"});
        }
        if before != *item
            && let Some(vid) = item["vid"].as_str()
        {
            record_deltas.push(RecordDelta {
                doc: DocId::IntegrationQueue,
                key: RecordKey::Vid(vid.to_owned()),
                before: Some(before),
                after: Some(item.clone()),
            });
        }
    }
    let next = archive::preview_queue(config, &queue)?;
    if kind != "clear"
        && next["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| ids.iter().any(|id| r["vid"] == *id) && r["status"] != "ok")
    {
        return Err(Error::conflict(
            "所选路径仍存在冲突，请换一个文件名或刷新检查",
        ));
    }
    Ok(Prepared {
        documents: vec![],
        record_deltas,
        at: None,
        jobs: vec![],
        job_updates: vec![],
        settings_before: vec![],
        settings_after: vec![],
        guards: json!({"vids": ids}),
        result: json!({
            "ok": true,
            "prepared": ids.len(),
            "version": next["version"],
            "row_versions": next["row_versions"]
        }),
        optional_rule: None,
        optional_restore: None,
    })
}
