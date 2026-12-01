//! 真实换码：loginBuffer → 短时效 code。
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter("mmtls=debug,info").init();

    let creds: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string("/tmp/creds.json")?)?;
    let login_buffer = creds["loginBuffer"].as_str().unwrap_or_default();
    println!("loginBuffer: {} 字符", login_buffer.len());

    println!("开始换码（可能需要几秒）...");
    match tokio::time::timeout(
        std::time::Duration::from_secs(90),
        qqfarm_login::mmtls::issue_farm_code(login_buffer, "1112386029"),
    ).await {
        Ok(Ok(result)) => {
            println!("★ 换码成功！");
            println!("  code 长度: {}", result.code.len());
            println!("  code 前 20: {}", &result.code[..result.code.len().min(20)]);
            println!("  uin: {}", result.uin);
        }
        Ok(Err(e)) => println!("换码失败: {e:#}"),
        Err(_) => println!("超时（90 秒）"),
    }
    Ok(())
}
