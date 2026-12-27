//! 已核实的运行引用决定交付顺序。先合并引用环，再按实际完成事件唤醒引用方。
use std::{collections::HashMap, mem};

use crate::nix::filter::NixPathInfoItem;

#[derive(Default)]
struct Group {
    members: Vec<usize>,
    remaining: usize,
    dependencies: usize,
    parents: Vec<usize>,
}

pub(super) struct Order {
    group_of: Vec<usize>,
    groups: Vec<Group>,
    ready: Vec<usize>,
}

impl Order {
    pub(super) fn new(items: &[NixPathInfoItem]) -> Self {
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
                    groups[user].dependencies += 1;
                    groups[dependency].parents.push(user);
                }
            }
        }
        let mut ready = Vec::new();
        for group in &mut groups {
            if group.dependencies == 0 {
                ready.append(&mut group.members);
            }
        }
        Self {
            group_of,
            groups,
            ready,
        }
    }

    pub(super) fn next(&mut self) -> Option<usize> {
        self.ready.pop()
    }

    pub(super) fn complete(&mut self, id: usize) {
        let group = &mut self.groups[self.group_of[id]];
        group.remaining -= 1;
        if group.remaining == 0 {
            for parent in mem::take(&mut group.parents) {
                let user = &mut self.groups[parent];
                user.dependencies -= 1;
                if user.dependencies == 0 {
                    self.ready.append(&mut user.members);
                }
            }
        }
    }
}
