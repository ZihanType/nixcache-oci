//! 已核实的运行引用决定交付顺序。先合并引用环，再按实际完成事件唤醒引用方。
use super::BuildError;
use crate::server::error::build_error;
use error2::prelude::*;
use nixcache_core::StorePath;
use std::{
    collections::{BinaryHeap, HashMap, HashSet},
    mem,
};

use crate::nix::filter::NixPathInfoItem;

#[derive(Default)]
struct Group {
    members: Vec<usize>,
    remaining: usize,
    dependencies: usize,
    parents: Vec<usize>,
    depth: usize,
}

pub(super) struct Order<'a> {
    ids: HashMap<&'a StorePath, usize>,
    group_of: Vec<usize>,
    groups: Vec<Group>,
    ready: Vec<usize>,
}

#[derive(Default)]
pub(super) struct Ready(BinaryHeap<(usize, usize)>);

impl Ready {
    pub(super) fn push(&mut self, order: &Order, id: usize) {
        let group = &order.groups[order.group_of[id]];
        self.0.push((group.depth, id));
    }

    /// `None` 表示队列里暂无就绪的派生，调度器仍需等候在途任务。
    pub(super) fn pop(&mut self) -> Option<usize> {
        self.0.pop().map(|(_, id)| id)
    }
}

impl<'a> Order<'a> {
    pub(super) fn new(items: &'a [NixPathInfoItem]) -> Result<Self, BuildError> {
        let ids: HashMap<_, _> = items
            .iter()
            .enumerate()
            .map(|(i, p)| (&p.path, i))
            .collect();
        let mut users = vec![Vec::new(); items.len()];
        for (i, item) in items.iter().enumerate() {
            for dependency in &item.references {
                if let Some(&id) = ids.get(dependency) {
                    users[id].push(i);
                }
            }
        }

        // 非递归 Kosaraju，深闭包不会耗尽调用栈。先按引用边记录退出次序。
        let mut seen = vec![false; items.len()];
        let mut order = Vec::with_capacity(items.len());
        let mut stack = Vec::new();
        for i in 0..items.len() {
            stack.push((i, false));
            while let Some((id, visited)) = stack.pop() {
                if visited {
                    order.push(id);
                } else if !seen[id] {
                    seen[id] = true;
                    stack.push((id, true));
                    for path in &items[id].references {
                        if let Some(&next) = ids.get(path) {
                            stack.push((next, false));
                        }
                    }
                }
            }
        }

        // 逆序沿反向边遍历，同一次遍历可达的未分组路径互相引用。
        let mut groups = Vec::new();
        let mut group_of = vec![usize::MAX; items.len()];
        let mut pending = Vec::new();
        for id in order.into_iter().rev() {
            if group_of[id] != usize::MAX {
                continue;
            }
            let mut group = Group::default();
            pending.push(id);
            while let Some(id) = pending.pop() {
                if group_of[id] == usize::MAX {
                    group_of[id] = groups.len();
                    group.members.push(id);
                    pending.extend(&users[id]);
                }
            }
            group.remaining = group.members.len();
            groups.push(group);
        }
        for (id, paths) in users.into_iter().enumerate() {
            let dependency = group_of[id];
            for path in paths {
                let user = group_of[path];
                if dependency != user {
                    groups[user].dependencies = groups[user]
                        .dependencies
                        .checked_add(1)
                        .context(build_error::Dependencies2)?;
                    groups[dependency].parents.push(user);
                }
            }
        }
        // SCC 编号沿引用方向由小到大。只给已就绪的路径排序，优先检查
        // 仍有最长引用链在等待的依赖，不提前放行环外父项。
        for id in 0..groups.len() {
            groups[id].depth = groups[id]
                .parents
                .iter()
                .try_fold(0usize, |depth, &parent| {
                    debug_assert!(parent < id);
                    let next = groups[parent]
                        .depth
                        .checked_add(1)
                        .context(build_error::Dependencies2)?;
                    Ok::<_, BuildError>(depth.max(next))
                })
                .attach()?;
        }
        let mut ready = Vec::new();
        for group in &mut groups {
            if group.dependencies == 0 {
                ready.append(&mut group.members);
            }
        }
        Ok(Self {
            ids,
            group_of,
            groups,
            ready,
        })
    }

