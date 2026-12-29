use super::filter::NixPathInfoFields;
use nixcache_core::json::from_str;
use nixcache_core::{StoreHash, SystemArch, validate_store_path};
use serde::Deserialize;
use std::collections::BTreeMap;
use tokio::process::Command;

use crate::{
    error::{BuilderError, NixExecError},
    nix::{STORE_PATH_BATCH_SIZE, filter::NixPathInfoItem},
};

/// 强类型 Nix CLI 驱动器
#[derive(Clone, Debug, Default)]
pub struct NixCli;

impl NixCli {
    pub async fn current_system(&self) -> Result<SystemArch, BuilderError> {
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

        Ok(SystemArch::parse_strict(
            String::from_utf8_lossy(&output.stdout).trim(),
        )?)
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
        for pair in all_items.windows(2) {
            if pair[0].path == pair[1].path && pair[0] != pair[1] {
                return Err(NixExecError::ConflictingMetadata(pair[0].path.clone()).into());
            }
        }
        all_items.dedup_by(|a, b| a.path == b.path);
        Ok(all_items)
    }
}

// 映射值为 null 时仅能确认路径。列表与映射共用同一套路径一致性校验。
#[derive(Deserialize)]
#[serde(untagged)]
enum PathInfo {
    List(Vec<NixPathInfoFields>),
    Map(BTreeMap<String, Option<NixPathInfoFields>>),
}
impl PathInfo {
    fn entries(self) -> Result<Vec<(String, Option<NixPathInfoFields>)>, NixExecError> {
        match self {
            Self::List(items) => Ok(items
                .into_iter()
                .map(|item| (item.path.clone(), Some(item)))
                .collect()),
            Self::Map(items) => items
                .into_iter()
                .map(|(key, mut item)| {
                    if let Some(meta) = &mut item {
                        if !meta.path.is_empty() && meta.path != key {
                            return Err(NixExecError::ConflictingPath {
                                key,
                                path: meta.path.clone(),
                            });
                        }
                        meta.path.clone_from(&key);
                    }
                    Ok((key, item))
                })
                .collect(),
        }
    }
}
pub(super) fn path_hashes(json: &str) -> Result<Vec<StoreHash>, BuilderError> {
    from_str::<PathInfo>(json)?
        .entries()?
        .into_iter()
        .map(|(path, _)| Ok(validate_store_path(&path)?))
        .collect()
}

pub fn parse_path_info_items_typed(json_str: &str) -> Result<Vec<NixPathInfoItem>, BuilderError> {
    from_str::<PathInfo>(json_str)?
        .entries()?
        .into_iter()
        .map(|(path, item)| {
            let fields = item.ok_or(NixExecError::MissingMetadata(path))?;
            Ok(NixPathInfoItem::try_from(fields)?)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{parse_path_info_items_typed, path_hashes};
    #[test]
    fn path_only_does_not_claim_metadata() {
        let json = r#"{"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x":null}"#;
        assert_eq!(path_hashes(json).unwrap().len(), 1);
        assert!(parse_path_info_items_typed(json).is_err());
        let conflict = r#"{"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x":{"path":"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-y"}}"#;
        assert!(path_hashes(conflict).is_err());
        assert!(parse_path_info_items_typed(conflict).is_err());
    }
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
                "narHash": "sha256:0111111111111111111111111111111111111111111111111111",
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
        assert_eq!(
            items[0].nar_hash,
            "sha256:0111111111111111111111111111111111111111111111111111"
        );
        assert_eq!(items[0].nar_size, 100);
        assert_eq!(
            items[0].normalized_references(),
            vec!["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep"]
        );

        let json_map = r#"{
            "/nix/store/cccccccccccccccccccccccccccccccc-typed-map": {
                "narHash": "sha256:0222222222222222222222222222222222222222222222222222",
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
