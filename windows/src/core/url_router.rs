use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use url::Url;

pub const WEB_HOST: &str = "longstoryshort.app";
pub const API_HOST: &str = "api.longstoryshort.app";
pub const AVATAR_HOST: &str = "hotbox.longstoryshort.app";
pub const YANDEX_AVATAR_HOST: &str = "avatars.mds.yandex.net";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    MuteTelemetryOrSw,
    Api { path: String, query: Option<String> },
    FrontendHtml { snapshot_key: String, canonical_path: String },
    FrontendAsset { relative_path: String, fallback_path: Option<String> },
    Avatar { normalized_url: String, cache_key: String },
    Passthrough,
}

fn digital_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/characters/digital/([^/]+)/?$").unwrap())
}

fn builder_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/characters/builder/([^/]+)/?$").unwrap())
}

fn digital_page_data_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/page-data/characters/digital/[^/]+/page-data\.json$").unwrap())
}

fn builder_page_data_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/page-data/characters/builder/[^/]+/page-data\.json$").unwrap())
}

fn legacy_s3_avatar_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^https?://lss-s3-files\.s3(?:\.[a-z0-9-]+)?\.amazonaws\.com/(.+)$").unwrap()
    })
}

pub fn classify(raw_url: &str) -> RouteTarget {
    let sanitized = raw_url.replace('[', "%5B").replace(']', "%5D");
    let Ok(uri) = Url::parse(&sanitized) else {
        return RouteTarget::Passthrough;
    };
    let Some(host_str) = uri.host_str() else {
        return RouteTarget::Passthrough;
    };
    let host = host_str.to_ascii_lowercase();
    let path = uri
        .path()
        .replace("%5B", "[")
        .replace("%5b", "[")
        .replace("%5D", "]")
        .replace("%5d", "]");
    let path = if path.is_empty() { "/".to_string() } else { path };

    if host == "mc.yandex.ru" || host == "argus.longstoryshort.app" {
        return RouteTarget::MuteTelemetryOrSw;
    }

    if host == API_HOST {
        return RouteTarget::Api {
            path,
            query: uri.query().map(|q| q.to_string()),
        };
    }

    if is_avatar_host(&host, &path) {
        let normalized = normalize_avatar_url(raw_url);
        let cache_key = avatar_cache_key(&normalized);
        return RouteTarget::Avatar {
            normalized_url: normalized,
            cache_key,
        };
    }

    if host != WEB_HOST {
        return RouteTarget::Passthrough;
    }

    if path == "/sw.js" || path.starts_with("/workbox-") {
        return RouteTarget::MuteTelemetryOrSw;
    }

    if path == "/characters/list" || path == "/characters/list/" {
        return RouteTarget::FrontendHtml {
            snapshot_key: "routes/characters_list.html".to_string(),
            canonical_path: "/characters/list/".to_string(),
        };
    }
    if digital_path_regex().is_match(&path) {
        return RouteTarget::FrontendHtml {
            snapshot_key: "routes/characters_digital.html".to_string(),
            canonical_path: "/characters/digital/".to_string(),
        };
    }
    if builder_path_regex().is_match(&path) {
        return RouteTarget::FrontendHtml {
            snapshot_key: "routes/characters_builder.html".to_string(),
            canonical_path: "/characters/builder/".to_string(),
        };
    }
    if path == "/offline-plugin-app-shell-fallback"
        || path == "/offline-plugin-app-shell-fallback/"
        || path == "/offline-plugin-app-shell-fallback/index.html"
    {
        return RouteTarget::FrontendHtml {
            snapshot_key: "routes/offline_shell.html".to_string(),
            canonical_path: "/offline-plugin-app-shell-fallback/index.html".to_string(),
        };
    }

    if is_cacheable_frontend_asset(&path) {
        let clean_relative = path.trim_start_matches('/');
        let fallback = if digital_page_data_regex().is_match(&path) {
            Some("assets/page-data/characters/digital/[id]/page-data.json".to_string())
        } else if builder_page_data_regex().is_match(&path) {
            Some("assets/page-data/characters/builder/[id]/page-data.json".to_string())
        } else {
            None
        };
        return RouteTarget::FrontendAsset {
            relative_path: format!("assets/{clean_relative}"),
            fallback_path: fallback,
        };
    }

    RouteTarget::Passthrough
}

pub fn is_cacheable_frontend_asset(path: &str) -> bool {
    if path == "/chunk-map.json" || path == "/manifest.webmanifest" {
        return true;
    }
    if path.starts_with("/page-data/") && path.ends_with(".json") {
        return true;
    }
    if path.starts_with("/static/")
        || path.starts_with("/icons/")
        || path.starts_with("/obr/")
        || path.starts_with("/fonts/")
    {
        return true;
    }
    path.ends_with_ci(".js")
        || path.ends_with_ci(".css")
        || path.ends_with_ci(".woff2")
        || path.ends_with_ci(".woff")
        || path.ends_with_ci(".ttf")
        || path.ends_with_ci(".svg")
        || path.ends_with_ci(".png")
}

