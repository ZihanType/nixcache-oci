//! 运行编号、尝试编号与执行者身份在回执、查询、重试之间不可互换。
use std::{fmt, num::NonZeroU64, str::FromStr};

use error2::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{TypeError, error::type_error};

macro_rules! number {
    ($name:ident, $zero:ident, $invalid:ident) => {
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        #[must_use]
        pub struct $name(NonZeroU64);

        impl $name {
            pub const fn get(self) -> u64 {
                self.0.get()
            }
        }

        impl TryFrom<u64> for $name {
            type Error = TypeError;

            fn try_from(value: u64) -> Result<Self, Self::Error> {
                NonZeroU64::new(value).map(Self).context(type_error::$zero)
            }
        }

        impl FromStr for $name {
            type Err = TypeError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                let value = text.parse::<u64>().context(type_error::$invalid)?;
                Self::try_from(value).attach()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

number!(RunId, ZeroRunId2, InvalidRunId2);
number!(RunAttempt, ZeroRunAttempt2, InvalidRunAttempt2);
number!(BuildRound, ZeroBuildRound2, InvalidBuildRound2);

impl BuildRound {
    /// 构建轮次沿用首次产生该轮输入的尝试编号，用于定位原加密附件。
    pub const fn originating_attempt(self) -> RunAttempt {
        RunAttempt(self.0)
    }
}

impl From<RunAttempt> for BuildRound {
    fn from(value: RunAttempt) -> Self {
        Self(value.0)
    }
}

macro_rules! identifier {
    ($name:ident, $error:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        #[must_use]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = TypeError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if value.trim().is_empty()
                    || value.trim() != value
                    || value.contains(char::is_control)
                {
                    return type_error::$error.fail();
                }
                Ok(Self(value))
            }
        }

        impl TryFrom<&str> for $name {
            type Error = TypeError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::try_from(value.to_owned()).attach()
            }
        }

        impl FromStr for $name {
            type Err = TypeError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::try_from(text).attach()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

identifier!(InputId, InvalidInputId2);
identifier!(SourceRef, InvalidSourceRef2);
identifier!(JobId, InvalidJobId2);
identifier!(RunnerId, InvalidRunnerId2);

/// 只有无法恢复原始来源的索引条目可以整体缺失来源。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct OriginMetadata {
    pub run_id: RunId,
    pub run_attempt: RunAttempt,
    pub runner_id: RunnerId,
    pub job_id: JobId,
}
