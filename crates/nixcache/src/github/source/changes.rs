//! 比较预热前后的可达输入。锁节点编号可以变化，同一节点可由多个独立输入引用。
use std::collections::BTreeMap;

use error2::prelude::*;
use nixcache_core::{
    cli_result, diagnostic,
    json::{JsonError, from_slice},
    public_warning,
};
use serde::Deserialize;

use crate::diagnostic::render;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum Failure {
    #[error2(display("锁文件解析失败，{source}"))]
    Decode { source: JsonError },
    #[error2(display("锁文件中缺少引用的输入节点 {node:?}"))]
    Missing { node: String, backtrace: Backtrace },
    #[error2(display("输入节点 {node:?} 没有锁定的来源"))]
    Unlocked { node: String, backtrace: Backtrace },
    #[error2(display("输入节点 {node:?} 直接或间接引用自身"))]
    Cycle { node: String, backtrace: Backtrace },
    #[error2(display("锁文件包含空节点名或空输入名"))]
    Empty { backtrace: Backtrace },
}

#[derive(Deserialize)]
struct Graph {
    root: String,
    nodes: BTreeMap<String, Node>,
}

#[derive(Deserialize)]
struct Node {
    #[serde(default)]
    inputs: BTreeMap<String, Edge>,
    locked: Option<Locked>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Edge {
    Direct(String),
    Follows(Vec<String>),
}

// fetcher 的扩展属性名由来源定义，保留每个键的类型和值。序列化次序不影响比较。
#[derive(Deserialize, Eq, PartialEq)]
#[serde(untagged)]
enum Field {
    Text(String),
    Number(i64),
    Flag(bool),
}

#[derive(Deserialize, Eq, PartialEq)]
struct Locked(BTreeMap<String, Field>);

#[must_use]
struct Inputs<'a>(BTreeMap<Vec<&'a str>, &'a Locked>);

impl Graph {
    fn inputs(&self) -> Result<Inputs<'_>, Failure> {
        let mut result = BTreeMap::new();
        let mut pending = vec![(self.root.as_str(), Vec::new(), Vec::new())];
        while let Some((id, path, mut ancestors)) = pending.pop() {
            if id.is_empty() {
                return failure::Empty2.fail();
            }
            if ancestors.contains(&id) {
                return failure::Cycle2 {
                    node: id.to_owned(),
                }
                .fail();
            }
            let node = self.nodes.get(id).with_context(|| failure::Missing2 {
                node: id.to_owned(),
            })?;
            if !path.is_empty() {
                let locked = node
                    .locked
                    .as_ref()
                    .filter(|entry| !entry.0.is_empty())
                    .with_context(|| failure::Unlocked2 {
                        node: id.to_owned(),
                    })?;
                result.insert(path.clone(), locked);
            }
            ancestors.push(id);
            for (name, edge) in &node.inputs {
                if name.is_empty() {
                    return failure::Empty2.fail();
                }
                match edge {
                    Edge::Direct(child) => {
                        let mut next = path.clone();
                        next.push(name.as_str());
                        pending.push((child.as_str(), next, ancestors.clone()));
                    }
                    Edge::Follows(aliases) => {
                        // follows 复用已有路径，不能当成另一次输入更新。
                        if aliases.iter().any(String::is_empty) {
                            return failure::Empty2.fail();
                        }
                    }
                }
            }
        }
        Ok(Inputs(result))
    }
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
struct Changes {
    added: usize,
    updated: usize,
    removed: usize,
}

impl Inputs<'_> {
    fn compare(&self, after: &Inputs<'_>) -> Changes {
        Changes {
            added: after
                .0
                .keys()
                .filter(|name| !self.0.contains_key(*name))
                .count(),
            updated: after
                .0
                .iter()
                .filter(|(name, entry)| self.0.get(*name).is_some_and(|prior| prior != *entry))
                .count(),
            removed: self
                .0
                .keys()
                .filter(|name| !after.0.contains_key(*name))
                .count(),
        }
    }
}

fn compare(before: &[u8], after: &[u8]) -> Result<Changes, Failure> {
    let before: Graph = from_slice(before).context(failure::Decode2)?;
    let after: Graph = from_slice(after).context(failure::Decode2)?;
    Ok(before.inputs().attach()?.compare(&after.inputs().attach()?))
}

pub(super) fn report(before: &[u8], after: &[u8]) {
    match compare(before, after).attach() {
        Ok(Changes {
            added: 0,
            updated: 0,
            removed: 0,
        }) => cli_result!("[预热] 没有输入变化"),
        Ok(Changes {
            added,
            updated,
            removed,
        }) => cli_result!("[预热] 新增 {added}，更新 {updated}，移除 {removed}"),
        Err(error) => {
            diagnostic!("预热输入比较失败，{}", render(&error));
            public_warning!("::warning::[预热] 无法比较输入变化，继续核实构建输入。");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const OLD: &[u8] = br#"{"root":"root","nodes":{"root":{"inputs":{"first":"a","alias":["first"],"tools":"b"}},"a":{"locked":{"rev":"private","lastModified":7}},"b":{"inputs":{"nested":"a"},"locked":{"type":"path","path":"/private"}}}}"#;
    #[test]
    fn paths_not_node_numbers_identify_inputs() {
        let same = br#"{"root":"other","nodes":{"other":{"inputs":{"first":"x","tools":"y"}},"x":{"locked":{"lastModified":7,"rev":"private"}},"y":{"inputs":{"nested":"x"},"locked":{"path":"/private","type":"path"}}}}"#;
        assert_eq!(
            compare(OLD, same).unwrap(),
            Changes {
                added: 0,
                updated: 0,
                removed: 0
            }
        );
        let changed = br#"{"root":"root","nodes":{"root":{"inputs":{"first":"c","next":"c"}},"c":{"locked":{"rev":"new"}}}}"#;
        assert_eq!(
            compare(OLD, changed).unwrap(),
            Changes {
                added: 1,
                updated: 1,
                removed: 2
            }
        );
    }
    #[test]
    fn malformed_graph_is_never_an_empty_diff() {
        for invalid in [
            r#"{"root":"root","nodes":{}}"#,
            r#"{"root":"root","nodes":{"root":{"inputs":{"x":"root"}}}}"#,
            r#"{"root":"root","nodes":{"root":{"inputs":{"x":"a"}},"a":{}}}"#,
            r#"{"root":"root","root":"root","nodes":{"root":{}}}"#,
        ] {
            assert!(compare(invalid.as_bytes(), OLD).is_err());
            assert!(compare(OLD, invalid.as_bytes()).is_err());
        }
    }
}
