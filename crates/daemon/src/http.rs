//! HTTP/1.1 传输层。只负责分帧、大小限制、超时及响应编码。
use anyhow::Result;
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 请求上限，防止超大 body 打爆内存。
const MAX_BODY: usize = 1024 * 1024;

/// 读请求超时（防止慢连接或半开连接永久挂起）。
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 写响应超时。
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum HttpResponse {
    Json(u16, Value),
    Empty(u16),
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub authorization: String,
    pub body: Vec<u8>,
}
pub async fn read<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> Result<Request> {
    let (method, path, authorization, body) =
        tokio::time::timeout(READ_TIMEOUT, read_request(stream))
            .await
            .map_err(|_| anyhow::anyhow!("读取 HTTP 请求超时"))??;
    Ok(Request {
        method,
        path,
        authorization,
        body,
    })
}

/// 读一个 HTTP 请求（同时支持 `Content-Length` 与 `Transfer-Encoding: chunked`）。
async fn read_request<S>(stream: &mut S) -> Result<(String, String, String, Vec<u8>)>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    // 先读到请求头结束
    let header_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            anyhow::bail!("连接过早关闭");
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_header_end(&buffer) {
            anyhow::ensure!(position <= MAX_BODY, "请求头过大");
            break position;
        }
        if buffer.len() > MAX_BODY {
            anyhow::bail!("请求头过大");
        }
    };

    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = header_text.lines();
    let request_line = lines.next().ok_or_else(|| anyhow::anyhow!("缺少请求行"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut authorization = String::new();
    anyhow::ensure!(!method.is_empty() && !path.is_empty(), "请求行不完整");
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if key == "authorization" {
                authorization = value.to_string();
            } else if key == "content-length" {
                anyhow::ensure!(
                    value.bytes().all(|b| b.is_ascii_digit()),
                    "非法 Content-Length"
                );
                let len = value.parse::<usize>()?;
                anyhow::ensure!(length.is_none_or(|n| n == len), "Content-Length 冲突");
                length = Some(len);
            } else if key == "transfer-encoding" {
                anyhow::ensure!(
                    !chunked && value.eq_ignore_ascii_case("chunked"),
                    "不支持的 Transfer-Encoding"
                );
                chunked = true;
            }
        }
    }

    anyhow::ensure!(!(chunked && length.is_some()), "请求体长度冲突");
    let content_length = length.unwrap_or_default();
    let body_start = header_end + 4;
    let mut raw_body = buffer[body_start..].to_vec();

    let body = if chunked {
        read_chunked_body(stream, &mut raw_body).await?
    } else {
        if content_length > MAX_BODY {
            anyhow::bail!("请求体过大");
        }
        while raw_body.len() < content_length {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                anyhow::bail!("请求体截断");
            }
            raw_body.extend_from_slice(&chunk[..read]);
            if raw_body.len() > MAX_BODY + chunk.len() {
                anyhow::bail!("请求体过大");
            }
        }
        raw_body.truncate(content_length);
        raw_body
    };

    Ok((method, path, authorization, body))
}

async fn read_chunked_body<S>(stream: &mut S, raw: &mut Vec<u8>) -> Result<Vec<u8>>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut buf = [0u8; 4096];

    loop {
        // 读 chunk 长度行
        let line_end = loop {
            if let Some(pos) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + pos;
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                anyhow::bail!("chunked 请求体提前结束");
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.len().saturating_sub(cursor) > MAX_BODY {
                anyhow::bail!("chunked 请求体过大");
            }
        };

        let size_line = String::from_utf8_lossy(&raw[cursor..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        anyhow::ensure!(
            size_hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "非法 chunked 长度"
        );
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| anyhow::anyhow!("非法 chunked 长度: {size_hex}"))?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            // 尾部可以有 trailer，最后必须以空行结束。
            loop {
                let rest = &raw[cursor..];
                if rest.starts_with(b"\r\n") || find_header_end(rest).is_some() {
                    return Ok(out);
                }
                anyhow::ensure!(rest.len() <= MAX_BODY, "chunked 尾部过大");
                let n = stream.read(&mut buf).await?;
                anyhow::ensure!(n > 0, "chunked 尾部截断");
                raw.extend_from_slice(&buf[..n]);
            }
        }
        if out.len().saturating_add(chunk_size) > MAX_BODY {
            anyhow::bail!("chunked 请求体过大");
        }

        // 读满 chunk 数据 + 尾部 CRLF
        let needed = cursor
            .checked_add(chunk_size)
            .and_then(|v| v.checked_add(2))
            .ok_or_else(|| anyhow::anyhow!("chunked 偏移溢出"))?;
        while raw.len() < needed {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                anyhow::bail!("chunked 数据截断");
            }
            raw.extend_from_slice(&buf[..n]);
        }
        anyhow::ensure!(&raw[needed - 2..needed] == b"\r\n", "chunked 分隔符错误");
        out.extend_from_slice(&raw[cursor..cursor + chunk_size]);
        cursor += chunk_size + 2;

        // 释放已消费缓冲，防止累积
        if cursor > 8192 {
            raw.drain(0..cursor);
            cursor = 0;
        }
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

