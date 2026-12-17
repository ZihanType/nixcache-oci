use std::{fmt, path::Path, str::FromStr};

use clap::ValueEnum;
use nixcache_core::StoreHash;
use serde::{Deserialize, Serialize};

use crate::nix::filter::NixPathInfoItem;

#[derive(Serialize, Deserialize, ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureMode {
    /// 精准仅捕获目标及其运行时闭包 (彻底剔除编译期工具与中间构建产物)
    #[default]
    #[value(name = "runtime-closure")]
    RuntimeClosure,
    /// 捕获完整构建依赖闭包 (包含 nativeBuildInputs 等编译依赖图)
    #[value(name = "build-closure")]
    BuildClosure,
    /// 仅捕获根节点自身
    #[value(name = "roots-only")]
    RootsOnly,
}

impl FromStr for CaptureMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().replace('_', "-").as_str() {
            "runtime-closure" | "runtime" => Ok(CaptureMode::RuntimeClosure),
            "build-closure" | "build" => Ok(CaptureMode::BuildClosure),
            "roots-only" | "roots" => Ok(CaptureMode::RootsOnly),
            other => Err(format!("Invalid capture mode: {}", other)),
        }
    }
}

impl fmt::Display for CaptureMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureMode::RuntimeClosure => write!(f, "runtime-closure"),
            CaptureMode::BuildClosure => write!(f, "build-closure"),
            CaptureMode::RootsOnly => write!(f, "roots-only"),
        }
    }
}

/// 强类型闭包计算结果集 (包含完整元数据，下游零二次查询)
#[derive(Debug, Clone, Default)]
pub struct ClosureCandidateResult {
    /// 候选产物的完整强类型元数据 (直接复用，避免二次 path-info)
    pub items: Vec<NixPathInfoItem>,
    /// 当前捕获模式需要保留的 GC 根
    pub active_gc_roots: Vec<StoreHash>,
}

/// 基于 Nix DAG 依赖图论的精准闭包引擎
pub struct ClosureEngine;

impl ClosureEngine {
    /// 归一化当前捕获模式选出的保留根。
    pub fn extract_gc_roots<'a>(
        target_roots: impl IntoIterator<Item = &'a String>,
    ) -> Vec<StoreHash> {
        let mut roots: Vec<StoreHash> = target_roots
            .into_iter()
            .filter_map(|p| Path::new(p).file_name().and_then(|n| n.to_str())?.get(..32))
            .filter_map(|h| StoreHash::parse(h).ok())
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }
}
