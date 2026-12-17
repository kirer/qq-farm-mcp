use super::*;

/// 后台校时：定期访问官方探测端点，用响应头 Date 校准偏移。
pub async fn spawn_time_sync(offset: Arc<AtomicI64>, interval: std::time::Duration) {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            warn!(target: "tsdk", "校时客户端创建失败: {error}");
            return;
        }
    };
    let mut ticker = tokio::time::interval(interval);
    loop {
        ticker.tick().await;
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        match client
            .get("https://api.anticheatexpert.com/test")
            .send()
            .await
        {
            Ok(response) => {
                let finished = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(started);
                let midpoint = started + (finished.saturating_sub(started)) / 2;
                if let Some(date) = response
                    .headers()
                    .get(reqwest::header::DATE)
                    .and_then(|value| value.to_str().ok())
                {
                    if let Ok(server_time) = httpdate_to_millis(date) {
                        let delta = server_time - midpoint;
                        // 超过 10 分钟视为异常，不采信。
                        if delta.abs() < 10 * 60 * 1000 {
                            offset.store(delta, Ordering::Relaxed);
                            debug!(target: "tsdk", "服务器时间偏移已校准: {delta} ms");
                        }
                    }
                }
            }
            Err(error) => debug!(target: "tsdk", "校时请求失败: {error}"),
        }
    }
}

/// 解析 HTTP Date 头为 Unix 毫秒。仅支持 RFC 1123 格式。
pub(super) fn httpdate_to_millis(value: &str) -> Result<i64> {
    // 形如 "Sun, 01 Dec 2026 09:00:00 GMT"
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.len() < 6 {
        bail!("无法解析 HTTP Date: {value}");
    }
    let day: i64 = parts[1].parse().context("解析日失败")?;
    let month = MONTHS
        .iter()
        .position(|&name| name == parts[2])
        .ok_or_else(|| anyhow!("未知月份: {}", parts[2]))? as i64
        + 1;
    let year: i64 = parts[3].parse().context("解析年失败")?;
    let time: Vec<&str> = parts[4].split(':').collect();
    if time.len() != 3 {
        bail!("无法解析时间: {}", parts[4]);
    }
    let hour: i64 = time[0].parse().context("解析时失败")?;
    let minute: i64 = time[1].parse().context("解析分失败")?;
    let second: i64 = time[2].parse().context("解析秒失败")?;
    if !(1970..=2100).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        bail!("HTTP Date 字段越界: {value}");
    }

    // 公历转 Unix 天数（Howard Hinnant 算法）。
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Ok(((days * 86_400) + hour * 3600 + minute * 60 + second) * 1000)
}