    // 两条不同路径同属一个引用环时彼此可达。其余情况从候选沿反向引用
    // 查找选定输出，复用现有的强连通分量图，跳过编号已小于起点的分支。
    pub(super) fn reaches(&self, output: &StorePath, candidate: usize) -> bool {
        let Some(&output) = self.ids.get(output) else {
            return false;
        };
        if output == candidate {
            return false;
        }
        let target = self.group_of[output];
        let mut pending = vec![self.group_of[candidate]];
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if id == target {
                return true;
            }
            if id > target && seen.insert(id) {
                pending.extend(&self.groups[id].parents);
            }
        }
        false
    }

    /// `None` 表示暂无可启动的任务，完成状态由调度器另外判断。
    pub(super) fn next(&mut self) -> Option<usize> {
        self.ready.pop()
    }

    pub(super) fn complete(&mut self, id: usize) -> Result<(), BuildError> {
        let group = &mut self.groups[self.group_of[id]];
        group.remaining = group
            .remaining
            .checked_sub(1)
            .context(build_error::Dependencies2)?;
        if group.remaining == 0 {
            for parent in mem::take(&mut group.parents) {
                let user = &mut self.groups[parent];
                user.dependencies = user
                    .dependencies
                    .checked_sub(1)
                    .context(build_error::Dependencies2)?;
                if user.dependencies == 0 {
                    self.ready.append(&mut user.members);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{NixPathInfoItem, Order, Ready};

    use crate::nix::filter::NixPathInfoFields;
    use nixcache_core::StorePath;
    fn store_path(name: &str) -> StorePath {
        format!("/nix/store/00000000000000000000000000000000-{name}")
            .parse()
            .unwrap()
    }
    fn item(path: &str, references: &[&str]) -> NixPathInfoItem {
        NixPathInfoItem::try_from(NixPathInfoFields {
            path: store_path(path),
            nar_hash: format!("sha256:{}", "0".repeat(52)).parse().unwrap(),
            nar_size: 1.try_into().unwrap(),
            references: references.iter().map(|v| store_path(v)).collect(),
            ca: None,
            deriver: None,
            registration_time: None,
            signatures: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn prefer_longest_remaining_chain_without_unlocking_a_cycle_early() {
        let items = [
            item("leaf", &[]),
            item("left", &["leaf", "right"]),
            item("right", &["left"]),
            item("parent", &["left"]),
            item("independent", &[]),
            item("root", &["parent"]),
        ];
        let mut order = Order::new(&items).unwrap();
        assert!(order.reaches(&store_path("root"), 0), "多级引用可达");
        assert!(
            order.reaches(&store_path("left"), 2) && order.reaches(&store_path("right"), 1),
            "引用环内互相可达"
        );
        assert!(
            !order.reaches(&store_path("leaf"), 4) && !order.reaches(&store_path("independent"), 0),
            "反向引用和独立分支无效"
        );
        assert!(!order.reaches(&store_path("leaf"), 0), "自身不提供额外权限");
        let mut queue = Ready::default();
        let mut issued = Vec::new();
        while let Some(id) = order.next() {
            issued.push(id);
        }
        issued.sort_unstable();
        assert_eq!(issued, [0, 4]);
        for id in issued.into_iter().rev() {
            queue.push(&order, id);
        }
        assert_eq!(queue.pop(), Some(0));
        order.complete(0).unwrap();
        while let Some(id) = order.next() {
            queue.push(&order, id);
        }
        let first = queue.pop().unwrap();
        assert!([1, 2].contains(&first));
        order.complete(first).unwrap();
        assert_eq!(order.next(), None, "引用环内只完成一条时不能解锁父项");
        let second = queue.pop().unwrap();
        assert_eq!(first.checked_add(second).unwrap(), 3);
        order.complete(second).unwrap();
        assert!(matches!(
            order.complete(second),
            Err(super::BuildError::Dependencies { .. })
        ));
        assert_eq!(order.next(), Some(3));
        assert_eq!(order.next(), None);
        assert_eq!(queue.pop(), Some(4));
        assert_eq!(queue.pop(), None);
    }
}
