use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::form_urlencoded;

#[derive(Debug, Clone)]
pub struct CachedSpellRecord {
    pub spell_id: String,
    pub slug: String,
    pub edition: String,
    pub raw_json: String,
}

impl CachedSpellRecord {
    pub fn from_value(val: &Value, edition: &str) -> Option<Self> {
        let id = val.get("_id").or_else(|| val.get("id"))?.as_str()?;
        if id.is_empty() {
            return None;
        }
        Some(Self {
            spell_id: id.into(),
            slug: val
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            edition: edition.into(),
            raw_json: val.to_string(),
        })
    }

    pub fn detail(raw: &str, id: &str, edition: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(raw).ok()?;
        if !value["system"].is_object() {
            return None;
        }
        Self::from_value(&value, edition).filter(|s| s.spell_id == id)
    }

    // The catalog, lists and detail endpoint each supply different system fields.
    // Replace complete fields (e.g. range) so an old unit or value cannot leak in.
    pub fn merge_into(&self, previous: &str) -> String {
        let (Ok(Value::Object(mut base)), Ok(Value::Object(mut next))) = (
            serde_json::from_str(previous),
            serde_json::from_str(&self.raw_json),
        ) else {
            return self.raw_json.clone();
        };
        if let Some(Value::Object(system)) = base.get_mut("system") {
            if let Some(Value::Object(fields)) = next.remove("system") {
                system.extend(fields);
            }
        }
        base.extend(next);
        Value::Object(base).to_string()
    }
}

pub fn parse_query_params(raw_query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = raw_query.filter(|s| !s.trim().is_empty()) else {
        return map;
    };
    for (k, v) in form_urlencoded::parse(q.as_bytes()) {
        map.insert(k.into_owned(), v.into_owned());
    }
    map
}

// A custom spell can be shared across editions. A built-in spell cannot.
fn index_spells<'a>(
    edition: &str,
    spells: &'a [CachedSpellRecord],
    key: fn(&CachedSpellRecord) -> &str,
) -> HashMap<&'a str, &'a CachedSpellRecord> {
    let mut by_key = HashMap::new();
    for spell in spells {
        if spell.edition == edition {
            by_key.insert(key(spell), spell);
        } else if spell.edition == "custom" {
            by_key.entry(key(spell)).or_insert(spell);
        }
    }
    by_key
}

fn select_spells<'a>(
    requested: Option<&str>,
    by_key: HashMap<&str, &'a CachedSpellRecord>,
) -> Vec<&'a CachedSpellRecord> {
    let mut seen = HashSet::new();
    requested
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none" && seen.insert(*s))
        .filter_map(|s| by_key.get(s).copied())
        .collect()
}

pub fn build_spell_list_response(
    ids_param: Option<&str>,
    edition: &str,
    spells: &[CachedSpellRecord],
) -> String {
    let selected = select_spells(ids_param, index_spells(edition, spells, |s| &s.spell_id));
    if selected.is_empty() {
        return "[]".into();
    }
    group_by_level(selected, &HashSet::new())
}

pub fn build_spells_by_slug_response(
    slugs_param: Option<&str>,
    edition: &str,
    spells: &[CachedSpellRecord],
) -> String {
    let selected = select_spells(slugs_param, index_spells(edition, spells, |s| &s.slug));
    let matched: Vec<_> = selected.iter().map(|s| s.raw_json.as_str()).collect();
    format!("[{}]", matched.join(","))
}

pub fn build_available_spells_response(
    classes_param: Option<&str>,
    edition: &str,
    spells: &[CachedSpellRecord],
) -> String {
    let classes = classes_param
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let candidates = index_spells(edition, spells, |s| &s.spell_id);
    group_by_level(candidates.into_values(), &classes)
}

fn group_by_level<'a>(
    spells: impl IntoIterator<Item = &'a CachedSpellRecord>,
    classes: &HashSet<String>,
) -> String {
    // The sheet uses the index of the group as the spell level, including empty levels.
    let mut buckets: [Vec<Value>; 10] = Default::default();
    for record in spells {
        let Ok(Value::Object(obj)) = serde_json::from_str(&record.raw_json) else {
            continue;
        };
        if !classes.is_empty() && !matches_any_class(&obj, classes) {
            continue;
        }
        let level = extract_spell_level(&obj).clamp(0, 9) as usize;
        buckets[level].push(Value::Object(obj));
    }
    for bucket in &mut buckets {
        bucket.sort_by_cached_key(|spell| {
            spell["name"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .replace('ё', "е")
        });
    }
    serde_json::to_string(&buckets).expect("JSON spell groups")
}

fn extract_spell_level(obj: &serde_json::Map<String, Value>) -> i64 {
    if let Some(val) = obj.get("system").and_then(|s| s.get("level")) {
        if let Some(n) = parse_int_value(val) {
            return n;
        }
    }
    if let Some(val) = obj.get("level") {
        if let Some(n) = parse_int_value(val) {
            return n;
        }
    }
    0
}

fn parse_int_value(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn matches_any_class(
    obj: &serde_json::Map<String, Value>,
    requested_classes: &HashSet<String>,
) -> bool {
    let Some(Value::Array(arr)) = obj.get("classes") else {
        return false;
    };
    for elem in arr {
        let cls = match elem {
            Value::Object(m) => m
                .get("slug")
                .or_else(|| m.get("id"))
                .or_else(|| m.get("name"))
                .and_then(|v| v.as_str()),
            _ => elem.as_str(),
        };
        if let Some(name) = cls.map(|s| s.trim().to_ascii_lowercase()) {
            if !name.is_empty() && requested_classes.contains(&name) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_spell_lists_and_buckets() {
        let mut spells = vec![CachedSpellRecord {
            spell_id: "s1".to_string(),
            slug: "fireball".to_string(),
            edition: "2024".to_string(),
            raw_json: r#"{"_id":"s1","slug":"fireball","level":3,"classes":["wizard"]}"#
                .to_string(),
        }];
        let body = build_spell_list_response(Some("s1,s1"), "2024", &spells);
        let grouped: Vec<Vec<Value>> = serde_json::from_str(&body).unwrap();
        assert_eq!(grouped.len(), 10);
        assert!(grouped[0].is_empty());
        assert_eq!(grouped[3].len(), 1);
        assert_eq!(grouped[3][0]["slug"], "fireball");
        assert_eq!(build_spell_list_response(Some("s1"), "2014", &spells), "[]");
        assert_eq!(
            build_spells_by_slug_response(Some("fireball"), "2014", &spells),
            "[]"
        );
        assert_eq!(
            build_spell_list_response(Some("none"), "2024", &spells),
            "[]"
        );
        spells.push(CachedSpellRecord {
            edition: "custom".into(),
            ..spells[0].clone()
        });
        assert_eq!(
            build_available_spells_response(Some("wizard"), "2024", &spells)
                .matches("fireball")
                .count(),
            1
        );
        assert!(
            build_available_spells_response(Some("wizard"), "2024", &spells).contains("fireball")
        );
    }
}
