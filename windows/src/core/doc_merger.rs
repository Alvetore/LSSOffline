use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use super::url_router;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchKind {
    Sheet,
    Metadata,
}

#[derive(Debug, Clone)]
pub struct PatchMergeResult {
    pub merged_character_json: String,
    pub synthetic_response_json: String,
    pub patch_kind: PatchKind,
    pub metadata_keys: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct CharacterAssetRequirements {
    pub edition: String,
    pub spell_ids: BTreeSet<String>,
    pub spell_slugs: BTreeSet<String>,
    pub avatar_urls: BTreeSet<String>,
}

const STRIP_FROM_CHARACTER_DOC: &[&str] = &["clientUpdatedAt", "sessionId", "_id", "updatedAt"];

pub fn extract_id(raw_json: &str) -> Option<String> {
    serde_json::from_str::<Value>(raw_json)
        .ok()?
        .get("_id")?
        .as_str()
        .map(|s| s.to_string())
}

pub fn extract_updated_at(raw_json: &str) -> Option<String> {
    serde_json::from_str::<Value>(raw_json)
        .ok()?
        .get("updatedAt")?
        .as_str().filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
}

pub fn is_no_op_patch(existing_char_json: Option<&str>, patch_body_json: &str) -> bool {
    let Some(existing_str) = existing_char_json.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let Ok(Value::Object(existing_obj)) = serde_json::from_str::<Value>(existing_str) else {
        return false;
    };
    let Ok(Value::Object(patch_obj)) = serde_json::from_str::<Value>(patch_body_json) else {
        return false;
    };

    for (key, new_val) in &patch_obj {
        if STRIP_FROM_CHARACTER_DOC.contains(&key.as_str()) {
            continue;
        }
        let Some(old_val) = existing_obj.get(key) else {
            if key == "wizard" && matches!(new_val, Value::Object(m) if m.is_empty()) {
                continue;
            }
            return false;
        };
        if key == "data" {
            let (Some(old_s), Some(new_s)) = (old_val.as_str(), new_val.as_str()) else {
                return false;
            };
            if !are_data_strings_equivalent(old_s, new_s) {
                return false;
            }
        } else if old_val != new_val {
            return false;
        }
    }
    true
}

fn are_data_strings_equivalent(old_data: &str, new_data: &str) -> bool {
    if old_data == new_data {
        return true;
    }
    let (Ok(Value::Object(mut old_obj)), Ok(Value::Object(mut new_obj))) = (
        serde_json::from_str::<Value>(old_data),
        serde_json::from_str::<Value>(new_data),
    ) else {
        return false;
    };
    for data in [&mut old_obj, &mut new_obj] {
        data.remove("createdAt");
        // Opening an editor drops its generated toolbar ID. Ignore it only for comparison.
        if let Some(Value::Object(text)) = data.get_mut("text") {
            for (key, block) in text {
                let Some(Value::Object(value)) = block.get_mut("value") else {
                    continue;
                };
                let generated = value.get("id").and_then(Value::as_str)
                    .and_then(|id| id.strip_prefix(&format!("hover-toolbar-{key}-")))
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()));
                if generated && value.get("data").is_some_and(Value::is_object) {
                    value.remove("id");
                }
            }
        }
    }
    old_obj == new_obj
}

