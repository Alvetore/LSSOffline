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

pub fn build_spell_list_response(
    ids_param: Option<&str>,
    edition: &str,
    spells: &[CachedSpellRecord],
) -> String {
    let requested_ids: Vec<&str> = ids_param
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none")
        .collect();
    if requested_ids.is_empty() {
        return "[]".to_string();
    }

    let by_ed_id: HashMap<&str, &str> = spells
        .iter()
        .filter(|s| s.edition == edition)
        .map(|s| (s.spell_id.as_str(), s.raw_json.as_str()))
        .collect();
    let by_any_id: HashMap<&str, &str> = spells
        .iter()
        .map(|s| (s.spell_id.as_str(), s.raw_json.as_str()))
        .collect();

    let matched: Vec<&str> = requested_ids
        .into_iter()
        .filter_map(|id| by_ed_id.get(id).or_else(|| by_any_id.get(id)).copied())
        .collect();

    if matched.is_empty() {
        "[]".to_string()
    } else {
        format!("[[{}]]", matched.join(","))
    }
}

pub fn build_spells_by_slug_response(
    slugs_param: Option<&str>,
    edition: &str,
    spells: &[CachedSpellRecord],
) -> String {
    let requested: Vec<&str> = slugs_param
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if requested.is_empty() {
        return "[]".to_string();
    }

    let by_ed_slug: HashMap<&str, &str> = spells
        .iter()
        .filter(|s| s.edition == edition)
        .map(|s| (s.slug.as_str(), s.raw_json.as_str()))
        .collect();
    let by_any_slug: HashMap<&str, &str> = spells
        .iter()
        .map(|s| (s.slug.as_str(), s.raw_json.as_str()))
        .collect();

    let matched: Vec<&str> = requested
        .into_iter()
        .filter_map(|slug| by_ed_slug.get(slug).or_else(|| by_any_slug.get(slug)).copied())
        .collect();

    format!("[{}]", matched.join(","))
}

pub fn build_available_spells_response(
    classes_param: Option<&str>,
    edition: &str,
    spells: &[CachedSpellRecord],
) -> String {
    let requested_classes: HashSet<String> = classes_param
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut buckets: [Vec<&str>; 10] = Default::default();
    for record in spells
        .iter()
        .filter(|s| s.edition == edition || s.edition == "custom")
    {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&record.raw_json) else {
            continue;
        };
        if !requested_classes.is_empty() && !matches_any_class(&obj, &requested_classes) {
            continue;
        }
        let level = extract_spell_level(&obj).clamp(0, 9) as usize;
        buckets[level].push(record.raw_json.as_str());
    }

    let joined: Vec<String> = buckets
        .iter()
        .map(|b| format!("[{}]", b.join(",")))
        .collect();
    format!("[{}]", joined.join(","))
}

pub fn find_spell_by_id<'a>(
    spell_id: &str,
    edition: &str,
    spells: &'a [CachedSpellRecord],
) -> Option<&'a str> {
    spells
        .iter()
        .find(|s| s.spell_id == spell_id && s.edition == edition)
        .or_else(|| spells.iter().find(|s| s.spell_id == spell_id))
        .map(|s| s.raw_json.as_str())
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
        let spells = vec![CachedSpellRecord {
            spell_id: "s1".to_string(),
            slug: "fireball".to_string(),
            edition: "2024".to_string(),
            raw_json: r#"{"_id":"s1","slug":"fireball","level":3,"classes":["wizard"]}"#
                .to_string(),
        }];
        assert_eq!(
            build_spell_list_response(Some("s1"), "2024", &spells),
            r#"[[{"_id":"s1","slug":"fireball","level":3,"classes":["wizard"]}]]"#
        );
        assert_eq!(build_spell_list_response(Some("none"), "2024", &spells), "[]");
        assert!(build_available_spells_response(Some("wizard"), "2024", &spells)
            .contains("fireball"));
    }
}
