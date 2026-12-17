use super::*;

// ==================== 微信扫码 ====================

pub(super) struct QrRegistration {
    pub(super) active: tokio::sync::watch::Receiver<bool>,
    pub(super) cancel: tokio_util::sync::CancellationToken,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl QrRegistration {
    pub(super) fn check(&self) -> Result<()> {
        if self.task.is_finished() || !*self.active.borrow() {
            bail!("微信扫码连接已断开，请重新获取二维码");
        }
        Ok(())
    }
}

impl Drop for QrRegistration {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// 向应用宝会话注册端点预注册一次性微信扫码会话（16 字节随机 hex `guid`），
/// 对应上游 `core/src/services/wx-login/qr-registration.js`（修复 #89）。
pub(super) async fn register_wx_qr_session(url: &str) -> Result<(String, QrRegistration)> {
    use futures_util::{SinkExt, StreamExt};
    use rand::RngCore;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    let guid = hex::encode(raw);

    let payload = serde_json::json!({ "guid": guid, "type": 2 })
        .to_string()
        .into_bytes();

    let fut = async {
        let (mut stream, _) = tokio_tungstenite::connect_async_with_config(
            url,
            Some(tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
                max_message_size: Some(8192),
                max_frame_size: Some(8192),
                ..Default::default()
            }),
            false,
        )
        .await
        .context("连接微信扫码会话注册服务失败")?;
        stream
            .send(WsMessage::Ping(payload))
            .await
            .context("发送微信扫码会话注册 Ping 失败")?;
        while let Some(frame) = stream.next().await {
            match frame {
                Ok(WsMessage::Pong(_)) => {
                    return Ok(stream);
                }
                Ok(WsMessage::Close(_)) => {
                    bail!("微信扫码会话注册连接提前关闭");
                }
                Ok(_) => continue,
                Err(error) => return Err(error).context("微信扫码会话注册读取失败"),
            }
        }
        bail!("微信扫码会话注册未收到 Pong 响应")
    };

    let mut stream = tokio::time::timeout(Duration::from_secs(12), fut)
        .await
        .map_err(|_| anyhow!("微信扫码会话注册超时，请检查网络后重新获取二维码"))?
        .context("微信扫码会话注册失败，请检查网络后重新获取二维码")?;

    // 首个 Pong 只确认注册。持续读取以响应服务端 Ping，并及时感知断线。
    let (tx, active) = tokio::sync::watch::channel(true);
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                frame = stream.next() => match frame {
                    Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                }
            }
        }
        tx.send_replace(false);
    });
    Ok((
        guid,
        QrRegistration {
            active,
            cancel,
            task,
        },
    ))
}
