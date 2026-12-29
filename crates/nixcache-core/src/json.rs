//! 在 Serde 把映射收集进容器、忽略额外字段之前，按解码后的键逐层检查唯一性。
//! 直接从原文反序列化目标类型，避免改变需要核对原文字节的回执和清单。
use std::{cell::Cell, collections::HashSet, fmt};

use serde::{
    Deserializer,
    de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Deserializer as Decoder, Error as SerdeError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum JsonError {
    #[error("JSON 编码失败")]
    Encode(#[source] SerdeError),
    #[error("JSON 对象包含重复键（第 {} 行，第 {} 列）", .0.line(), .0.column())]
    DuplicateKey(#[source] SerdeError),
    #[error(transparent)]
    Syntax(#[from] SerdeError),
    #[error("JSON 字段与预期类型不符，位于第 {} 行，第 {} 列", .0.line(), .0.column())]
    Schema(#[source] SerdeError),
}

#[derive(Clone, Copy)]
struct Check<'a>(&'a Cell<bool>);

impl<'de> DeserializeSeed<'de> for Check<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Check<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("键唯一的 JSON")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                self.0.set(true);
                return Err(M::Error::custom("重复键"));
            }
            map.next_value_seed(self)?;
        }
        Ok(())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        while seq.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
}

pub fn from_slice<'de, T: serde::Deserialize<'de>>(raw: &'de [u8]) -> Result<T, JsonError> {
    let duplicate = Cell::new(false);
    let mut decoder = Decoder::from_slice(raw);
    Check(&duplicate)
        .deserialize(&mut decoder)
        .map_err(|error| {
            if duplicate.get() {
                JsonError::DuplicateKey(error)
            } else {
                JsonError::Syntax(error)
            }
        })?;
    decoder.end()?;
    serde_json::from_slice(raw).map_err(JsonError::Schema)
}

pub fn from_str<'de, T: serde::Deserialize<'de>>(raw: &'de str) -> Result<T, JsonError> {
    from_slice(raw.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{JsonError, from_str};
    use serde::Deserialize;
    use std::collections::BTreeMap;

    #[derive(Debug, Deserialize)]
    struct Record {
        id: u64,
    }

    #[test]
    fn duplicate_keys_are_rejected_even_in_unread_fields() {
        for raw in [
            r#"{"id":1,"id":1}"#,
            r#"{"id":1,"more":[{"a":true,"\u0061":false}]}"#,
        ] {
            assert!(matches!(
                from_str::<Record>(raw),
                Err(JsonError::DuplicateKey(_))
            ));
        }
        assert!(matches!(
            from_str::<BTreeMap<String, u64>>(r#"{"linux":1,"linux":2}"#),
            Err(JsonError::DuplicateKey(_))
        ));
        let valid: Vec<Record> =
            from_str(r#"[{"id":1,"extra":[null,false,3.2,-6,"ok"]},{"id":2}]"#).unwrap();
        assert_eq!(valid[1].id, 2);
        assert!(matches!(
            from_str::<Record>("{}"),
            Err(JsonError::Schema(_))
        ));
        assert!(matches!(
            from_str::<Record>("{}{}"),
            Err(JsonError::Syntax(_))
        ));
    }
}
