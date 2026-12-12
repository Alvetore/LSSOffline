use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ArrayVec, DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::DefaultConnector;
use ureq::{Agent, Error as UreqError, Proxy};

pub const DEFAULT_API_BASE: &str = "https://api.longstoryshort.app";
pub const DEFAULT_WEB_BASE: &str = "https://longstoryshort.app";
const DNS_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone)]
pub enum ApiClientError {
    Http { status: u16, body: String },
    Transport(String),
}

impl From<String> for ApiClientError {
    fn from(message: String) -> Self {
        Self::Transport(message)
    }
}

impl fmt::Display for ApiClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiClientError::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            ApiClientError::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

impl ApiClientError {
    pub fn status_code(&self) -> Option<u16> {
        match self {
            ApiClientError::Http { status, .. } => Some(*status),
            ApiClientError::Transport(_) => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct ResilientResolver {
    cache: Mutex<HashMap<String, (Vec<IpAddr>, Instant)>>,
    doh_agent: OnceLock<Agent>,
}

impl ResilientResolver {
    fn doh_agent(&self) -> &Agent {
        self.doh_agent.get_or_init(|| {
            let cfg = Config::builder()
                .timeout_global(Some(Duration::from_secs(5)))
                .http_status_as_error(false)
                .build();
            Agent::new_with_config(cfg)
        })
    }

    fn query_doh_a(&self, host: &str, url_template: &str) -> Vec<IpAddr> {
        let url = format!("{url_template}?name={host}&type=A");
        let Ok(mut resp) = self
            .doh_agent()
            .get(&url)
            .header("Accept", "application/dns-json")
            .call()
        else {
            return Vec::new();
        };
        if resp.status().as_u16() >= 400 {
            return Vec::new();
        }
        let Ok(text) = resp.body_mut().read_to_string() else {
            return Vec::new();
        };
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
            return Vec::new();
        };
        let Some(Value::Array(answers)) = root.get("Answer") else {
            return Vec::new();
        };
        answers
            .iter()
            .filter_map(|elem| {
                let obj = elem.as_object()?;
                let typ = obj.get("type")?.as_i64()?;
                let data = obj.get("data")?.as_str()?;
                if typ == 1 {
                    data.parse::<IpAddr>().ok()
                } else {
                    None
                }
            })
            .collect()
    }
}

impl Resolver for ResilientResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ResolvedSocketAddrs, UreqError> {
        let Some(scheme) = uri.scheme() else {
            return DefaultResolver::default().resolve(uri, config, timeout);
        };
        let Some(authority) = uri.authority() else {
            return DefaultResolver::default().resolve(uri, config, timeout);
        };
        let host = authority.host().to_ascii_lowercase();
        let port = authority
            .port_u16()
            .or_else(|| if scheme.as_str() == "https" { Some(443) } else if scheme.as_str() == "http" { Some(80) } else { None })
            .ok_or(UreqError::HostNotFound)?;

        if let Ok(ip) = host.parse::<IpAddr>() {
            let mut out = self.empty();
            out.push(SocketAddr::new(ip, port));
            return Ok(out);
        }

        let now = Instant::now();
        if let Some((ips, exp)) = self.cache.lock().unwrap().get(&host).cloned() {
            if exp > now && !ips.is_empty() {
                let mut out: ResolvedSocketAddrs = ArrayVec::from_fn(|_| SocketAddr::new(IpAddr::from([0, 0, 0, 0]), 0));
                for ip in ips.into_iter().take(16) {
                    out.push(SocketAddr::new(ip, port));
                }
                return Ok(out);
            }
        }

        // 1. Try system DNS first (preferring IPv4 first)
        let host_port = format!("{host}:{port}");
        let mut system_addrs: Vec<IpAddr> = Vec::new();
        for attempt in 0..2 {
            if let Ok(iter) = host_port.to_socket_addrs() {
                let all: Vec<IpAddr> = iter.map(|sa| sa.ip()).collect();
                if !all.is_empty() {
                    let mut v4: Vec<IpAddr> = all.iter().copied().filter(IpAddr::is_ipv4).collect();
                    let v6: Vec<IpAddr> = all.iter().copied().filter(IpAddr::is_ipv6).collect();
                    v4.extend(v6);
                    system_addrs = v4;
                    break;
                }
            }
            if attempt == 0 {
                std::thread::sleep(Duration::from_millis(200));
            }
        }

        if !system_addrs.is_empty() {
            self.cache
                .lock()
                .unwrap()
                .insert(host, (system_addrs.clone(), now + DNS_TTL));
            let mut out = self.empty();
            for ip in system_addrs.into_iter().take(16) {
                out.push(SocketAddr::new(ip, port));
            }
            return Ok(out);
        }

        // 2. DoH fallback via literal IP (Cloudflare / Google)
        for endpoint in [
            "https://1.1.1.1/dns-query",
            "https://8.8.8.8/resolve",
        ] {
            let ips = self.query_doh_a(&host, endpoint);
            if !ips.is_empty() {
                self.cache
                    .lock()
                    .unwrap()
                    .insert(host, (ips.clone(), now + DNS_TTL));
                let mut out = self.empty();
                for ip in ips.into_iter().take(16) {
                    out.push(SocketAddr::new(ip, port));
                }
                return Ok(out);
            }
        }

        Err(UreqError::HostNotFound)
    }
}

#[derive(Clone)]
pub struct LssApiClient {
    agent: Agent,
    fast_agent: Agent,
    pub api_base_url: String,
    pub web_base_url: String,
}

impl LssApiClient {
    pub fn new_default() -> Self {
        Self::with_bases(DEFAULT_API_BASE.to_string(), DEFAULT_WEB_BASE.to_string())
    }

