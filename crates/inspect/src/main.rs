use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use qqfarm_inspect::analyzer::{analyze_bundle, AnalyzeOptions, PlatformMode};
use qqfarm_inspect::input::{
    load_base64, load_bytes, load_hex, load_path, parse_ws_url, CaptureBundle,
};

fn usage() -> &'static str {
    "\
qqfarm-inspect — QQ 农场 Reqable 抓包协议分析与审计工具

用法:
  qqfarm-inspect <path|-> [选项]
  qqfarm-inspect --url <wss://...> [选项]
  qqfarm-inspect --base64 <B64> [选项]
  qqfarm-inspect --hex <HEX> [选项]

输入源（任选其一）:
  <path>                HAR 文件、Reqable MCP JSON、单帧 .bin 文件或 .bin 帧目录
  -                     从标准输入读取 HAR / Reqable JSON 或原始二进制帧
  --url <URL>           解析 WebSocket 握手 URL，提取 ver/platform/os 并检查版本漂移
  --base64 <B64>        解析单帧 Base64 编码的 WebSocket 二进制帧
  --hex <HEX>           解析单帧 Hex 编码的 WebSocket 二进制帧

选项:
  --platform <mode>     TSDK 解密平台：auto（默认，按握手 URL 自动识别）| wx | qq
  --wasm <path>         指定自定义 TSDK WASM 路径（默认自动查找 crates/tsdk/assets/）
  --no-decrypt          不对 Request 帧执行 TSDK 解密
  --service <substr>    仅输出服务名或推送类型包含该子串的帧
  --method <substr>     仅输出方法名或推送类型包含该子串的帧
  --direction <dir>     按方向过滤：send | receive | notify
  --only-issues         仅输出存在审计告警的帧
  --shape               附带紧凑 protobuf 线形状（字段号、线型、频次、字节长度）
  --audit               审计模式：发现版本漂移/未登记 RPC/未知推送/未知字段/线型不匹配时退出码为 2
  --pretty              输出单个格式化 JSON 报告（默认按行输出 JSON Lines，汇总写 stderr）
  --show-sensitive      显示敏感字段（code/openID/auth_token/cookie/token），默认脱敏
  -h, --help            显示帮助
"
}

enum InputSpec {
    Path(PathBuf),
    Stdin,
    Url(String),
    Base64(String),
    Hex(String),
}

fn run() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let mut input: Option<InputSpec> = None;
    let mut opts = AnalyzeOptions::default();
    let mut audit_mode = false;
    let mut pretty = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return Ok(ExitCode::SUCCESS);
            }
            "--url" => {
                let v = args.next().context("--url 缺少参数")?;
                input = Some(InputSpec::Url(v));
            }
            "--base64" => {
                let v = args.next().context("--base64 缺少参数")?;
                input = Some(InputSpec::Base64(v));
            }
            "--hex" => {
                let v = args.next().context("--hex 缺少参数")?;
                input = Some(InputSpec::Hex(v));
            }
            "--platform" => {
                let v = args.next().context("--platform 缺少参数")?;
                opts.platform = PlatformMode::parse(&v)
                    .with_context(|| format!("无效 --platform 值: {v}（可选 auto|wx|qq）"))?;
            }
            "--wasm" => {
                let v = args.next().context("--wasm 缺少参数")?;
                opts.wasm_override = Some(PathBuf::from(v));
            }
            "--no-decrypt" => opts.decrypt_requests = false,
            "--service" => opts.service_filter = Some(args.next().context("--service 缺少参数")?),
            "--method" => opts.method_filter = Some(args.next().context("--method 缺少参数")?),
            "--direction" => {
                opts.direction_filter = Some(args.next().context("--direction 缺少参数")?)
            }
            "--only-issues" => opts.only_issues = true,
            "--shape" => opts.include_shape = true,
            "--audit" => audit_mode = true,
            "--pretty" => pretty = true,
            "--show-sensitive" => opts.show_sensitive = true,
            "-" => input = Some(InputSpec::Stdin),
            other if other.starts_with('-') => {
                bail!("未知选项: {other}\n\n{}", usage());
            }
            path => {
                if input.is_some() {
                    bail!("只能指定一个输入源，多余参数: {path}");
                }
                input = Some(InputSpec::Path(PathBuf::from(path)));
            }
        }
    }

    let Some(spec) = input else {
        eprint!("{}", usage());
        return Ok(ExitCode::from(1));
    };

    let bundle = match spec {
        InputSpec::Path(p) => load_path(&p, opts.show_sensitive)?,
        InputSpec::Stdin => {
            let mut buf = Vec::new();
            std::io::stdin().read_to_end(&mut buf)?;
            load_bytes(&buf, "stdin", opts.show_sensitive)?
        }
        InputSpec::Url(u) => CaptureBundle {
            handshakes: vec![parse_ws_url(&u, "cli:--url", opts.show_sensitive)],
            frames: Vec::new(),
        },
        InputSpec::Base64(b) => load_base64(&b, "cli:--base64")?,
        InputSpec::Hex(h) => load_hex(&h, "cli:--hex")?,
    };

    let report = analyze_bundle(&bundle, &opts)?;

    if pretty {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        for frame in &report.frames {
            println!("{}", serde_json::to_string(frame)?);
        }
        let meta = serde_json::json!({
            "summary": report.summary,
            "handshakes": report.handshakes,
            "findings": report.findings,
        });
        eprintln!("{}", serde_json::to_string_pretty(&meta)?);
    }

    if audit_mode && !report.summary.audit_passed {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}
