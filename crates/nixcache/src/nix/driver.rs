use std::{path::Path, process::Stdio};

use serde_json::Value;
use tokio::{fs, io::AsyncWriteExt, process::Command};

use crate::{
    error::{BuilderError, NixExecError},
    nix::filter::NixPathInfoItem,
};

/// 强类型 Nix CLI 驱动器
#[derive(Clone, Debug, Default)]
pub struct NixCli;

impl NixCli {
    pub async fn current_system(&self) -> Result<String, BuilderError> {
        let output = Command::new("nix")
            .args([
                "eval",
                "--raw",
                "--impure",
                "--expr",
                "builtins.currentSystem",
            ])
            .output()
            .await?;

        if !output.status.success() {
            return Err(NixExecError::ExitFailure {
                command: "nix eval --raw --impure --expr builtins.currentSystem".to_string(),
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            }
            .into());
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub async fn get_own_public_key(&self, signing_key_file: Option<&str>) -> Option<String> {
        let key_file = signing_key_file?;
        let pub_file = format!("{}.pub", key_file);
        if Path::new(&pub_file).exists() {
            fs::read_to_string(&pub_file)
                .await
                .ok()
                .map(|s| s.trim().to_string())
        } else {
            let mut output = Command::new("nix")
                .args(["key", "convert-secret-to-public"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;

            let secret = fs::read_to_string(key_file).await.ok()?;
            let mut stdin = output.stdin.take()?;
            let _ = stdin.write_all(secret.as_bytes()).await;
            let _ = stdin.flush().await;
            drop(stdin);

            let res = output.wait_with_output().await.ok()?;
            if res.status.success() {
                Some(String::from_utf8_lossy(&res.stdout).trim().to_string())
            } else {
                None
            }
        }
    }

    /// 批量查询强类型 NixPathInfoItem 元数据 (单批次或分批)
    pub async fn get_path_infos_typed(
        &self,
        paths: &[String],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut all_items = Vec::with_capacity(paths.len());
        const BATCH_SIZE: usize = 128;

        for chunk in paths.chunks(BATCH_SIZE) {
            let mut cmd = Command::new("nix");
            cmd.args(["path-info", "--json"]);
            for p in chunk {
                cmd.arg(p);
            }

            let output = cmd.output().await?;
            if !output.status.success() {
                let err_msg = String::from_utf8_lossy(&output.stderr).to_string();
                return Err(NixExecError::ExitFailure {
                    command: "nix path-info --json".to_string(),
                    status: output.status,
                    stderr: err_msg,
                }
                .into());
            }

            let json_str = String::from_utf8_lossy(&output.stdout);
            let items = parse_path_info_items_typed(&json_str)?;
            all_items.extend(items);
        }

        all_items.sort_by(|a, b| a.path.cmp(&b.path));
        all_items.dedup_by(|a, b| a.path == b.path);
        Ok(all_items)
    }

    /// 递归获取指定 Store 路径的完整强类型运行时闭包元数据
    pub async fn get_recursive_path_infos(
        &self,
        paths: &[String],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut all_items = Vec::new();
        const BATCH_SIZE: usize = 128;

        for chunk in paths.chunks(BATCH_SIZE) {
            let mut cmd = Command::new("nix");
            cmd.args(["path-info", "--recursive", "--json"]);
            for p in chunk {
                cmd.arg(p);
            }

            let output = cmd.output().await?;
            if !output.status.success() {
                let err_msg = String::from_utf8_lossy(&output.stderr).to_string();
                return Err(NixExecError::ExitFailure {
                    command: "nix path-info --recursive --json".to_string(),
                    status: output.status,
                    stderr: err_msg,
                }
                .into());
            }

            let json_str = String::from_utf8_lossy(&output.stdout);
            let items = parse_path_info_items_typed(&json_str)?;
            all_items.extend(items);
        }

        all_items.sort_by(|a, b| a.path.cmp(&b.path));
        all_items.dedup_by(|a, b| a.path == b.path);
        Ok(all_items)
    }
}

pub fn parse_path_info_items_typed(json_str: &str) -> Result<Vec<NixPathInfoItem>, BuilderError> {
    let parsed: Value = serde_json::from_str(json_str)?;
    parse_path_info_value_typed(&parsed)
}

pub fn parse_path_info_value_typed(parsed: &Value) -> Result<Vec<NixPathInfoItem>, BuilderError> {
    if let Some(arr) = parsed.as_array() {
        let mut list = Vec::with_capacity(arr.len());
        for v in arr {
            let item: NixPathInfoItem = serde_json::from_value(v.clone())?;
            list.push(item);
        }
        Ok(list)
    } else if let Some(obj) = parsed.as_object() {
        let mut list = Vec::with_capacity(obj.len());
        for (path, v) in obj {
            let mut item: NixPathInfoItem = if v.is_null() {
                NixPathInfoItem {
                    path: path.clone(),
                    ..Default::default()
                }
            } else {
                serde_json::from_value(v.clone())?
            };
            if item.path.is_empty() {
                item.path = path.clone();
            }
            list.push(item);
        }
        Ok(list)
    } else {
        Err(NixExecError::Execution("Unexpected path-info JSON format".to_string()).into())
    }
}

pub async fn get_own_public_key(signing_key_file: Option<&str>) -> Option<String> {
    NixCli.get_own_public_key(signing_key_file).await
}

#[cfg(test)]
mod tests {
    use super::parse_path_info_items_typed;
    #[test]
    fn test_parse_path_info_invalid_format() {
        let json_data = "invalid string";
        assert!(parse_path_info_items_typed(json_data).is_err());
    }

    #[test]
    fn test_parse_path_info_typed_formats() {
        let json_arr = r#"[
            {
                "path": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-typed-1",
                "narHash": "sha256:1111",
                "narSize": 100,
                "references": ["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep"],
                "signatures": ["sig1"]
            }
        ]"#;

        let items = parse_path_info_items_typed(json_arr).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].path,
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-typed-1"
        );
        assert_eq!(items[0].nar_hash, "sha256:1111");
        assert_eq!(items[0].nar_size, 100);
        assert_eq!(
            items[0].normalized_references(),
            vec!["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep"]
        );

        let json_map = r#"{
            "/nix/store/cccccccccccccccccccccccccccccccc-typed-map": {
                "narHash": "sha256:2222",
                "narSize": 200,
                "references": []
            }
        }"#;

        let map_items = parse_path_info_items_typed(json_map).unwrap();
        assert_eq!(map_items.len(), 1);
        assert_eq!(
            map_items[0].path,
            "/nix/store/cccccccccccccccccccccccccccccccc-typed-map"
        );
        assert_eq!(map_items[0].nar_size, 200);
    }
}