trait EndsWithCi {
    fn ends_with_ci(&self, suffix: &str) -> bool;
}
impl EndsWithCi for str {
    fn ends_with_ci(&self, suffix: &str) -> bool {
        self.to_ascii_lowercase().ends_with(suffix)
    }
}

fn is_avatar_host(host: &str, path: &str) -> bool {
    if host == AVATAR_HOST && path.starts_with("/avatar/") {
        return true;
    }
    if host == YANDEX_AVATAR_HOST {
        return true;
    }
    if host.starts_with("lss-s3-files.s3") && host.ends_with(".amazonaws.com") {
        return true;
    }
    false
}

pub fn normalize_avatar_url(url: &str) -> String {
    if let Some(caps) = legacy_s3_avatar_regex().captures(url) {
        if let Some(key) = caps.get(1) {
            return format!("https://{AVATAR_HOST}/{}", key.as_str());
        }
    }
    url.to_string()
}

pub fn avatar_cache_key(url: &str) -> String {
    let normalized = normalize_avatar_url(url);
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let hex_str: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let prefix = &hex_str[..24];
    let ext = Url::parse(&normalized)
        .ok()
        .and_then(|u| {
            u.path()
                .rsplit('.')
                .next()
                .map(|e| e.to_ascii_lowercase())
        })
        .filter(|e| matches!(e.as_str(), "webp" | "jpeg" | "jpg" | "png" | "gif"))
        .unwrap_or_else(|| "bin".to_string());
    format!("{prefix}.{ext}")
}

pub fn guess_mime_type(path: &str) -> &'static str {
    let lower = path.split('?').next().unwrap_or(path).to_ascii_lowercase();
    if lower.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".json") || lower.ends_with(".webmanifest") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else if lower.ends_with(".woff") {
        "font/woff"
    } else if lower.ends_with(".ttf") {
        "font/ttf"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_routes_and_match_path_brackets() {
        assert_eq!(
            classify("https://longstoryshort.app/characters/list/"),
            RouteTarget::FrontendHtml {
                snapshot_key: "routes/characters_list.html".to_string(),
                canonical_path: "/characters/list/".to_string(),
            }
        );
        assert_eq!(
            classify("https://longstoryshort.app/characters/digital/6b0f1c2fca7797fc66bb8f5b"),
            RouteTarget::FrontendHtml {
                snapshot_key: "routes/characters_digital.html".to_string(),
                canonical_path: "/characters/digital/".to_string(),
            }
        );
        assert_eq!(
            classify("https://longstoryshort.app/characters/builder/6b0f1c2fca7797fc66bb8f5b/"),
            RouteTarget::FrontendHtml {
                snapshot_key: "routes/characters_builder.html".to_string(),
                canonical_path: "/characters/builder/".to_string(),
            }
        );
        assert_eq!(
            classify("https://longstoryshort.app/page-data/characters/digital/[id]/page-data.json"),
            RouteTarget::FrontendAsset {
                relative_path: "assets/page-data/characters/digital/[id]/page-data.json".to_string(),
                fallback_path: Some(
                    "assets/page-data/characters/digital/[id]/page-data.json".to_string()
                ),
            }
        );
        assert_eq!(
            classify("https://longstoryshort.app/page-data/characters/builder/abc123/page-data.json"),
            RouteTarget::FrontendAsset {
                relative_path: "assets/page-data/characters/builder/abc123/page-data.json"
                    .to_string(),
                fallback_path: Some(
                    "assets/page-data/characters/builder/[id]/page-data.json".to_string()
                ),
            }
        );
        assert_eq!(
            classify("https://longstoryshort.app/fonts/sofia-sans-condensed/sofia-sans-condensed-900.woff2"),
            RouteTarget::FrontendAsset {
                relative_path: "assets/fonts/sofia-sans-condensed/sofia-sans-condensed-900.woff2".to_string(),
                fallback_path: None,
            }
        );
        assert_eq!(
            classify("https://api.longstoryshort.app/spells/list/?ids=1,2&edition=2024"),
            RouteTarget::Api {
                path: "/spells/list/".to_string(),
                query: Some("ids=1,2&edition=2024".to_string()),
            }
        );
    }

    #[test]
    fn normalizes_legacy_s3_avatars() {
        assert_eq!(
            normalize_avatar_url("https://lss-s3-files.s3.eu-central-1.amazonaws.com/avatar/a.webp"),
            "https://hotbox.longstoryshort.app/avatar/a.webp"
        );
    }
}
