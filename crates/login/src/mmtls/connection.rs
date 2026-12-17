use super::*;

// ==================== HTTPDNS ====================

/// 目标地址。
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub ip: std::net::IpAddr,
    pub port: u16,
}

/// 查 HTTPDNS 拿可用目标。失败时回退到内置地址。
pub async fn targets(kind: &str) -> Vec<Target> {
    use std::net::{IpAddr, Ipv4Addr};
    let fallback = if kind == "long" {
        vec![Target {
            ip: IpAddr::V4(Ipv4Addr::new(180, 153, 202, 85)),
            port: 8080,
        }]
    } else {
        vec![Target {
            ip: IpAddr::V4(Ipv4Addr::new(120, 241, 131, 173)),
            port: 80,
        }]
    };

    static HTTPDNS_CLIENT: std::sync::OnceLock<Option<reqwest::Client>> =
        std::sync::OnceLock::new();
    let Some(client) = HTTPDNS_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(6))
                .user_agent("MicroMessenger Client")
                .build()
                .ok()
        })
        .as_ref()
    else {
        return fallback;
    };

    let url = "http://aedns.weixin.qq.com/cgi-bin/default/getdns?clientversion=0&devicetype=Windows&uin=0&format=json";

    let Ok(response) = client.get(url).send().await else {
        return fallback;
    };
    let Ok(payload) = response.json::<serde_json::Value>().await else {
        return fallback;
    };

    let domain_name = if kind == "long" {
        "longcloud.weixin.com"
    } else {
        "shortcloud.weixin.com"
    };
    let protocol_name = if kind == "long" {
        "mmtlsovertcp"
    } else {
        "http"
    };

    let Some(item) = payload
        .get("dns")
        .and_then(|dns| dns.get("domainlist"))
        .and_then(|list| list.as_array())
        .and_then(|list| {
            list.iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(domain_name))
        })
    else {
        return fallback;
    };

    let ports: Vec<u16> = item
        .get("protocollist")
        .and_then(|list| list.as_array())
        .and_then(|list| {
            list.iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(protocol_name))
        })
        .and_then(|entry| entry.get("portlist"))
        .and_then(|list| list.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|value| value.as_u64())
                .map(|value| value as u16)
                .collect()
        })
        .unwrap_or_default();

    // 端口优先级：8080/443/5000 响应快，80 最常挂起
    let ordered: Vec<u16> = [8080u16, 443, 5000, 80]
        .into_iter()
        .filter(|port| ports.contains(port))
        .collect();

    let ips: Vec<std::net::IpAddr> = item
        .get("iplist")
        .and_then(|list| list.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|entry| entry.get("ip").and_then(|v| v.as_str()))
                .filter_map(|value| value.parse().ok())
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    for ip in ips {
        for port in &ordered {
            out.push(Target { ip, port: *port });
        }
    }
    if out.is_empty() {
        fallback
    } else {
        out
    }
}

// ==================== TCP 连接 ====================

use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) struct Conn {
    pub(super) stream: tokio::net::TcpStream,
    pub(super) buffer: Vec<u8>,
    pub(super) offset: usize,
}

impl Conn {
    pub(super) async fn open(target: Target, timeout: std::time::Duration) -> Result<Self> {
        let stream = tokio::time::timeout(
            timeout,
            tokio::net::TcpStream::connect((target.ip, target.port)),
        )
        .await
        .map_err(|_| anyhow!("连接 {}:{} 超时", target.ip, target.port))?
        .with_context(|| format!("连接 {}:{} 失败", target.ip, target.port))?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
            offset: 0,
        })
    }

    pub(super) async fn send(&mut self, data: &[u8]) -> Result<()> {
        let timeout = std::time::Duration::from_secs(10);
        tokio::time::timeout(timeout, async {
            self.stream.write_all(data).await.context("写入失败")?;
            self.stream.flush().await.context("刷新失败")
        })
        .await
        .map_err(|_| anyhow!("写入超时"))?
    }

    /// 读一条记录（5 字节头 + body）。
    pub(super) async fn take(&mut self, timeout: std::time::Duration) -> Result<(u8, Vec<u8>)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // 缓冲区里有完整记录就直接返回
            if self.buffer.len() - self.offset >= 5 {
                let length = u16::from_be_bytes([
                    self.buffer[self.offset + 3],
                    self.buffer[self.offset + 4],
                ]) as usize;
                if self.buffer.len() - self.offset >= length + 5 {
                    let record_type = self.buffer[self.offset];
                    let body = self.buffer[self.offset + 5..self.offset + 5 + length].to_vec();
                    self.offset += 5 + length;
                    return Ok((record_type, body));
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("读取超时");
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => bail!("连接被关闭"),
                Ok(Ok(n)) => {
                    // 压缩已消费部分，避免无限增长
                    if self.offset > 0 {
                        self.buffer.drain(0..self.offset);
                        self.offset = 0;
                    }
                    self.buffer.extend_from_slice(&chunk[..n]);
                }
                Ok(Err(error)) => bail!("读取失败: {error}"),
                Err(_) => bail!("读取超时"),
            }
        }
    }

    /// 读原始字节直到超时、上限或连接结束。
    pub(super) async fn read_until_idle(&mut self, timeout: std::time::Duration) -> Vec<u8> {
        const MAX_IDLE_BYTES: usize = 2 * 1024 * 1024;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.buffer.len() >= MAX_IDLE_BYTES {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    let take = n.min(MAX_IDLE_BYTES - self.buffer.len());
                    self.buffer.extend_from_slice(&chunk[..take]);
                }
                _ => break,
            }
        }
        std::mem::take(&mut self.buffer)
    }
}
