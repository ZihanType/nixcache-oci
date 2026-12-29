//! 读取重试只接受只读操作。认证故障另外记录会修改注册表的请求。
use std::fmt;

use serde::{Serialize, Serializer};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadOperation {
    HeadBlob,
    GetBlob,
    StreamBlob,
    HeadManifest,
    GetManifest,
    ListTags,
}

impl fmt::Display for ReadOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HeadBlob => "head blob",
            Self::GetBlob => "get blob",
            Self::StreamBlob => "stream blob",
            Self::HeadManifest => "head manifest",
            Self::GetManifest => "get manifest",
            Self::ListTags => "list tags",
        })
    }
}

impl Serialize for ReadOperation {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteOperation {
    AbortUpload,
    InitializeUpload,
    UploadBlob,
    PushManifest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestOperation {
    Read(ReadOperation),
    Write(WriteOperation),
}

impl From<ReadOperation> for RequestOperation {
    fn from(value: ReadOperation) -> Self {
        Self::Read(value)
    }
}
impl From<WriteOperation> for RequestOperation {
    fn from(value: WriteOperation) -> Self {
        Self::Write(value)
    }
}

impl fmt::Display for RequestOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(read) => read.fmt(f),
            Self::Write(write) => f.write_str(match write {
                WriteOperation::AbortUpload => "abort upload session",
                WriteOperation::InitializeUpload => "initialize blob upload",
                WriteOperation::UploadBlob => "upload blob",
                WriteOperation::PushManifest => "push manifest",
            }),
        }
    }
}

impl Serialize for RequestOperation {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[cfg(test)]
mod tests {
    use super::{ReadOperation, RequestOperation, WriteOperation};
    use serde_json::to_string;

    #[test]
    fn diagnostics_only_serialize_declared_request_categories() {
        for (op, label) in [
            (ReadOperation::HeadBlob, "head blob"),
            (ReadOperation::StreamBlob, "stream blob"),
            (ReadOperation::GetManifest, "get manifest"),
        ] {
            assert_eq!(to_string(&op).unwrap(), format!(r#""{label}""#));
            assert_eq!(op.to_string(), RequestOperation::from(op).to_string());
        }
        assert_eq!(
            RequestOperation::from(WriteOperation::UploadBlob).to_string(),
            "upload blob"
        );
    }
}
