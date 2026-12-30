use crate::error::nar_info_parse_error;
use error2::prelude::*;
use std::{collections::HashSet, num::NonZeroU64, ops::Deref};

use crate::{
    Compression, NixHash, StoreBasename, StorePath,
    error::{NarInfoField, NarInfoParseError, SizeField},
    lookup::extract_nar_basename,
    types::{NarInfoFields, NarInfoMeta, StoreHash, validate_nar_basename},
};

/// narinfo 解析后必须同时具备合法元数据和非零大小。
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct NarInfo(ParsedNarInfo);

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParsedNarInfo {
    pub meta: NarInfoMeta,
    pub nar_size: NonZeroU64,
}

impl Deref for NarInfo {
    type Target = ParsedNarInfo;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Deref for ParsedNarInfo {
    type Target = NarInfoMeta;

    fn deref(&self) -> &Self::Target {
        &self.meta
    }
}

impl NarInfo {
    /// 解析标准 Nix .narinfo 文本格式
    pub fn parse(content: &str) -> Result<Self, NarInfoParseError> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return nar_info_parse_error::EmptyContent2.fail();
        }

        let mut store_path = None;
        let mut nar_basename = None;
        let mut compression = None;
        let mut file_hash = None;
        let mut file_size = None;
        let mut nar_hash = None;
        let mut nar_size = None;
        let mut references = Vec::new();
        let mut deriver = None;
        let mut signatures = Vec::new();
        let mut ca = None;
        let mut seen_fields = HashSet::new();

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let Some((key, value)) = line.split_once(':') else {
                return nar_info_parse_error::MalformedLine2 {
                    value: line.to_string(),
                }
                .fail();
            };
            let key = key.trim();
            let value = value.trim();

            // Nix 允许增加协议字段，只有 Sig 可以重复。
            let Ok(field) = key.parse::<NarInfoField>() else {
                continue;
            };
            if field != NarInfoField::Sig && !seen_fields.insert(field) {
                return nar_info_parse_error::DuplicateField2 { field }.fail();
            }
            if value.is_empty() && field != NarInfoField::References {
                return nar_info_parse_error::EmptyField2 { field }.fail();
            }
            match field {
                NarInfoField::StorePath => {
                    store_path =
                        Some(StorePath::parse(value).context(nar_info_parse_error::Value2)?);
                }
                NarInfoField::Url => {
                    nar_basename = Some(parse_nar_url(value).attach()?);
                }
                NarInfoField::Compression => {
                    compression =
                        Compression::parse(value).context(nar_info_parse_error::Value2)?;
                }
                NarInfoField::FileHash => {
                    file_hash = Some(
                        NixHash::parse(value)
                            .context(nar_info_parse_error::InvalidHash2 { field })?,
                    );
                }
                NarInfoField::FileSize => {
                    let parsed = value.parse::<u64>().map_err(|source| {
                        source.context(nar_info_parse_error::InvalidNumber2 {
                            field: SizeField::FileSize,
                        })
                    })?;
                    file_size = Some(NonZeroU64::new(parsed).context(
                        nar_info_parse_error::NonPositiveSize2 {
                            field: SizeField::FileSize,
                        },
                    )?);
                }
                NarInfoField::NarHash => {
                    nar_hash = Some(
                        NixHash::parse(value)
                            .context(nar_info_parse_error::InvalidHash2 { field })?,
                    );
                }
                NarInfoField::NarSize => {
                    let parsed = value.parse::<u64>().map_err(|source| {
                        source.context(nar_info_parse_error::InvalidNumber2 {
                            field: SizeField::NarSize,
                        })
                    })?;
                    nar_size = Some(NonZeroU64::new(parsed).context(
                        nar_info_parse_error::NonPositiveSize2 {
                            field: SizeField::NarSize,
                        },
                    )?);
                }
                NarInfoField::References => {
                    for token in value.split_whitespace() {
                        let normalized = StoreBasename::from_reference(token)
                            .context(nar_info_parse_error::Value2)?;
                        references.push(normalized);
                    }
                }
                NarInfoField::Deriver => {
                    let normalized = StoreBasename::from_reference(value)
                        .context(nar_info_parse_error::Value2)?;
                    if !normalized.ends_with(".drv") {
                        return nar_info_parse_error::InvalidDeriver2 {
                            value: value.to_owned(),
                        }
                        .fail();
                    }
                    deriver = Some(normalized);
                }
                NarInfoField::Sig => {
                    signatures.push(value.parse().context(nar_info_parse_error::Value2)?);
                }
                NarInfoField::Ca => {
                    ca = Some(value.parse().context(nar_info_parse_error::Value2)?);
                }
            }
        }

        let store_path = store_path.context(nar_info_parse_error::MissingRequiredField2 {
            field: NarInfoField::StorePath,
        })?;
        let nar_basename = nar_basename.context(nar_info_parse_error::MissingRequiredField2 {
            field: NarInfoField::Url,
        })?;
        let nar_hash = nar_hash.context(nar_info_parse_error::MissingRequiredField2 {
            field: NarInfoField::NarHash,
        })?;
        let nar_size = nar_size.context(nar_info_parse_error::MissingRequiredField2 {
            field: NarInfoField::NarSize,
        })?;

        let meta = NarInfoMeta::try_from(NarInfoFields {
            store_path,
            nar_basename,
            compression,
            file_hash,
            file_size,
            nar_hash,
            references,
            deriver,
            signatures,
            ca,
        })
        .map_err(|error| error.context(nar_info_parse_error::InvalidMetadata2))?;

        Ok(Self(ParsedNarInfo { meta, nar_size }))
    }

    /// 序列化为标准 Nix .narinfo 文本表示
    pub fn to_narinfo_string(&self) -> String {
        self.meta.render(self.nar_size)
    }

    /// 提取 NAR 文件的 URL 路径
    pub fn url(&self) -> String {
        format!("nar/{}", self.meta.nar_basename)
    }

    /// 提取 NAR 文件的基本名称 (如 "12345.nar.xz")
    pub fn nar_basename(&self) -> &str {
        &self.meta.nar_basename
    }

    /// 提取 Store Path 中的 32 字符 Nix 散列值
    pub fn store_hash(&self) -> &StoreHash {
        self.meta.store_hash()
    }

    /// 拆分为元数据与 NAR 大小
    pub fn into_meta(self) -> (NarInfoMeta, NonZeroU64) {
        (self.0.meta, self.0.nar_size)
    }
}

fn parse_nar_url(value: &str) -> Result<String, NarInfoParseError> {
    if value.is_empty() {
        return nar_info_parse_error::EmptyField2 {
            field: NarInfoField::Url,
        }
        .fail();
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
        || value.contains('\\')
    {
        return nar_info_parse_error::InvalidUrl2 {
            value: value.to_string(),
        }
        .fail();
    }
    if value
        .split('/')
        .any(|component| component == "." || component == "..")
    {
        return nar_info_parse_error::InvalidUrl2 {
            value: value.to_string(),
        }
        .fail();
    }
    let basename = extract_nar_basename(value);
    validate_nar_basename(basename).context(nar_info_parse_error::Value2)?;
    Ok(basename.to_string())
}