pub fn apply_local_patch(
    existing_char_json: Option<&str>,
    char_id: &str,
    patch_body_json: &str,
    now_iso: &str,
) -> Result<PatchMergeResult, String> {
    let mut merged = existing_char_json
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("_id".to_string(), Value::String(char_id.to_string()));
            m
        });

    let patch_obj = serde_json::from_str::<Value>(patch_body_json)
        .map_err(|e| format!("Invalid patch JSON: {e}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "Patch JSON must be an object".to_string())?;

    let is_sheet_patch = patch_obj.contains_key("data");
    let patch_kind = if is_sheet_patch {
        PatchKind::Sheet
    } else {
        PatchKind::Metadata
    };

    let mut metadata_keys = Map::new();
    merged.insert("_id".to_string(), Value::String(char_id.to_string()));
    merged.insert("updatedAt".to_string(), Value::String(now_iso.to_string()));

    for (key, value) in patch_obj {
        if STRIP_FROM_CHARACTER_DOC.contains(&key.as_str()) {
            continue;
        }
        if key != "data" && !(is_sheet_patch && key == "wizard") {
            metadata_keys.insert(key.clone(), value.clone());
        }
        merged.insert(key, value);
    }

    let merged_json = serde_json::to_string(&Value::Object(merged)).map_err(|e| e.to_string())?;
    let synthetic_json = json!({
        "_id": char_id,
        "updatedAt": now_iso,
    })
    .to_string();

    Ok(PatchMergeResult {
        merged_character_json: merged_json,
        synthetic_response_json: synthetic_json,
        patch_kind,
        metadata_keys,
    })
}

pub fn build_sheet_patch_body(local_char_json: &str, client_updated_at: Option<&str>) -> String {
    let doc = serde_json::from_str::<Value>(local_char_json).unwrap_or(Value::Object(Map::new()));
    let mut body = Map::new();
    if let Some(data) = doc.get("data") {
        body.insert("data".to_string(), data.clone());
    }
    body.insert(
        "wizard".to_string(),
        doc.get("wizard")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    if let Some(ts) = client_updated_at.filter(|s| !s.trim().is_empty()) {
        body.insert(
            "clientUpdatedAt".to_string(),
            Value::String(ts.to_string()),
        );
    }
    Value::Object(body).to_string()
}

pub fn build_metadata_patch_body(
    metadata_fields_json: &str,
    client_updated_at: Option<&str>,
) -> String {
    let mut obj = serde_json::from_str::<Value>(metadata_fields_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(ts) = client_updated_at.filter(|s| !s.trim().is_empty()) {
        obj.insert(
            "clientUpdatedAt".to_string(),
            Value::String(ts.to_string()),
        );
    }
    Value::Object(obj).to_string()
}

pub fn merge_pending_metadata(
    existing_metadata_json: Option<&str>,
    new_keys: &Map<String, Value>,
) -> String {
    let mut base = existing_metadata_json
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for (k, v) in new_keys {
        base.insert(k.clone(), v.clone());
    }
    Value::Object(base).to_string()
}

pub fn rebuild_character_list_json(character_raw_jsons: &[String]) -> String {
    let items: Vec<Value> = character_raw_jsons
        .iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .collect();
    Value::Array(items).to_string()
}

pub fn extract_asset_requirements(char_raw_json: &str) -> CharacterAssetRequirements {
    let empty = CharacterAssetRequirements {
        edition: "2024".to_string(),
        spell_ids: BTreeSet::new(),
        spell_slugs: BTreeSet::new(),
        avatar_urls: BTreeSet::new(),
    };
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(char_raw_json) else {
        return empty;
    };

    let edition = [doc.get("edition"), doc.get("spells").and_then(|s| s.get("edition"))]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|e| matches!(*e, "2014" | "2024"))
        .unwrap_or("2024")
        .to_string();

    let mut spell_ids = BTreeSet::new();
    let mut spell_slugs = BTreeSet::new();
    let mut avatar_urls = BTreeSet::new();

    if let Some(Value::Object(spells_obj)) = doc.get("spells") {
        for list_key in ["book", "prepared", "slotless"] {
            if let Some(Value::Array(arr)) = spells_obj.get(list_key) {
                for elem in arr {
                    if let Some(val) = elem.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if is_mongo_object_id(val) {
                            spell_ids.insert(val.to_string());
                        } else {
                            spell_slugs.insert(val.to_string());
                        }
                    }
                }
            }
        }
        if let Some(Value::Array(granted)) = spells_obj.get("granted") {
            for item in granted {
                if let Some(id) = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    spell_ids.insert(id.to_string());
                }
            }
        }
        if let Some(Value::Array(pending)) = spells_obj.get("pending") {
            for item in pending {
                if let Some(slug) = item
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    spell_slugs.insert(slug.to_string());
                }
            }
        }
    }

    if let Some(data_str) = doc.get("data").and_then(|v| v.as_str()) {
        if let Ok(Value::Object(data_obj)) = serde_json::from_str::<Value>(data_str) {
            if let Some(Value::Array(ids)) = data_obj.get("spellsInfo")
                .and_then(|info| info.pointer("/available/spells"))
            {
                spell_ids.extend(ids.iter().filter_map(Value::as_str)
                    .filter(|id| is_mongo_object_id(id)).map(str::to_owned));
            }
            if let Some(Value::Object(avatar_obj)) = data_obj.get("avatar") {
                for key in ["jpeg", "webp", "url"] {
                    if let Some(u) = avatar_obj
                        .get(key)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| s.starts_with("http"))
                    {
                        avatar_urls.insert(url_router::normalize_avatar_url(u));
                    }
                }
            }
        }
    }

    CharacterAssetRequirements {
        edition,
        spell_ids,
        spell_slugs,
        avatar_urls,
    }
}

fn is_mongo_object_id(value: &str) -> bool {
    value.len() == 24 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_id_is_ignored_only_when_comparing_the_matching_field() {
        let source = r#"{"data":"{\"text\":{\"note\":{\"value\":{\"id\":\"hover-toolbar-note-123\",\"data\":{\"text\":\"a\"}}}}}"}"#;
        let opened = r#"{"data":"{\"text\":{\"note\":{\"value\":{\"data\":{\"text\":\"a\"}}}}}"}"#;
        assert!(is_no_op_patch(Some(source), opened));
        assert!(!is_no_op_patch(Some(source), &opened.replace("\"a", "\"b")));
        assert!(!is_no_op_patch(Some(&source.replace("note-123", "other-123")), opened));
    }

    #[test]
    fn detects_noop_patch_and_merges() {
        let base = r#"{"_id":"c1","updatedAt":"2026-01-01T00:00:00Z","data":"{\"name\":{\"value\":\"Hero\"},\"createdAt\":\"old\"}","wizard":{},"tags":[]}"#;
        let noop_patch = r#"{"data":"{\"name\":{\"value\":\"Hero\"},\"createdAt\":\"new\"}","clientUpdatedAt":"2026-01-01T00:00:00Z","wizard":{}}"#;
        assert!(is_no_op_patch(Some(base), noop_patch));

        let real_patch = r#"{"data":"{\"name\":{\"value\":\"Hero 2\"}}","clientUpdatedAt":"t0"}"#;
        assert!(!is_no_op_patch(Some(base), real_patch));

        let merged = apply_local_patch(Some(base), "c1", real_patch, "2026-01-02T00:00:00Z").unwrap();
        assert_eq!(merged.patch_kind, PatchKind::Sheet);
        assert_eq!(
            extract_updated_at(&merged.merged_character_json).as_deref(),
            Some("2026-01-02T00:00:00Z")
        );
    }
}
