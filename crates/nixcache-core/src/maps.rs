//! 在归并键值前拒绝重复项。分片和账本也可能来自 MessagePack，不能只依靠 JSON 入口检查。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    hash::Hash,
    marker::PhantomData,
};

use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};

macro_rules! map_decoder {
    ($decode:ident, $map:ident, $($bound:ident),+) => {
        pub(crate) fn $decode<'de, D, K, V>(decoder: D) -> Result<$map<K, V>, D::Error>
        where
            D: Deserializer<'de>,
            K: Deserialize<'de> $(+ $bound)+,
            V: Deserialize<'de>,
        {
            struct Entries<K, V>(PhantomData<(K, V)>);

            impl<'de, K, V> Visitor<'de> for Entries<K, V>
            where
                K: Deserialize<'de> $(+ $bound)+,
                V: Deserialize<'de>,
            {
                type Value = $map<K, V>;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("键唯一的映射")
                }

                fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                    let mut values = $map::new();
                    while let Some(key) = access.next_key()? {
                        if values.contains_key(&key) {
                            return Err(A::Error::custom("重复的映射键"));
                        }
                        values.insert(key, access.next_value()?);
                    }
                    Ok(values)
                }
            }

            decoder.deserialize_map(Entries(PhantomData))
        }
    };
}

map_decoder!(unique_hash, HashMap, Eq, Hash);
map_decoder!(unique_tree, BTreeMap, Ord);

pub(crate) fn unique_set<'de, D: Deserializer<'de>, T: Deserialize<'de> + Ord>(
    decoder: D,
) -> Result<BTreeSet<T>, D::Error> {
    let mut set = BTreeSet::new();
    for item in Vec::<T>::deserialize(decoder)? {
        if !set.insert(item) {
            return Err(D::Error::custom("重复的集合元素"));
        }
    }
    Ok(set)
}