pub async fn respond(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    resp: HttpResponse,
) -> Result<()> {
    let response = match resp {
        HttpResponse::Json(status, body) => {
            let text = serde_json::to_string(&body)?;
            let reason = status_reason(status);
            format!(
                "HTTP/1.1 {status} {reason}\r\n\
                 Content-Type: application/json; charset=utf-8\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n{}",
                text.len(),
                text
            )
        }
        HttpResponse::Empty(status) => {
            let reason = status_reason(status);
            format!(
                "HTTP/1.1 {status} {reason}\r\n\
                 Content-Length: 0\r\n\
                 Connection: close\r\n\
                 \r\n"
            )
        }
    };
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("写入 HTTP 响应超时"))??;
    Ok(())
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_header_terminator() {
        assert_eq!(find_header_end(b"GET / HTTP/1.1\r\n\r\nbody"), Some(14));
        assert_eq!(find_header_end(b"incomplete"), None);
    }

    #[tokio::test]
    async fn reads_chunked_request_body() {
        // 使用内存双工流，避免单测在受限沙箱中绑定本地端口。
        let raw = b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"a\":1,\r\n6\r\n\"b\":2}\r\n0\r\n\r\n";
        let (mut server, mut client) = tokio::io::duplex(1024);
        client.write_all(raw).await.unwrap();
        client.shutdown().await.unwrap();
        let (method, path, auth, body) = read_request(&mut server).await.unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/mcp");
        assert_eq!(auth, "Bearer tok");
        assert_eq!(body, br#"{"a":1,"b":2}"#);
    }

    #[tokio::test]
    async fn fixed_length_rejects_truncation_and_ambiguous_framing() {
        for header in [
            "Content-Length: 4",
            "Content-Length: -2",
            "Content-Length: 1048577",
            "Content-Length: 2\r\nContent-Length: 3",
            "Content-Length: 0\r\nTransfer-Encoding: chunked",
        ] {
            let text = format!("POST / HTTP/1.1\r\n{header}\r\n\r\nabc");
            assert!(read(&mut text.as_bytes()).await.is_err());
        }
        let mut raw = &b"POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcdef"[..];
        assert_eq!(read(&mut raw).await.unwrap().body, b"abc");
    }
    #[tokio::test]
    async fn chunked_rejects_invalid_lengths_delimiters_and_truncation() {
        for body in [
            "G\r\n",
            "100001\r\n",
            "ffffffffffffffff\r\n",
            "3\r\nab",
            "1\r\naXX0\r\n\r\n",
            "0\r\n",
            "1\r\nx\r\n",
        ] {
            assert!(read_chunked_body(&mut body.as_bytes(), &mut Vec::new())
                .await
                .is_err());
        }
    }
    #[tokio::test]
    async fn chunked_fragmentation_extensions_and_trailers() {
        let (mut tx, mut rx) = tokio::io::duplex(1);
        let write = async move {
            tx.write_all(b"2;key=x\r\nab\r\n1\r\nz\r\n0\r\nX-End: true\r\n\r\n")
                .await
                .unwrap();
        };
        let read = async move { read_chunked_body(&mut rx, &mut Vec::new()).await.unwrap() };
        assert_eq!(tokio::join!(write, read).1, b"abz");
    }
    #[tokio::test]
    async fn response_length_is_in_bytes_and_accepted_is_empty() {
        let mut out = vec![];
        respond(&mut out, HttpResponse::Json(200, Value::from("测")))
            .await
            .unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .ends_with("Content-Length: 5\r\nConnection: close\r\n\r\n\"测\""));
        let mut out = vec![];
        respond(&mut out, HttpResponse::Empty(202)).await.unwrap();
        assert_eq!(
            out,
            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
}
