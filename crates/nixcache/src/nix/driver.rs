use super::filter::NixPathInfoFields;
use crate::error::NixCommand;
use crate::error::builder_error;
use crate::error::nix_exec_error;
use error2::prelude::*;
use nixcache_core::error::core_error;
use nixcache_core::json::from_str;
use nixcache_core::{StoreHash, StorePath, SystemArch};
use serde::Deserialize;
use std::{collections::BTreeMap, num::NonZeroU64};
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
            .await
            .context(builder_error::Io2)?;

        if !output.status.success() {
            return Err(nix_exec_error::ExitFailure2 {
                command: NixCommand::CurrentSystem,
                status: output.status,
                stderr: output.stderr,
            }
            .build()
            .context(builder_error::Nix2));
        }

        SystemArch::parse_strict(String::from_utf8_lossy(&output.stdout).trim())
            .context(core_error::Type2)
            .context(builder_error::Core2)
    }

    /// 只查询指定路径，供捕获构建依赖和重新读取签名时使用。
    pub async fn get_path_infos_typed(
        &self,
        paths: &[StorePath],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        Self::path_infos(paths, &["path-info", "--json"])
            .await
            .attach()
    }

    /// 构建期间的运行引用仅允许查询本机 Store，不能为待核实的路径请求代换。
    pub(crate) async fn local_path_infos(
        &self,
        paths: &[StorePath],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        Self::path_infos(paths, &["path-info", "--json", "--offline"])
            .await
            .attach()
    }

    /// 一次查询根产物及其运行时闭包。
    pub async fn get_recursive_path_infos(
        &self,
        paths: &[StorePath],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        Self::path_infos(paths, &["path-info", "--recursive", "--json"])
            .await
            .attach()
    }

    async fn path_infos(
        paths: &[StorePath],
        args: &[&str],
    ) -> Result<Vec<NixPathInfoItem>, BuilderError> {
        let mut all_items = Vec::with_capacity(paths.len());
        for chunk in paths.chunks(STORE_PATH_BATCH_SIZE) {
            let output = Command::new("nix")
                .args(args)
                .args(chunk)
                .output()
                .await
                .context(builder_error::Io2)?;
            if !output.status.success() {
                return Err(nix_exec_error::ExitFailure2 {
                    command: NixCommand::PathInfo,
                    status: output.status,
                    stderr: output.stderr,
                }
                .build()
                .context(builder_error::Nix2));
            }
            let json = String::from_utf8_lossy(&output.stdout);
            all_items.extend(parse_path_info_items_typed(&json).attach()?);
        }

        all_items.sort_by(|a, b| a.path.cmp(&b.path));
        for pair in all_items.windows(2) {
            if pair[0].path == pair[1].path && pair[0] != pair[1] {
                return Err(nix_exec_error::ConflictingMetadata2 {
                    path: pair[0].path.clone(),
                }
                .build()
                .context(builder_error::Nix2));
            }
        }
        all_items.dedup_by(|a, b| a.path == b.path);
        Ok(all_items)
    }
}

// Nix 可以返回仅含路径的行或以路径为键的映射。处理外部扩展时，只有完整读取才解释元数据。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInfo {
    #[serde(default, deserialize_with = "present_path")]
    path: Option<StorePath>,
    nar_hash: Option<String>,
    nar_size: Option<u64>,
    #[serde(default)]
    references: Vec<String>,
    deriver: Option<String>,
    #[serde(default, alias = "sigs")]
    signatures: Vec<String>,
    ca: Option<String>,
    registration_time: Option<u64>,
}

