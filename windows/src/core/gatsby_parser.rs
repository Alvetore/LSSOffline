use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct WebpackChunkMaps {
    pub js_name_map: HashMap<String, String>,
    pub js_hash_map: HashMap<String, String>,
    pub css_name_map: HashMap<String, String>,
    pub css_hash_map: HashMap<String, String>,
    pub js_fallback_to_id: bool,
    pub css_fallback_to_id: bool,
}

impl WebpackChunkMaps {
    pub fn resolve_js_chunk(&self, chunk_id: &str) -> Option<String> {
        let hash = self.js_hash_map.get(chunk_id)?;
        let name = self
            .js_name_map
            .get(chunk_id)
            .map(String::as_str)
            .or(if self.js_fallback_to_id { Some(chunk_id) } else { None });
        match name {
            Some(n) if !n.is_empty() => Some(format!("/{n}-{hash}.js")),
            _ => Some(format!("/{hash}.js")),
        }
    }

    pub fn resolve_css_chunk(&self, chunk_id: &str) -> Option<String> {
        let hash = self.css_hash_map.get(chunk_id)?;
        let name = self
            .css_name_map
            .get(chunk_id)
            .map(String::as_str)
            .or(if self.css_fallback_to_id { Some(chunk_id) } else { None });
        match name {
            Some(n) if !n.is_empty() => Some(format!("/{n}.{hash}.css")),
            _ => Some(format!("/{hash}.css")),
        }
    }
}

fn html_asset_attr_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)(?:src|href)\s*=\s*["']([^"']+)["']"#).unwrap())
}

fn static_asset_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"["'](/(?:static|icons|obr|fonts)/[a-zA-Z0-9._/\-]+\.(?:woff2|woff|ttf|eot|png|jpg|jpeg|webp|svg))["']"#).unwrap()
    })
}

fn static_css_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"url\(["']?(/(?:static|icons|obr|fonts)/[a-zA-Z0-9._/\-]+\.(?:woff2|woff|ttf|eot|png|jpg|jpeg|webp|svg))["']?\)"#).unwrap()
    })
}

fn dynamic_e_call_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.e\((\d+)\)").unwrap())
}

