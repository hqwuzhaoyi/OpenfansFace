//! Archive-specific Peach deltas. The common ledger module owns transaction receipts.
use crate::{
    config::Config,
    db, metadata,
    model::{Error, Result},
    review,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub fn keys(db: &Connection, table: &str) -> Result<Vec<String>> {
    let mut rows = db::rows(db, &format!("PRAGMA table_info({table})"), [])?;
    rows.retain(|r| review::number(&r["pk"]).unwrap_or(0) > 0);
    rows.sort_by_key(|r| review::number(&r["pk"]).unwrap_or(0));
    if rows.is_empty() {
        return Err(Error::new(
            503,
            "database_contract",
            format!("{table} 缺少唯一主键，拒绝不确定写入"),
        ));
    }
    Ok(rows
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_owned())
        .collect())
}
pub fn table(
    table: db::Table,
    key_columns: Vec<String>,
    before: Vec<Value>,
    after: Vec<Value>,
) -> db::TableDelta {
    let mut scope = vec![];
    for row in before.iter().chain(&after) {
        let key: Value = Value::Object(
            key_columns
                .iter()
                .map(|k| (k.clone(), row[k].clone()))
                .collect(),
        );
        if !scope.contains(&key) {
            scope.push(key)
        }
    }
    db::TableDelta {
        table,
        key_columns,
        scope,
        before,
        after,
    }
}
/// Fill every actual column using its declared default. Never substitute a fixture table.
fn new_row(db: &Connection, table: &str, values: Value) -> Result<Value> {
    let mut row = serde_json::Map::new();
    for col in db::rows(db, &format!("PRAGMA table_info({table})"), [])? {
        let name = col["name"].as_str().unwrap();
        let value = if let Some(value) = values.get(name) {
            value.clone()
        } else if let Some(default) = col["dflt_value"].as_str() {
            db::rows(db, &format!("SELECT {default} AS value"), [])?[0]["value"].clone()
        } else {
            Value::Null
        };
        if value.is_null() && review::number(&col["notnull"]).unwrap_or(0) != 0 {
            return Err(Error::new(
                503,
                "database_contract",
                format!("{table}.{name} 缺少必需字段，停止归档"),
            ));
        }
        row.insert(name.into(), value);
    }
    Ok(Value::Object(row))
}
pub fn prepare(config: &Config, rows: &[Value], at: &str, operation_id: &str) -> Result<Value> {
    let mut db = db::open_readonly(&config.ledger)?;
    let tx = db.transaction()?;
    let mut planned = vec![];
    let mut canonical_links = BTreeMap::<i64, Vec<Value>>::new();
    let mut entities = BTreeMap::<(String, String), Value>::new();
    let mut entity_before = vec![];
    let entity_keys = keys(&tx, "entity")?;
    let link_keys = keys(&tx, "asset_entity")?;
    let mut next_link = i64::from_str_radix(
        &crate::model::hash(&json!([operation_id, "link"]))[..15],
        16,
    )
    .unwrap()
    .max(1);
    for row in rows {
        let src = row["src"].as_str().unwrap();
        let dst = row["dst"].as_str().unwrap();
        let name = row["creator"].as_str().unwrap();
        let is_channel = crate::model::is_channel_row(row);
        let entity_kind = if is_channel { "studio" } else { "creator" };
        let link_role = if is_channel { "studio" } else { "creator" };
        let normalized = name.to_lowercase();
        let assets = db::rows(
            &tx,
            "SELECT * FROM asset WHERE path=? AND disposal IS NULL ORDER BY id",
            [metadata::win(config, src)],
        )?;
        if assets.is_empty() {
            planned.push(json!({"skipped":true}));
            continue;
        }
        if assets.len() > 1 {
            return Err(Error::conflict("归档来源资产记录不唯一").at(src));
        }
        let new_path_assets = db::rows(
            &tx,
            "SELECT * FROM asset WHERE path=? ORDER BY id",
            [metadata::win(config, dst)],
        )?;
        for stub in &new_path_assets {
            if !db::rows(
                &tx,
                "SELECT 1 FROM asset_entity WHERE asset_id=? LIMIT 1",
                [db::integer(&stub["id"])?],
            )?
            .is_empty()
            {
                return Err(Error::new(409, "ledger_conflict", "目标路径已有带关联的账本记录").at(dst));
            }
        }
        let matches = db::rows(
            &tx,
            "SELECT * FROM entity WHERE kind=? AND (canonical_name=? OR normalized_name=?) ORDER BY id",
            params![entity_kind, name, normalized],
        )?;
        if matches.len() > 1 {
            return Err(Error::conflict("归档目标实体不唯一"));
        }
        for existing in &matches {
            if !entity_before.contains(existing) {
                entity_before.push(existing.clone());
            }
        }
        let entity_key = (entity_kind.to_owned(), normalized.clone());
        let entity = if let Some(existing) = matches.first() {
            existing.clone()
        } else if let Some(existing) = entities.get(&entity_key) {
            existing.clone()
        } else {
            json!({"kind":entity_kind,"canonical_name":name,"normalized_name":normalized})
        };
        entities.insert(entity_key, entity.clone());
        let asset = &assets[0];
        let aid = db::integer(&asset["id"])?;
        let eid = if matches.is_empty() {
            0
        } else {
            db::integer(&entity["id"])?
        };
        let links = db::rows(
            &tx,
            "SELECT * FROM asset_entity WHERE asset_id=? ORDER BY entity_id,role,source",
            [aid],
        )?;
        if let Some(expected) = row["asset_version"].as_str()
            && expected != crate::model::hash(&(&assets, &links))
        {
            return Err(Error::conflict("归档来源账本记录已变化").at(src));
        }
        let mut link_creator = |aid: i64, links: &[Value]| -> Result<Vec<Value>> {
            let mut after_links = links.to_vec();
            if !links
                .iter()
                .any(|r| r["entity_id"] == entity["id"] && r["role"] == link_role)
            {
                let mut fields = json!({"asset_id":review::integer(aid),"entity_id":review::integer(eid),"role":link_role,"source":"face-curation-8919","confidence":0.95,"metadata_json":"{}","first_seen_at":at,"last_seen_at":at});
                if link_keys == ["id"] {
                    fields["id"] = review::integer(next_link);
                    next_link += 1;
                }
                after_links.push(new_row(&tx, "asset_entity", fields)?);
            }
            Ok(after_links)
        };
        let after_links = link_creator(aid, &links)?;
        let canonical = if let Some(path) = row["canonical"].as_str() {
            let assets = db::rows(
                &tx,
                "SELECT * FROM asset WHERE path=? ORDER BY id",
                [metadata::win(config, path)],
            )?;
            if assets.len() != 1 || !assets[0]["disposal"].is_null() {
                if row.get("canonical_asset").is_some() {
                    return Err(Error::conflict("保留文件的账本记录缺失或不唯一").at(path));
                }
                Value::Null
            } else {
                if let Some(expected) = row["canonical_asset"].as_str()
                    && expected != crate::model::hash(&assets)
                {
                    return Err(Error::conflict("保留文件的账本记录已变化").at(path));
                }
                let canonical_id = db::integer(&assets[0]["id"])?;
                let before = db::rows(
                    &tx,
                    "SELECT * FROM asset_entity WHERE asset_id=? ORDER BY entity_id,role,source",
                    [canonical_id],
                )?;
                let after = if let Some(cached) = canonical_links.get(&canonical_id) {
                    cached.clone()
                } else {
                    let after = link_creator(canonical_id, &before)?;
                    canonical_links.insert(canonical_id, after.clone());
                    after
                };
                json!({"assets":assets,"links":before,"after_links":after})
            }
        } else {
            Value::Null
        };
        let mut after_asset = asset.clone();
        after_asset["path"] = json!(metadata::win(config, dst));
        planned.push(json!({"canonical":canonical,"asset":asset,"after_asset":after_asset,"links":links,"after_links":after_links,"entity":entity,"requested_name":name,"entity_matches":matches,"old_path_assets":db::rows(&tx,"SELECT * FROM asset WHERE path=? ORDER BY id",[metadata::win(config,src)])?,"new_path_assets":new_path_assets}));
    }
    Ok(
        json!({"files":planned,"entities_before":entity_before,"entities_after":entities.values().collect::<Vec<_>>(),"entity_keys":entity_keys,"link_keys":link_keys}),
    )
}
pub fn delta(prepared: &Value, successful: &[usize]) -> Result<crate::ledger::Delta> {
    let mut creators = BTreeMap::<(String, String), crate::ledger::CreatorIntent>::new();
    let mut guards = vec![];
    let mut assets = vec![];
    let mut after_assets = vec![];
    let mut links = vec![];
    let mut after_links = vec![];
    let mut entity_ids = BTreeSet::new();
    for &i in successful {
        let row = prepared["files"]
            .get(i)
            .ok_or_else(|| Error::conflict("归档提交范围越界"))?;
        if row["skipped"] == true {
            continue;
        }
        assets.push(row["asset"].clone());
        after_assets.push(row["after_asset"].clone());
        let mut all_links = row["links"].as_array().unwrap().clone();
        let mut all_after_links = row["after_links"].as_array().unwrap().clone();
        if let Some(canonical) = row["canonical"].as_object() {
            let canonical_assets = canonical["assets"].as_array().unwrap().clone();
            let canonical_id = canonical_assets[0]["id"].clone();
            let guard = db::Guard::AssetPath {
                path: canonical_assets[0]["path"].as_str().unwrap().into(),
                before: canonical_assets.clone(),
                after: canonical_assets,
            };
            if !guards.contains(&guard) {
                guards.push(guard);
            }
            let before = canonical["links"].as_array().unwrap().clone();
            let after = canonical["after_links"].as_array().unwrap().clone();
            let guard = db::Guard::AssetLinks {
                asset_id: canonical_id,
                before: before.clone(),
                after: if row["entity_matches"].as_array().unwrap().is_empty() {
                    before.clone()
                } else {
                    after.clone()
                },
            };
            if !guards.contains(&guard) {
                guards.push(guard);
            }
            all_links.extend(before);
            all_after_links.extend(after);
        }
        for link in &all_links {
            if !links.contains(link) {
                links.push(link.clone());
            }
        }
        let pending = row["entity_matches"].as_array().unwrap().is_empty();
        if pending {
            for link in &all_links {
                if !after_links.contains(link) {
                    after_links.push(link.clone());
                }
            }
            let entity_kind = row["entity"]["kind"].as_str().unwrap_or("creator");
            let normalized = row["entity"]["normalized_name"].as_str().unwrap();
            let intent = creators
                .entry((entity_kind.into(), normalized.into()))
                .or_insert_with(|| crate::ledger::CreatorIntent {
                    kind: entity_kind.into(),
                    aliases: vec![],
                    metadata_json: None,
                    canonical_name: row["entity"]["canonical_name"].as_str().unwrap().into(),
                    normalized_name: normalized.into(),
                    links: vec![],
                });
            for link in &all_after_links {
                if all_links.contains(link) {
                    continue;
                }
                let mut link = link.clone();
                link.as_object_mut().unwrap().remove("entity_id");
                if !intent.links.contains(&link) {
                    intent.links.push(link);
                }
            }
        } else {
            for link in &all_after_links {
                if !after_links.contains(link) {
                    after_links.push(link.clone());
                }
            }
            entity_ids.insert(db::integer(&row["entity"]["id"])?);
        }
        let old = row["old_path_assets"].as_array().unwrap().clone();
        let mut old_after = old.clone();
        old_after.retain(|a| a["id"] != row["asset"]["id"]);
        let new = row["new_path_assets"].as_array().unwrap().clone();
        for stub in &new {
            if stub["id"] != row["asset"]["id"] && !assets.iter().any(|a| a["id"] == stub["id"]) {
                assets.push(stub.clone());
                guards.push(db::Guard::AssetLinks {
                    asset_id: stub["id"].clone(),
                    before: vec![],
                    after: vec![],
                });
            }
        }
        let new_after = vec![row["after_asset"].clone()];
        guards.push(db::Guard::AssetPath {
            path: row["asset"]["path"].as_str().unwrap().into(),
            before: old,
            after: old_after,
        });
        guards.push(db::Guard::AssetPath {
            path: row["after_asset"]["path"].as_str().unwrap().into(),
            before: new,
            after: new_after,
        });
        guards.push(db::Guard::AssetLinks {
            asset_id: row["asset"]["id"].clone(),
            before: row["links"].as_array().unwrap().clone(),
            after: if pending {
                row["links"].as_array().unwrap().clone()
            } else {
                row["after_links"].as_array().unwrap().clone()
            },
        });
        let matches = row["entity_matches"].as_array().unwrap().clone();
        let after = matches.clone();
        let guard = db::Guard::CreatorName {
            kind: row["entity"]["kind"].as_str().unwrap_or("creator").into(),
            canonical: row["requested_name"].as_str().unwrap().into(),
            normalized: row["entity"]["normalized_name"].as_str().unwrap().into(),
            before: matches,
            after,
        };
        if !guards.contains(&guard) {
            guards.push(guard)
        }
    }
    let selected = |rows: &Value| -> Result<Vec<Value>> {
        rows.as_array()
            .unwrap()
            .iter()
            .filter(|r| !r["id"].is_null())
            .filter_map(|r| match db::integer(&r["id"]) {
                Ok(id) if entity_ids.contains(&id) => Some(Ok(r.clone())),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    };
    Ok(crate::ledger::Delta {
        creators: creators.into_values().collect(),
        changes: db::Delta {
            guards,
            tables: vec![
                table(
                    db::Table::Entity,
                    serde_json::from_value(prepared["entity_keys"].clone())?,
                    selected(&prepared["entities_before"])?,
                    selected(&prepared["entities_after"])?,
                ),
                table(db::Table::Asset, vec!["id".into()], assets, after_assets),
                table(
                    db::Table::AssetEntity,
                    serde_json::from_value(prepared["link_keys"].clone())?,
                    links,
                    after_links,
                ),
            ],
        },
    })
}
