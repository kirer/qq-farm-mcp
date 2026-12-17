use super::*;

#[derive(Debug, Clone)]
struct StoredCookie {
    value: String,
    domain: Option<String>,
    secure: bool,
}

/// 域名感知的极简 Cookie 罐。微信/QQ 链路保持会话 cookie 连续，同时隔离不同主机并避免明文泄露 Secure cookie。
#[derive(Default, Clone)]
pub struct CookieJar {
    inner: std::sync::Arc<Mutex<HashMap<String, StoredCookie>>>,
}

impl std::fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieJar")
            .field("count", &self.inner.lock().len())
            .finish()
    }
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.inner.lock().get(name).map(|c| c.value.clone())
    }

    pub fn require(&self, name: &str) -> Result<String> {
        self.get(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("登录会话缺少 cookie: {name}"))
    }

    pub fn insert(&self, name: String, value: String) {
        self.inner.lock().insert(
            name,
            StoredCookie {
                value,
                domain: None,
                secure: false,
            },
        );
    }

    pub(super) fn header(&self) -> Option<String> {
        self.header_for_url(None)
    }

    fn header_for_url(&self, url: Option<&str>) -> Option<String> {
        let parsed = url.and_then(|u| reqwest::Url::parse(u).ok());
        let req_host = parsed
            .as_ref()
            .and_then(|u| u.host_str())
            .map(|h| h.to_ascii_lowercase());
        let is_https = parsed
            .as_ref()
            .is_none_or(|u| u.scheme().eq_ignore_ascii_case("https"));

        let jar = self.inner.lock();
        let pairs: Vec<String> = jar
            .iter()
            .filter(|(_, cookie)| {
                if cookie.secure && !is_https {
                    return false;
                }
                match (&cookie.domain, &req_host) {
                    (Some(domain), Some(host)) => {
                        host == domain || host.ends_with(&format!(".{domain}"))
                    }
                    _ => true,
                }
            })
            .map(|(name, cookie)| format!("{name}={}", cookie.value))
            .collect();
        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }

    /// 从响应的 Set-Cookie 头里吸收 cookie（兼容无 URL 的旧调用与带来源 URL 的作用域校验）。
    pub(super) fn absorb(&self, headers: &reqwest::header::HeaderMap) {
        self.absorb_for_url(headers, None);
    }

    fn absorb_for_url(&self, headers: &reqwest::header::HeaderMap, source_url: Option<&str>) {
        let source_host = source_url
            .and_then(|u| reqwest::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));

        for value in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            let mut attrs = text.split(';');
            let pair = attrs.next().unwrap_or("").trim();
            let Some((name, val)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let mut domain: Option<String> = None;
            let mut secure = false;
            let mut expired = false;
            for attr in attrs {
                let attr = attr.trim();
                if attr.eq_ignore_ascii_case("secure") {
                    secure = true;
                } else if let Some((k, v)) = attr.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("domain") {
                        let d = v.trim_start_matches('.').to_ascii_lowercase();
                        if !d.is_empty() {
                            domain = Some(d);
                        }
                    } else if k.eq_ignore_ascii_case("max-age")
                        && v.parse::<i64>().is_ok_and(|n| n <= 0)
                    {
                        expired = true;
                    }
                }
            }
            if expired {
                self.inner.lock().remove(name);
                continue;
            }
            let effective_domain = domain.or_else(|| source_host.clone());
            self.inner.lock().insert(
                name.to_string(),
                StoredCookie {
                    value: val.to_string(),
                    domain: effective_domain,
                    secure,
                },
            );
        }
    }
}

fn shared_client() -> Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    match CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(CHROME_UA)
            .timeout(Duration::from_secs(35))
            .cookie_store(false)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))
    }) {
        Ok(c) => Ok(c.clone()),
        Err(msg) => bail!("{msg}"),
    }
}

pub(super) fn client() -> Result<reqwest::Client> {
    shared_client()
}

/// 剥离 URL query/fragment 用于安全错误日志，避免泄漏登录码等敏感查询参数。
fn redact_url(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or(url).to_string()
}

fn same_origin(left: &str, right: &str) -> bool {
    let (Ok(a), Ok(b)) = (reqwest::Url::parse(left), reqwest::Url::parse(right)) else {
        return false;
    };
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("authorization")
        || name.to_ascii_lowercase().starts_with("ual-access-")
}