fn key_value_pair_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?:(\d+)|"([^"]+)")\s*:\s*"([^"]+)""#).unwrap())
}

const TARGET_CHUNK_MAP_KEYS: &[&str] = &[
    "app",
    "component---src-pages-characters-list-tsx",
    "component---src-pages-characters-digital-[id]-tsx",
    "component---src-pages-characters-digital-tsx",
    "component---src-pages-characters-builder-[id]-tsx",
    "component---src-pages-characters-builder-tsx",
    "component---cache-caches-gatsby-plugin-offline-app-shell-js",
];

pub fn extract_html_asset_paths(html: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for cap in html_asset_attr_regex().captures_iter(html) {
        let raw = cap[1].trim();
        if let Some(path) = normalize_local_path(raw) {
            if super::url_router::is_cacheable_frontend_asset(&path) {
                out.insert(path);
            }
        }
    }
    out
}

pub fn extract_chunk_map_paths(chunk_map_json: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(chunk_map_json) else {
        return out;
    };
    for (k, v) in root {
        if TARGET_CHUNK_MAP_KEYS.contains(&k.as_str()) {
            if let Value::Array(arr) = v {
                for elem in arr {
                    if let Some(s) = elem.as_str() {
                        if let Some(path) = normalize_local_path(s) {
                            out.insert(path);
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn extract_page_data_assets(page_data_json: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(page_data_json) else {
        return out;
    };
    if let Some(Value::Array(hashes)) = root.get("staticQueryHashes") {
        for elem in hashes {
            if let Some(s) = elem.as_str() {
                let h = s.trim();
                if !h.is_empty() {
                    out.insert(format!("/page-data/sq/d/{h}.json"));
                }
            }
        }
    }
    out
}

pub fn parse_webpack_runtime(runtime_js: &str) -> WebpackChunkMaps {
    let pu_body = extract_function_body(runtime_js, ".u=function(")
        .or_else(|| extract_function_body(runtime_js, ".u=("))
        .unwrap_or("");
    let css_body = extract_function_body(runtime_js, ".miniCssF=function(")
        .or_else(|| extract_function_body(runtime_js, ".miniCssF=("))
        .unwrap_or("");

    let js_maps = extract_object_literals(pu_body);
    let css_maps = extract_object_literals(css_body);

    let (js_name, js_hash) = if js_maps.len() >= 2 {
        (js_maps[0].clone(), js_maps[js_maps.len() - 1].clone())
    } else if js_maps.len() == 1 {
        (HashMap::new(), js_maps[0].clone())
    } else {
        (HashMap::new(), HashMap::new())
    };

    let (css_name, css_hash) = if css_maps.len() >= 2 {
        (css_maps[0].clone(), css_maps[css_maps.len() - 1].clone())
    } else if css_maps.len() == 1 {
        (HashMap::new(), css_maps[0].clone())
    } else {
        (HashMap::new(), HashMap::new())
    };

    WebpackChunkMaps {
        js_name_map: js_name,
        js_hash_map: js_hash,
        css_name_map: css_name,
        css_hash_map: css_hash,
        js_fallback_to_id: pu_body.contains("||e)"),
        css_fallback_to_id: css_body.contains("||e)"),
    }
}

pub fn extract_dynamic_chunk_ids(js_code: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for cap in dynamic_e_call_regex().captures_iter(js_code) {
        out.insert(cap[1].to_string());
    }
    out
}

pub fn extract_static_asset_paths(code_or_css: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for cap in static_asset_regex().captures_iter(code_or_css) {
        out.insert(cap[1].to_string());
    }
    for cap in static_css_url_regex().captures_iter(code_or_css) {
        out.insert(cap[1].to_string());
    }
    out
}

pub fn is_character_relevant_script(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    if !file.ends_with(".js") {
        return false;
    }
    if file.starts_with("webpack-runtime-") || file.starts_with("framework-") {
        return false;
    }
    if file.starts_with("component---")
        && !file.starts_with("component---src-pages-characters-")
        && !file.starts_with("component---cache-caches-gatsby-plugin-offline")
    {
        return false;
    }
    true
}

fn extract_function_body<'a>(source: &'a str, marker: &str) -> Option<&'a str> {
    let idx = source.find(marker)?;
    let brace_rel = source[idx..].find('{')?;
    let brace_start = idx + brace_rel;
    let end = find_matching_brace(source, brace_start)?;
    Some(&source[brace_start..=end])
}

fn extract_object_literals(fn_body: &str) -> Vec<HashMap<String, String>> {
    let mut maps = Vec::new();
    let bytes = fn_body.as_bytes();
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let Some(end) = find_matching_brace(fn_body, i) else {
                break;
            };
            let literal = &fn_body[i + 1..end];
            let mut parsed = HashMap::new();
            for cap in key_value_pair_regex().captures_iter(literal) {
                let key = cap
                    .get(1)
                    .or_else(|| cap.get(2))
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                let val = cap.get(3).map(|m| m.as_str().to_string()).unwrap_or_default();
                parsed.insert(key, val);
            }
            if !parsed.is_empty() {
                maps.push(parsed);
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    maps
}

fn find_matching_brace(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string: Option<u8> = None;
    let mut escaped = false;
    for (offset, &b) in text.as_bytes()[start..].iter().enumerate() {
        if let Some(quote) = in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                in_string = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => in_string = Some(b),
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(start + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn normalize_local_path(raw: &str) -> Option<String> {
    let without_hash = raw.split('#').next().unwrap_or(raw);
    let without_query = without_hash.split('?').next().unwrap_or(without_hash);
    if let Some(rest) = without_query.strip_prefix("https://longstoryshort.app/") {
        Some(format!("/{rest}"))
    } else if without_query.starts_with('/') && !without_query.starts_with("//") {
        Some(without_query.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_webpack_runtime_and_fonts() {
        let rt = r#"r.u=function(e){return({12:"abc",99:"foo"}[e]||e)+"-"+{12:"111",99:"222"}[e]+".js"};r.miniCssF=function(e){return{12:"st"}[e]+"."+{12:"333"}[e]+".css"};"#;
        let maps = parse_webpack_runtime(rt);
        assert_eq!(maps.resolve_js_chunk("12").as_deref(), Some("/abc-111.js"));
        assert_eq!(maps.resolve_css_chunk("12").as_deref(), Some("/st.333.css"));

        let css = r#"@font-face{src:url(/fonts/sofia-sans-condensed/sofia-900.woff2) format("woff2");background:url("/static/bg-123.png")}"#;
        let assets = extract_static_asset_paths(css);
        assert!(assets.contains("/fonts/sofia-sans-condensed/sofia-900.woff2"));
        assert!(assets.contains("/static/bg-123.png"));
    }
}
