use serde_json::{Value, from_str, from_value};
use tokio::{fs::File, process::Command};

use crate::{
    error::{BuilderError, NixExecError},
    nix::{STORE_PATH_BATCH_SIZE, filter::NixPathInfoItem},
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
        // 附近的 .pub 文件可能来自上一次轮换，必须从实际签名密钥推导公钥。
        let key = File::open(signing_key_file?).await.ok()?.into_std().await;
        let output = Command::new("nix")
            .args(["key", "convert-secret-to-public"])
            .stdin(key)
            .output()
            .await
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// 只查询指定路径，供捕获构建依赖和重新读取签名时使用。
    pub async fn get_path_infos_typed(
        &self,
        paths: &[String],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        Self::path_infos(paths, &["path-info", "--json"]).await
    }

    /// 构建期间的运行引用仅允许查询本机 Store，不能为待核实的路径请求代换。
    pub(crate) async fn local_path_infos(
        &self,
        paths: &[String],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        Self::path_infos(paths, &["path-info", "--json", "--offline"]).await
    }

    /// 一次查询根产物及其运行时闭包。
    pub async fn get_recursive_path_infos(
        &self,
        paths: &[String],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        Self::path_infos(paths, &["path-info", "--recursive", "--json"]).await
    }

    async fn path_infos(
        paths: &[String],
        args: &[&str],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        let mut all_items = Vec::with_capacity(paths.len());
        for chunk in paths.chunks(STORE_PATH_BATCH_SIZE) {
            let output = Command::new("nix").args(args).args(chunk).output().await?;
            if !output.status.success() {
                return Err(NixExecError::ExitFailure {
                    command: format!("nix {}", args.join(" ")),
                    status: output.status,
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                }
                .into());
            }
            let json = String::from_utf8_lossy(&output.stdout);
            all_items.extend(parse_path_info_items_typed(&json)?);
        }

        all_items.sort_by(|a, b| a.path.cmp(&b.path));
        all_items.dedup_by(|a, b| a.path == b.path);
        Ok(all_items)
    }
}

pub fn parse_path_info_items_typed(json_str: &str) -> Result<Vec<NixPathInfoItem>, BuilderError> {
    let parsed: Value = from_str(json_str)?;
    parse_path_info_value_typed(&parsed)
}

fn parse_path_info_value_typed(parsed: &Value) -> Result<Vec<NixPathInfoItem>, BuilderError> {
    if let Some(arr) = parsed.as_array() {
        let mut list = Vec::with_capacity(arr.len());
        for v in arr {
            let item: NixPathInfoItem = from_value(v.clone())?;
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
                from_value(v.clone())?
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
