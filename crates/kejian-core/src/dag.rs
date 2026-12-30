//! 任务/项目依赖 DAG 环检测（SPEC §4.3：写入前拒绝成环）。
//!
//! 混合节点图：节点 = `(entity_type, id)`（`task:<uuid>` / `project:<uuid>`），
//! 边 = `task_dependencies` 行（predecessor → successor）。提供：
//! - [`ensure_acyclic`]：拟新增一条边后的全图环检测（Kahn 拓扑排序实现，
//!   不留路径；先调 [`find_cycle`] 可拿到路径描述）；
//! - [`find_cycle`]：DFS 三色标记，返回成环节点路径（供
//!   `KejianError::DependencyCycle(路径描述)`）；
//! - [`topological_order`]：Kahn 拓扑序（`kejian-sched` CPM 用）。

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

use uuid::Uuid;

use crate::error::{KejianError, KejianResult};

/// DAG 节点引用：`(entity_type, id)`，`entity_type ∈ {task, project}`。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct NodeRef {
    pub entity_type: String,
    pub id: Uuid,
}

impl NodeRef {
    pub fn new(entity_type: &str, id: Uuid) -> Self {
        NodeRef {
            entity_type: entity_type.to_string(),
            id,
        }
    }

    pub fn task(id: Uuid) -> Self {
        Self::new("task", id)
    }

    pub fn project(id: Uuid) -> Self {
        Self::new("project", id)
    }
}

impl fmt::Display for NodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.entity_type, self.id)
    }
}

/// 一条依赖边（`task_dependencies` 行的方向抽象）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Edge {
    pub predecessor: NodeRef,
    pub successor: NodeRef,
}

impl Edge {
    pub fn new(predecessor: NodeRef, successor: NodeRef) -> Self {
        Edge {
            predecessor,
            successor,
        }
    }
}

/// 拟写入 `candidate` 后整图是否仍无环。成环 → `KejianError::DependencyCycle`
///（附 DFS 找到的环路路径描述，如 `task(a) -> task(b) -> task(a)`）。
pub fn ensure_acyclic(existing: &[Edge], candidate: &Edge) -> KejianResult<()> {
    let mut edges: Vec<Edge> = existing.to_vec();
    edges.push(candidate.clone());
    if let Some(cycle) = find_cycle(&edges) {
        return Err(KejianError::DependencyCycle(path_description(&cycle)));
    }
    Ok(())
}

/// DFS 三色标记找环（返回成环路径，首尾同一节点；无环返回 `None`）。
///
/// 自环（predecessor == successor 的边）也会被捕获（路径 `[a, a]`）。
pub fn find_cycle(edges: &[Edge]) -> Option<Vec<NodeRef>> {
    let mut adjacency: BTreeMap<&NodeRef, BTreeSet<&NodeRef>> = BTreeMap::new();
    for edge in edges {
        adjacency
            .entry(&edge.predecessor)
            .or_default()
            .insert(&edge.successor);
        adjacency.entry(&edge.successor).or_default();
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Color {
        White,
        Gray,
        Black,
    }
    let mut color: BTreeMap<&NodeRef, Color> =
        adjacency.keys().map(|k| (*k, Color::White)).collect();
    let mut path: Vec<&NodeRef> = Vec::new();

    fn dfs<'a>(
        node: &'a NodeRef,
        adjacency: &BTreeMap<&'a NodeRef, BTreeSet<&'a NodeRef>>,
        color: &mut BTreeMap<&'a NodeRef, Color>,
        path: &mut Vec<&'a NodeRef>,
    ) -> Option<Vec<NodeRef>> {
        color.insert(node, Color::Gray);
        path.push(node);
        if let Some(nexts) = adjacency.get(node) {
            for next in nexts {
                match color.get(next).copied().unwrap_or(Color::White) {
                    Color::White => {
                        if let Some(cycle) = dfs(next, adjacency, color, path) {
                            return Some(cycle);
                        }
                    }
                    Color::Gray => {
                        // 回边：path 中从 next 首次出现处到当前节点即为环。
                        let pos = path.iter().position(|n| *n == *next)?;
                        let mut cycle: Vec<NodeRef> =
                            path[pos..].iter().map(|n| (*n).clone()).collect();
                        cycle.push((*next).clone());
                        return Some(cycle);
                    }
                    Color::Black => {}
                }
            }
        }
        path.pop();
        color.insert(node, Color::Black);
        None
    }

    let roots: Vec<&NodeRef> = adjacency.keys().copied().collect();
    for root in roots {
        if color.get(root).copied().unwrap_or(Color::White) == Color::White
            && let Some(cycle) = dfs(root, &adjacency, &mut color, &mut path)
        {
            return Some(cycle);
        }
    }
    None
}