/// 带 cookie 的 GET，手动跟随重定向。
pub(super) async fn get_with_cookies(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
    let mut current = url.to_string();
    for _ in 0..=5 {
        let mut request = client.get(&current);
        if let Some(cookie) = jar.header_for_url(Some(&current)) {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("GET {} 失败", redact_url(&current)))?;
        jar.absorb_for_url(response.headers(), Some(&current));
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(next) = location.filter(|_| (300..400).contains(&status)) {
            current = resolve_url(&current, &next)?;
            continue;
        }
        let headers = response.headers().clone();
        let body = response.bytes().await?.to_vec();
        return Ok((status, body, headers));
    }
    bail!("重定向次数过多: {}", redact_url(url))
}

/// 带 cookie 和额外请求头的 GET，手动跟随重定向（跨源重定向自动剥离敏感头）。
pub(super) async fn get_with_headers(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
    headers: &[(&str, String)],
) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
    let mut current = url.to_string();
    for _ in 0..=5 {
        let cross_origin = !same_origin(url, &current);
        let mut request = client.get(&current);
        for (name, value) in headers {
            if cross_origin && is_sensitive_header(name) {
                continue;
            }
            request = request.header(*name, value);
        }
        if let Some(cookie) = jar.header_for_url(Some(&current)) {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("GET {} 失败", redact_url(&current)))?;
        jar.absorb_for_url(response.headers(), Some(&current));
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let Some(location) = location.filter(|_| (300..400).contains(&status)) else {
            let headers = response.headers().clone();
            let body = response.bytes().await?.to_vec();
            return Ok((status, body, headers));
        };
        current = resolve_url(&current, &location)?;
    }
    bail!("重定向次数过多: {}", redact_url(url))
}

/// 带 cookie 的 POST，手动跟随重定向（跨源重定向自动剥离敏感头，禁止 HTTPS→HTTP 降级）。
pub(super) async fn post_with_cookies(
    client: &reqwest::Client,
    jar: &CookieJar,
    url: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
    let mut current = url.to_string();
    let mut method = reqwest::Method::POST;
    let mut payload: Option<String> = Some(body.to_string());
    let explicit_cookie = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
    for _ in 0..=5 {
        let cross_origin = !same_origin(url, &current);
        let mut request = if method == reqwest::Method::GET {
            client.get(&current)
        } else {
            client.post(&current)
        };
        for (name, value) in headers {
            if cross_origin && is_sensitive_header(name) {
                continue;
            }
            request = request.header(*name, value);
        }
        if !explicit_cookie || cross_origin {
            if let Some(cookie) = jar.header_for_url(Some(&current)) {
                request = request.header(reqwest::header::COOKIE, cookie);
            }
        }
        if let Some(body) = &payload {
            request = request.body(body.clone());
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("{method} {} 失败", redact_url(&current)))?;
        jar.absorb_for_url(response.headers(), Some(&current));
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let Some(location) = location.filter(|_| (300..400).contains(&status)) else {
            let headers = response.headers().clone();
            let body = response.bytes().await?.to_vec();
            return Ok((status, body, headers));
        };
        current = resolve_url(&current, &location)?;
        if status == 303 || ((status == 301 || status == 302) && method == reqwest::Method::POST) {
            method = reqwest::Method::GET;
            payload = None;
        }
    }
    bail!("重定向次数过多: {}", redact_url(url))
}

fn resolve_url(base: &str, location: &str) -> Result<String> {
    let base_url = reqwest::Url::parse(base).context("解析基础 URL 失败")?;
    let next = base_url
        .join(location)
        .with_context(|| format!("解析重定向地址失败: {location}"))?;
    if !matches!(next.scheme(), "https" | "http") {
        bail!("拒绝重定向到非 HTTP(S) 协议: {}", next.scheme());
    }
    if base_url.scheme() == "https" && next.scheme() == "http" {
        bail!("拒绝从 HTTPS 降级重定向到 HTTP");
    }
    Ok(next.to_string())
}

pub(super) fn validate_cookie_value(label: &str, value: &str) -> Result<()> {
    if value.contains(';') || value.chars().any(|c| c.is_control()) {
        bail!("{label} 包含非法 Cookie 字符");
    }
    Ok(())
}
