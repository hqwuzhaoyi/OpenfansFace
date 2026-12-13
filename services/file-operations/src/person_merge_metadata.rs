//! Merge-specific precedence. Only semantic fields change; profiles and raw evidence remain intact.
use crate::model::Plan;
use serde_json::{Value, json};
pub(crate) fn merge_names(plan: &Plan, key: &str) -> Vec<String> {
    plan.execution.as_ref().unwrap().data[key]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}
pub(crate) fn rows(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}
pub(crate) fn dedup(
    rows: impl IntoIterator<Item = Value>,
    key: impl Fn(&Value) -> Value,
) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    for row in rows {
        if let Some(i) = out.iter().position(|old| key(old) == key(&row)) {
            out[i] = row;
        } else {
            out.push(row);
        }
    }
    out
}
fn union(a: &Value, b: &Value) -> Value {
    let mut result = rows(a);
    for item in rows(b) {
        if !result.contains(&item) {
            result.push(item);
        }
    }
    json!(result)
}
pub fn transform(value: &Value, plan: &Plan) -> Value {
    fn visit(value: &Value, key: &str, plan: &Plan) -> Value {
        match value {
            Value::Array(items) => {
                let mut out = items.iter().map(|v| visit(v, "", plan)).collect::<Vec<_>>();
                if ["candidates", "matches"].contains(&key)
                    && items.iter().any(|v| {
                        v["name"].as_str().is_some_and(|s| {
                            crate::person_rename::names(plan).iter().any(|n| n == s)
                        })
                    })
                    && out.iter().all(|v| v["name"].is_string())
                {
                    let mut merged: Vec<Value> = vec![];
                    for item in out {
                        if let Some(old) = merged.iter_mut().find(|v| v["name"] == item["name"]) {
                            let previous = old.clone();
                            old.as_object_mut()
                                .unwrap()
                                .extend(item.as_object().unwrap().clone());
                            for key in ["sources", "evidence"] {
                                if previous.get(key).is_some() || item.get(key).is_some() {
                                    old[key] = union(&previous[key], &item[key]);
                                }
                            }
                            for key in ["score", "support"] {
                                if let Some(max) = previous[key]
                                    .as_f64()
                                    .into_iter()
                                    .chain(item[key].as_f64())
                                    .reduce(f64::max)
                                {
                                    old[key] = json!(max);
                                }
                            }
                        } else {
                            merged.push(item)
                        }
                    }
                    out = merged;
                }
                json!(out)
            }
            Value::Object(map) => {
                let mut next = Value::Object(
                    map.iter()
                        .map(|(k, v)| (k.clone(), visit(v, k, plan)))
                        .collect(),
                );
                if value["kind"] == "conflict"
                    && rows(&value["candidates"]).len() > rows(&next["candidates"]).len()
                    && rows(&next["candidates"]).len() == 1
                {
                    next["kind"] = json!("suggested");
                    next["suggested"] = next["candidates"][0]["name"].clone();
                }
                next
            }
            _ => value.clone(),
        }
    }
    visit(&crate::person_rename::transform(value, plan), "", plan)
}

pub(crate) fn combine_report_identity(
    related: &[Value],
    base: &Value,
    source: &[String],
    target: &[String],
    target_person: &str,
) -> Value {
    let mut combined = base.clone();
    if combined["rep_thumb"].is_null() || combined["rep_thumb"] == "" {
        combined["rep_thumb"] = related
            .iter()
            .find(|r| !r["rep_thumb"].is_null() && r["rep_thumb"] != "")
            .map(|r| r["rep_thumb"].clone())
            .unwrap_or(Value::Null);
    }
    let ordered = related
        .iter()
        .filter(|r| *r != base)
        .chain(std::iter::once(base));
    let mut aliases = vec![];
    let mut vids = vec![];
    for row in ordered {
        aliases.extend(rows(&row["aliases"]));
        vids.extend(rows(&row["vids"]));
    }
    aliases.extend(source.iter().map(|s| json!(s)));
    aliases.extend(
        target
            .iter()
            .filter(|s| *s != target_person)
            .map(|s| json!(s)),
    );
    combined["aliases"] = json!(dedup(
        aliases.into_iter().filter(|v| v != target_person),
        Clone::clone
    ));
    combined["vids"] = json!(dedup(vids, |v| v["vid"].clone()));
    combined
}