/// Kahn 拓扑排序（无环 → 拓扑序；有环 → `None`）。`kejian-sched` 的 CPM
/// 前置计算用。同层节点按 `NodeRef` 序排序，输出确定。
pub fn topological_order(edges: &[Edge]) -> Option<Vec<NodeRef>> {
    let mut nodes: BTreeSet<NodeRef> = BTreeSet::new();
    let mut in_degree: BTreeMap<NodeRef, usize> = BTreeMap::new();
    let mut successors: BTreeMap<NodeRef, Vec<NodeRef>> = BTreeMap::new();
    for edge in edges {
        nodes.insert(edge.predecessor.clone());
        nodes.insert(edge.successor.clone());
        successors
            .entry(edge.predecessor.clone())
            .or_default()
            .push(edge.successor.clone());
        *in_degree.entry(edge.successor.clone()).or_default() += 1;
    }
    for node in &nodes {
        in_degree.entry(node.clone()).or_insert(0);
    }
    let mut ready: Vec<NodeRef> = nodes
        .iter()
        .filter(|n| in_degree.get(*n).copied().unwrap_or(0) == 0)
        .cloned()
        .collect();
    ready.sort();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(node) = ready.first().cloned() {
        ready.remove(0);
        order.push(node.clone());
        if let Some(succs) = successors.get(&node).cloned() {
            for succ in succs {
                if let Some(d) = in_degree.get_mut(&succ) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        ready.push(succ);
                    }
                }
            }
            ready.sort();
        }
    }
    if order.len() == nodes.len() {
        Some(order)
    } else {
        None
    }
}

fn path_description(cycle: &[NodeRef]) -> String {
    cycle
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(" -> ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tid(seed: u64) -> Uuid {
        Uuid::from_u64_pair(seed, seed)
    }

    #[test]
    fn linear_chain_is_acyclic() {
        let a = NodeRef::task(tid(1));
        let b = NodeRef::task(tid(2));
        let c = NodeRef::task(tid(3));
        let edges = vec![Edge::new(a.clone(), b.clone()), Edge::new(b.clone(), c.clone())];
        assert!(find_cycle(&edges).is_none());
        assert_eq!(topological_order(&edges), Some(vec![a, b, c]));
    }

    #[test]
    fn mixed_task_project_cycle_detected_with_path() {
        let t1 = NodeRef::task(tid(1));
        let t2 = NodeRef::task(tid(2));
        let p1 = NodeRef::project(tid(3));
        let edges = vec![
            Edge::new(t1.clone(), t2.clone()),
            Edge::new(t2.clone(), p1.clone()),
            Edge::new(p1.clone(), t1.clone()),
        ];
        let cycle = find_cycle(&edges).expect("cycle");
        assert_eq!(cycle.first(), cycle.last());
        assert_eq!(cycle.len(), 4);

        // ensure_acyclic 报 DependencyCycle 且信息含路径。
        let err = ensure_acyclic(&edges[..2], &Edge::new(p1.clone(), t1.clone())).unwrap_err();
        match err {
            KejianError::DependencyCycle(desc) => {
                assert!(desc.contains(" -> "), "desc: {desc}");
                assert!(desc.contains("task("), "desc: {desc}");
                assert!(desc.contains("project("), "desc: {desc}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn candidate_edge_completing_cycle_is_rejected() {
        let a = NodeRef::task(tid(10));
        let b = NodeRef::task(tid(11));
        let existing = vec![Edge::new(a.clone(), b.clone())];
        assert!(ensure_acyclic(&existing, &Edge::new(b.clone(), a.clone())).is_err());
        // 反向再加不冲突的节点没问题。
        let c = NodeRef::task(tid(12));
        assert!(ensure_acyclic(&existing, &Edge::new(b.clone(), c.clone())).is_ok());
    }

    #[test]
    fn self_loop_is_a_cycle() {
        let a = NodeRef::task(tid(20));
        let err = ensure_acyclic(&[], &Edge::new(a.clone(), a.clone())).unwrap_err();
        assert!(matches!(err, KejianError::DependencyCycle(_)));
        assert!(topological_order(&[Edge::new(a.clone(), a.clone())]).is_none());
    }

    #[test]
    fn diamond_is_fine() {
        let a = NodeRef::task(tid(1));
        let b = NodeRef::task(tid(2));
        let c = NodeRef::task(tid(3));
        let d = NodeRef::task(tid(4));
        let edges = vec![
            Edge::new(a.clone(), b.clone()),
            Edge::new(a.clone(), c.clone()),
            Edge::new(b.clone(), d.clone()),
            Edge::new(c.clone(), d.clone()),
        ];
        assert!(find_cycle(&edges).is_none());
        let order = topological_order(&edges).unwrap();
        assert_eq!(order.first(), Some(&a));
        assert_eq!(order.last(), Some(&d));
    }
}
