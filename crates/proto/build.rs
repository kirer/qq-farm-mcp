use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_dir = PathBuf::from("proto");

    // 全部 proto 一次性编译，让 prost 按 package 分命名空间。
    // 各文件之间存在 import 依赖（corepb / plantpb / userpb），
    // 必须把 proto 目录本身加入 include 路径。
    let mut files: Vec<PathBuf> = std::fs::read_dir(&proto_dir)?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension()? == "proto").then_some(path)
        })
        .collect();
    files.sort();

    println!("cargo:rerun-if-changed=proto");
    for file in &files {
        println!("cargo:rerun-if-changed={}", file.display());
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let mut config = prost_build::Config::new();
    // 保留原始字段名风格（snake_case 由 prost 自动处理），
    // 这里额外为 bytes 字段启用 Bytes 类型以贴合网关二进制 body 的使用方式。
    config.bytes(["."]);
    // 同时导出编译期 FileDescriptorSet，供协议抓包分析器做字段级反射与未知字段审计。
    config.file_descriptor_set_path(out_dir.join("descriptor.bin"));
    config.compile_protos(&files, &[&proto_dir])?;

    Ok(())
}