    pub fn with_bases(api_base_url: String, web_base_url: String) -> Self {
        let resolver = Arc::new(ResilientResolver::default());
        let sys_proxy = Proxy::try_from_env();

        let cfg = Config::builder()
            .http_status_as_error(false)
            .proxy(sys_proxy.clone())
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(25)))
            .timeout_recv_body(Some(Duration::from_secs(25)))
            .timeout_global(Some(Duration::from_secs(35)))
            .build();
        let agent = Agent::with_parts(cfg, DefaultConnector::default(), SharedResolver(resolver.clone()));

        let fast_cfg = Config::builder()
            .http_status_as_error(false)
            .proxy(sys_proxy)
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_recv_response(Some(Duration::from_secs(5)))
            .timeout_recv_body(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(6)))
            .build();
        let fast_agent =
            Agent::with_parts(fast_cfg, DefaultConnector::default(), SharedResolver(resolver));

        Self {
            agent,
            fast_agent,
            api_base_url,
            web_base_url,
        }
    }

    pub fn get_api(&self, path_with_query: &str, jwt: Option<&str>) -> Result<String, ApiClientError> {
        self.execute_json("GET", &format!("{}{}", self.api_base_url, path_with_query), None, jwt)
    }

    pub fn get_api_fast(
        &self,
        path_with_query: &str,
        jwt: Option<&str>,
    ) -> Result<String, ApiClientError> {
        let url = format!("{}{}", self.api_base_url, path_with_query);
        let mut req = self.fast_agent.get(&url).header("Accept", "application/json");
        if let Some(tok) = jwt.filter(|s| !s.trim().is_empty()) {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let mut resp = req
            .call()
            .map_err(|e| ApiClientError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .with_config()
            .limit(30 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| ApiClientError::Transport(e.to_string()))?;
        if status >= 400 {
            return Err(ApiClientError::Http {
                status,
                body: text.chars().take(500).collect(),
            });
        }
        Ok(text)
    }

    pub fn patch_api(
        &self,
        path_with_query: &str,
        body_json: &str,
        jwt: &str,
    ) -> Result<String, ApiClientError> {
        self.execute_json(
            "PATCH",
            &format!("{}{}", self.api_base_url, path_with_query),
            Some(body_json),
            Some(jwt),
        )
    }

    pub fn post_api(
        &self,
        path_with_query: &str,
        body_json: &str,
        jwt: &str,
    ) -> Result<String, ApiClientError> {
        self.execute_json(
            "POST",
            &format!("{}{}", self.api_base_url, path_with_query),
            Some(body_json),
            Some(jwt),
        )
    }

    pub fn get_web_bytes(&self, path_or_url: &str) -> Result<Vec<u8>, ApiClientError> {
        let url = if path_or_url.starts_with("http") {
            path_or_url.to_string()
        } else {
            format!("{}{}", self.web_base_url, path_or_url)
        };
        self.download_bytes(&url)
    }

    pub fn get_web_text(&self, path_or_url: &str) -> Result<String, ApiClientError> {
        let bytes = self.get_web_bytes(path_or_url)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn download_bytes(&self, full_url: &str) -> Result<Vec<u8>, ApiClientError> {
        execute_with_retry(|| {
            let mut resp = self
                .agent
                .get(full_url)
                .call()
                .map_err(|e| ApiClientError::Transport(e.to_string()))?;
            let status = resp.status().as_u16();
            let bytes = resp
                .body_mut()
                .with_config()
                .limit(30 * 1024 * 1024)
                .read_to_vec()
                .map_err(|e| ApiClientError::Transport(e.to_string()))?;
            if status >= 400 {
                let preview = String::from_utf8_lossy(&bytes).chars().take(300).collect();
                return Err(ApiClientError::Http {
                    status,
                    body: preview,
                });
            }
            Ok(bytes)
        })
    }

    fn execute_json(
        &self,
        method: &str,
        url: &str,
        body_json: Option<&str>,
        jwt: Option<&str>,
    ) -> Result<String, ApiClientError> {
        let request = || {
            let auth_header = jwt
                .filter(|s| !s.trim().is_empty())
                .map(|t| format!("Bearer {t}"));
            let mut resp = match method {
                "GET" => {
                    let mut r = self.agent.get(url).header("Accept", "application/json");
                    if let Some(ref a) = auth_header {
                        r = r.header("Authorization", a);
                    }
                    r.call()
                }
                "DELETE" => {
                    let mut r = self.agent.delete(url).header("Accept", "application/json");
                    if let Some(ref a) = auth_header {
                        r = r.header("Authorization", a);
                    }
                    r.call()
                }
                "PATCH" => {
                    let mut r = self
                        .agent
                        .patch(url)
                        .header("Accept", "application/json")
                        .header("Content-Type", "application/json; charset=utf-8");
                    if let Some(ref a) = auth_header {
                        r = r.header("Authorization", a);
                    }
                    r.send(body_json.unwrap_or("{}"))
                }
                "POST" => {
                    let mut r = self
                        .agent
                        .post(url)
                        .header("Accept", "application/json")
                        .header("Content-Type", "application/json; charset=utf-8");
                    if let Some(ref a) = auth_header {
                        r = r.header("Authorization", a);
                    }
                    r.send(body_json.unwrap_or("{}"))
                }
                _ => {
                    let mut r = self.agent.get(url).header("Accept", "application/json");
                    if let Some(ref a) = auth_header {
                        r = r.header("Authorization", a);
                    }
                    r.call()
                }
            }
            .map_err(|e| ApiClientError::Transport(e.to_string()))?;

            let status = resp.status().as_u16();
            let text = resp
                .body_mut()
                .with_config()
                .limit(30 * 1024 * 1024)
                .read_to_string()
                .map_err(|e| ApiClientError::Transport(e.to_string()))?;

            if !(200..300).contains(&status) {
                return Err(ApiClientError::Http {
                    status,
                    body: text.chars().take(500).collect(),
                });
            }
            Ok(text)
        };
        // A lost response to a mutation must not replay it.
        if method == "GET" { execute_with_retry(request) } else { request() }
    }
}

#[derive(Debug, Clone)]
struct SharedResolver(Arc<ResilientResolver>);

impl Resolver for SharedResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ResolvedSocketAddrs, UreqError> {
        self.0.resolve(uri, config, timeout)
    }
}

fn execute_with_retry<T>(mut f: impl FnMut() -> Result<T, ApiClientError>) -> Result<T, ApiClientError> {
    let delays_ms = [500u64, 1200u64];
    for attempt in 0..=delays_ms.len() {
        match f() {
            Ok(val) => return Ok(val),
            Err(err @ ApiClientError::Http { .. }) => return Err(err),
            Err(err) => {
                if attempt < delays_ms.len() {
                    std::thread::sleep(Duration::from_millis(delays_ms[attempt]));
                } else {
                    return Err(err);
                }
            }
        }
    }
    Err(ApiClientError::Transport("Request failed".to_string()))
}
