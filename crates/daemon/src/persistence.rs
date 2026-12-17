//! 以同目录独占临时文件发布完整快照。读改写事务由各存储的锁串行化。
use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{io::Write, path::Path};

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match std::fs::read(path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("读取 {} 失败", path.display())),
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("解析 {} 失败", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_private_atomic(path, &serde_json::to_vec_pretty(value)?)
}

pub fn write_private_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temp.write_all(content)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("原子替换 {} 失败", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_writers_publish_whole_private_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::thread::scope(|s| {
            for n in 0..12 {
                let path = &path;
                s.spawn(move || {
                    write_json(path, &vec![n; 512]).unwrap();
                    let row = read_json::<Vec<i32>>(path).unwrap().unwrap();
                    assert_eq!(row, vec![row[0]; 512]);
                });
            }
        });
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    #[test]
    fn failed_publish_cleans_temp_and_corruption_is_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        std::fs::create_dir(&path).unwrap();
        assert!(write_json(&path, &0).is_err());
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        let bad = dir.path().join("bad");
        std::fs::write(&bad, "{").unwrap();
        assert!(read_json::<Value>(&bad).is_err());
    }
    use serde_json::Value;
}