fn present_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<StorePath>, D::Error> {
    StorePath::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PathInfo {
    List(Vec<RawInfo>),
    Map(BTreeMap<StorePath, Option<RawInfo>>),
}

impl PathInfo {
    fn entries(self) -> Result<Vec<(StorePath, Option<RawInfo>)>, NixExecError> {
        match self {
            Self::List(items) => items
                .into_iter()
                .enumerate()
                .map(|(index, mut item)| {
                    let path = item.path.take().context(nix_exec_error::MissingPath2 {
                        value: index.saturating_add(1),
                    })?;
                    Ok((path, Some(item)))
                })
                .collect(),
            Self::Map(items) => items
                .into_iter()
                .map(|(key, item)| {
                    if let Some(path) = item.as_ref().and_then(|item| item.path.as_ref())
                        && *path != key
                    {
                        return nix_exec_error::ConflictingPath2 {
                            key: Box::new(key),
                            path: Box::new(path.clone()),
                        }
                        .fail();
                    }
                    Ok((key, item))
                })
                .collect(),
        }
    }
}

pub(super) fn path_hashes(json: &str) -> Result<Vec<StoreHash>, BuilderError> {
    Ok(from_str::<PathInfo>(json)
        .context(builder_error::Json2)?
        .entries()
        .context(builder_error::Nix2)?
        .into_iter()
        .map(|(path, _)| path.hash().clone())
        .collect())
}

pub fn parse_path_info_items_typed(json_str: &str) -> Result<Vec<NixPathInfoItem>, BuilderError> {
    from_str::<PathInfo>(json_str)
        .context(builder_error::Json2)?
        .entries()
        .context(builder_error::Nix2)?
        .into_iter()
        .map(|(path, item)| {
            let item = item
                .ok_or_else(|| nix_exec_error::MissingMetadata2 { path: path.clone() }.build())
                .context(builder_error::Nix2)?;
            let nar_size = item
                .nar_size
                .and_then(NonZeroU64::new)
                .ok_or_else(|| nix_exec_error::MissingSize2 { path: path.clone() }.build())
                .context(builder_error::Nix2)?;
            let nar_hash = item
                .nar_hash
                .ok_or_else(|| nix_exec_error::InvalidHash2 { path: path.clone() }.build())
                .context(builder_error::Nix2)?
                .try_into()
                .context(core_error::Type2)
                .context(builder_error::Core2)?;
            NixPathInfoItem::try_from(NixPathInfoFields {
                path,
                nar_size,
                nar_hash,
                references: item
                    .references
                    .into_iter()
                    .map(StorePath::try_from)
                    .collect::<Result<_, _>>()
                    .context(core_error::Type2)
                    .context(builder_error::Core2)?,
                deriver: item
                    .deriver
                    .map(StorePath::try_from)
                    .transpose()
                    .context(core_error::Type2)
                    .context(builder_error::Core2)?,
                signatures: item
                    .signatures
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()
                    .context(core_error::Type2)
                    .context(builder_error::Core2)?,
                ca: item
                    .ca
                    .map(TryInto::try_into)
                    .transpose()
                    .context(core_error::Type2)
                    .context(builder_error::Core2)?,
                registration_time: item
                    .registration_time
                    .map(TryInto::try_into)
                    .transpose()
                    .context(core_error::Type2)
                    .context(builder_error::Core2)?,
            })
            .context(builder_error::Nix2)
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
                "signatures": ["fixture:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="]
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
        assert_eq!(items[0].nar_size.get(), 100);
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
        assert_eq!(map_items[0].nar_size.get(), 200);
    }

    #[test]
    fn full_cli_metadata_and_receipts_validate_optional_fields() {
        use super::NixPathInfoItem;
        use nixcache_core::json::from_str;
        use serde_json::to_string;

        let raw = r#"{"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-example":{"narHash":"sha256:0111111111111111111111111111111111111111111111111111","narSize":1,"registrationTime":123,"extra":true}}"#;
        let mut item = parse_path_info_items_typed(raw).unwrap().pop().unwrap();
        assert_eq!(u64::from(item.registration_time.unwrap()), 123);
        for field in [
            r#""deriver":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-example""#,
            r#""deriver":"""#,
            r#""signatures":["cache:short"]"#,
            r#""ca":"bad\nvalue""#,
            r#""references":["invalid"]"#,
        ] {
            assert!(
                parse_path_info_items_typed(&raw.replace(r#""extra":true"#, field)).is_err(),
                "{field}"
            );
        }
        for path in [r#""path":"""#, r#""path":null"#] {
            let invalid = raw.replace(r#""extra":true"#, path);
            assert!(path_hashes(&invalid).is_err());
            assert!(parse_path_info_items_typed(&invalid).is_err());
        }
        assert!(path_hashes("[{}]").is_err());
        assert!(parse_path_info_items_typed(&raw.replace("123", &u64::MAX.to_string())).is_err());
        assert!(
            parse_path_info_items_typed(&raw.replace(r#""narSize":1"#, r#""narSize":0"#)).is_err()
        );
        let sig = format!("fixture:{}==", "A".repeat(86));
        item.set_signatures(vec![sig.parse().unwrap()]);
        let serialized = to_string(&item).unwrap();
        assert_eq!(from_str::<NixPathInfoItem>(&serialized).unwrap(), item);
        for invalid in [
            serialized.replacen('{', r#"{"extra":0,"#, 1),
            serialized.replacen('{', r#"{"narSize":1,"#, 1),
            serialized.replace(&sig, "invalid"),
            serialized.replace("123", &u64::MAX.to_string()),
        ] {
            assert!(from_str::<NixPathInfoItem>(&invalid).is_err());
        }
    }
}
