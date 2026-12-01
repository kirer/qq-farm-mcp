//! 常驻服务的 HTTP 客户端
//!
//! 手写 HTTP/1.1，只发 JSON。不引 reqwest 是为了让 MCP 这个薄客户端
//! 保持极小的依赖和秒级启动——它只做转发，不需要完整的 HTTP 栈。

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// 请求超时。
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Clone)]
pub struct DaemonClient {
    host: String,
    port: u16,
    token: String,
}

impl DaemonClient {
    pub fn new(endpoint: String, token: String) -> Self {
        let (host, port) = parse_endpoint(&endpoint);
        Self { host, port, token }
    }

    pub async fn health(&self) -> Result<bool> {
        let response = self.request("GET", "/health", None).await?;
        Ok(response.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.request("GET", path, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request("POST", path, Some(body)).await
    }

    async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let payload = body
            .map(|value| serde_json::to_string(value))
            .transpose()?
            .unwrap_or_default();

        let mut request = format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: {}:{}\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n",
            self.host,
            self.port,
            self.token,
            payload.len()
        );
        request.push_str(&payload);

        let mut stream = tokio::time::timeout(
            TIMEOUT,
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("连接常驻服务超时（{}:{}）", self.host, self.port))?
        .with_context(|| {
            format!(
                "连不上常驻服务 {}:{}；请先启动 qqfarm-daemon",
                self.host, self.port
            )
        })?;

        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;

        let mut response = Vec::new();
        tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut response))
            .await
            .map_err(|_| anyhow::anyhow!("等待常驻服务响应超时"))??;

        parse_response(&response)
    }
}

/// 解析 HTTP 响应。
fn parse_response(raw: &[u8]) -> Result<Value> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("常驻服务返回了非法响应"))?;

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let status: u16 = header_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);

    let body = &raw[header_end + 4..];
    let value: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body)
            .with_context(|| format!("解析响应失败: {}", String::from_utf8_lossy(body)))?
    };

    if status == 401 {
        anyhow::bail!("控制令牌无效；检查 QQFARM_TOKEN 是否与常驻服务一致");
    }
    if !(200..300).contains(&status) {
        let message = value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("未知错误");
        anyhow::bail!("{message}");
    }
    Ok(value)
}

/// 从 `http://host:port` 里拆出主机和端口。
fn parse_endpoint(endpoint: &str) -> (String, u16) {
    let stripped = endpoint
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    match stripped.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port.parse().unwrap_or(9527),
        ),
        None => (stripped.to_string(), 9527),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_endpoint_variants() {
        assert_eq!(parse_endpoint("http://127.0.0.1:9527"), ("127.0.0.1".into(), 9527));
        assert_eq!(parse_endpoint("127.0.0.1:8080"), ("127.0.0.1".into(), 8080));
        assert_eq!(parse_endpoint("http://localhost:9527/"), ("localhost".into(), 9527));
        assert_eq!(parse_endpoint("localhost"), ("localhost".into(), 9527));
    }

    #[test]
    fn parse_response_extracts_json() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        let value = parse_response(raw).unwrap();
        assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn parse_response_rejects_unauthorized() {
        let raw = "HTTP/1.1 401 Unauthorized\r\n\r\n{\"error\":\"令牌无效\"}".as_bytes();
        let error = parse_response(raw).unwrap_err().to_string();
        assert!(error.contains("令牌"), "实际: {error}");
    }

    #[test]
    fn parse_response_surfaces_server_error() {
        let raw = "HTTP/1.1 400 Bad Request\r\n\r\n{\"error\":\"缺少参数\"}".as_bytes();
        let error = parse_response(raw).unwrap_err().to_string();
        assert_eq!(error, "缺少参数");
    }

    #[test]
    fn parse_response_handles_empty_body() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap(), Value::Null);
    }
}
