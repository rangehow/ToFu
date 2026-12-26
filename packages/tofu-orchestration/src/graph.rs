//! Pure graph topology queries (`GraphNavigator`), Sugiyama/BFS canvas layout,
//! inline-subflow macro expansion, and dry-run plan compilation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::specs::{py_repr, resolve_node_runtime_param, MAX_SUBFLOW_DEPTH};

// ── GraphNavigator ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct GraphNavigator {
    pub nodes: Map<String, Value>,
    pub fwd: Map<String, Value>,
    pub rev: Map<String, Value>,
    id_to_idx: HashMap<String, usize>,
    idx_to_id: Vec<String>,
    /// Number of entries in `nodes` (`0..node_count` preserves `nodes.keys()` tie-break order).
    node_count: usize,
    fwd_adj: Vec<Vec<usize>>,
    rev_adj: Vec<Vec<usize>>,
    is_barrier: Vec<bool>,
}

impl GraphNavigator {
    fn build_index(
        nodes: &Map<String, Value>,
        fwd: &Map<String, Value>,
        rev: &Map<String, Value>,
    ) -> (
        HashMap<String, usize>,
        Vec<String>,
        usize,
        Vec<Vec<usize>>,
        Vec<Vec<usize>>,
        Vec<bool>,
    ) {
        let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(nodes.len());
        let mut idx_to_id: Vec<String> = Vec::with_capacity(nodes.len());
        let mut is_barrier: Vec<bool> = Vec::with_capacity(nodes.len());

        for (id, node) in nodes {
            let idx = idx_to_id.len();
            id_to_idx.insert(id.clone(), idx);
            idx_to_id.push(id.clone());
            let barrier = node
                .as_object()
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                == Some("barrier");
            is_barrier.push(barrier);
        }
        let node_count = idx_to_id.len();

        let intern = |id: &str,
                      id_to_idx: &mut HashMap<String, usize>,
                      idx_to_id: &mut Vec<String>,
                      is_barrier: &mut Vec<bool>|
         -> usize {
            if let Some(&idx) = id_to_idx.get(id) {
                idx
            } else {
                let idx = idx_to_id.len();
                id_to_idx.insert(id.to_owned(), idx);
                idx_to_id.push(id.to_owned());
                is_barrier.push(false);
                idx
            }
        };

        for map in [fwd, rev] {
            for (src, arr) in map {
                intern(src, &mut id_to_idx, &mut idx_to_id, &mut is_barrier);
                if let Some(items) = arr.as_array() {
                    for dst in items.iter().filter_map(Value::as_str) {
                        intern(dst, &mut id_to_idx, &mut idx_to_id, &mut is_barrier);
                    }
                }
            }
        }

        let total = idx_to_id.len();
        let mut fwd_adj = vec![Vec::new(); total];
        let mut rev_adj = vec![Vec::new(); total];
        for (src, arr) in fwd {
            if let (Some(&u), Some(items)) = (id_to_idx.get(src), arr.as_array()) {
                fwd_adj[u].reserve(items.len());
                for dst in items.iter().filter_map(Value::as_str) {
                    if let Some(&v) = id_to_idx.get(dst) {
                        fwd_adj[u].push(v);
                    }
                }
            }
        }
        for (dst, arr) in rev {
            if let (Some(&u), Some(items)) = (id_to_idx.get(dst), arr.as_array()) {
                rev_adj[u].reserve(items.len());
                for src in items.iter().filter_map(Value::as_str) {
                    if let Some(&v) = id_to_idx.get(src) {
                        rev_adj[u].push(v);
                    }
                }
            }
        }
        (
            id_to_idx, idx_to_id, node_count, fwd_adj, rev_adj, is_barrier,
        )
    }

    pub fn from_adjacency(
        nodes: Map<String, Value>,
        fwd: Map<String, Value>,
        rev: Map<String, Value>,
    ) -> Self {
        let (id_to_idx, idx_to_id, node_count, fwd_adj, rev_adj, is_barrier) =
            Self::build_index(&nodes, &fwd, &rev);
        Self {
            nodes,
            fwd,
            rev,
            id_to_idx,
            idx_to_id,
            node_count,
            fwd_adj,
            rev_adj,
            is_barrier,
        }
    }

    pub fn from_edges(nodes: Map<String, Value>, edges: &[Value]) -> Self {
        let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(nodes.len());
        let mut idx_to_id: Vec<String> = Vec::with_capacity(nodes.len());
        let mut is_barrier: Vec<bool> = Vec::with_capacity(nodes.len());
        for (id, node) in &nodes {
            let idx = idx_to_id.len();
            id_to_idx.insert(id.clone(), idx);
            idx_to_id.push(id.clone());
            let barrier = node
                .as_object()
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                == Some("barrier");
            is_barrier.push(barrier);
        }
        let node_count = idx_to_id.len();
        let mut fwd_adj = vec![Vec::new(); node_count];
        let mut rev_adj = vec![Vec::new(); node_count];
        for edge in edges {
            let Some(edge_obj) = edge.as_object() else {
                continue;
            };
            let Some(source) = edge_obj.get("from").and_then(Value::as_str) else {
                continue;
            };
            let Some(target) = edge_obj.get("to").and_then(Value::as_str) else {
                continue;
            };
            if let (Some(&u), Some(&v)) = (id_to_idx.get(source), id_to_idx.get(target)) {
                fwd_adj[u].push(v);
                rev_adj[v].push(u);
            }
        }
        let mut fwd = Map::with_capacity(node_count);
        let mut rev = Map::with_capacity(node_count);
        for (u, node_id) in idx_to_id.iter().enumerate() {
            fwd.insert(
                node_id.clone(),
                Value::Array(
                    fwd_adj[u]
                        .iter()
                        .map(|&v| Value::String(idx_to_id[v].clone()))
                        .collect(),
                ),
            );
            rev.insert(
                node_id.clone(),
                Value::Array(
                    rev_adj[u]
                        .iter()
                        .map(|&v| Value::String(idx_to_id[v].clone()))
                        .collect(),
                ),
            );
        }
        Self {
            nodes,
            fwd,
            rev,
            id_to_idx,
            idx_to_id,
            node_count,
            fwd_adj,
            rev_adj,
            is_barrier,
        }
    }

    #[inline]
    fn fwd_of_idx(&self, idx: usize) -> &[usize] {
        &self.fwd_adj[idx]
    }

    #[inline]
    fn rev_of_idx(&self, idx: usize) -> &[usize] {
        &self.rev_adj[idx]
    }

    #[inline]
    fn node_order(&self, idx: usize) -> usize {
        if idx < self.node_count {
            idx
        } else {
            usize::MAX
        }
    }

    pub fn node_label(&self, node_id: &str) -> String {
        if let Some(node) = self.nodes.get(node_id).and_then(Value::as_object) {
            for field in ["name", "role", "kind"] {
                if let Some(s) = node.get(field).and_then(Value::as_str) {
                    if !s.is_empty() {
                        return s.to_string();
                    }
                }
            }
        }
        node_id.to_string()
    }

    pub fn single_next(&self, node_id: &str) -> Option<String> {
        let &u = self.id_to_idx.get(node_id)?;
        self.fwd_of_idx(u)
            .first()
            .map(|&v| self.idx_to_id[v].clone())
    }

    pub fn find_start(&self) -> Result<String, String> {
        for (node_id, node) in &self.nodes {
            if node
                .as_object()
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                == Some("start")
            {
                return Ok(node_id.clone());
            }
        }
        for (idx, node_id) in self.idx_to_id[..self.node_count].iter().enumerate() {
            if self.rev_of_idx(idx).is_empty() {
                return Ok(node_id.clone());
            }
        }
        Err("no start node and no source node".to_string())
    }

    pub fn reachable(&self, start: &str) -> BTreeSet<String> {
        self.reachable_before(start, None)
    }

    fn reachable_before(&self, start: &str, boundary: Option<&str>) -> BTreeSet<String> {
        if boundary == Some(start) {
            return BTreeSet::new();
        }
        let Some(&start_idx) = self.id_to_idx.get(start) else {
            let mut single = BTreeSet::new();
            single.insert(start.to_owned());
            return single;
        };
        let boundary_idx = boundary.and_then(|b| self.id_to_idx.get(b).copied());
        let mut visited = vec![false; self.idx_to_id.len()];
        let mut stack = vec![start_idx];
        let mut seen = BTreeSet::new();
        while let Some(u) = stack.pop() {
            if boundary_idx == Some(u) || visited[u] {
                continue;
            }
            visited[u] = true;
            seen.insert(self.idx_to_id[u].clone());
            for &v in self.fwd_of_idx(u) {
                if !visited[v] && boundary_idx != Some(v) {
                    stack.push(v);
                }
            }
        }
        seen
    }

    pub fn can_reach(&self, start: &str, target: &str, avoid: &str) -> bool {
        if start == target {
            return true;
        }
        let Some(&start_idx) = self.id_to_idx.get(start) else {
            return false;
        };
        let Some(&target_idx) = self.id_to_idx.get(target) else {
            return false;
        };
        let avoid_idx = if avoid.is_empty() {
            None
        } else {
            self.id_to_idx.get(avoid).copied()
        };
        let mut visited = vec![false; self.idx_to_id.len()];
        let mut stack = vec![start_idx];
        while let Some(u) = stack.pop() {
            if u == target_idx {
                return true;
            }
            if visited[u] || (avoid_idx == Some(u) && u != start_idx) {
                continue;
            }
            visited[u] = true;
            for &v in self.fwd_of_idx(u) {
                if v == target_idx {
                    return true;
                }
                if !visited[v] && avoid_idx != Some(v) {
                    stack.push(v);
                }
            }
        }
        false
    }

    pub fn distance(&self, start: &str, target: &str) -> i64 {
        self.distance_before(start, target, None)
    }

    fn distance_before(&self, start: &str, target: &str, boundary: Option<&str>) -> i64 {
        if boundary == Some(start) {
            return 1 << 30;
        }
        if start == target {
            return 0;
        }
        let Some(&start_idx) = self.id_to_idx.get(start) else {
            return 1 << 30;
        };
        let Some(&target_idx) = self.id_to_idx.get(target) else {
            return 1 << 30;
        };
        let boundary_idx = boundary.and_then(|b| self.id_to_idx.get(b).copied());
        let mut visited = vec![false; self.idx_to_id.len()];
        let mut queue = VecDeque::new();
        visited[start_idx] = true;
        queue.push_back((start_idx, 0_i64));
        while let Some((u, dist)) = queue.pop_front() {
            if boundary_idx == Some(u) {
                continue;
            }
            if u == target_idx {
                return dist;
            }
            for &v in self.fwd_of_idx(u) {
                if !visited[v] {
                    visited[v] = true;
                    queue.push_back((v, dist + 1));
                }
            }
        }
        1 << 30
    }

    fn bfs_distances_from_starts(&self) -> Vec<usize> {
        let mut dist = vec![usize::MAX; self.idx_to_id.len()];
        let mut queue = VecDeque::new();
        for (idx, id) in self.idx_to_id.iter().enumerate() {
            let is_start = self
                .nodes
                .get(id)
                .and_then(Value::as_object)
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                == Some("start");
            if is_start {
                dist[idx] = 0;
                queue.push_back(idx);
            }
        }
        if queue.is_empty() {
            for idx in 0..self.node_count {
                if self.rev_adj[idx].is_empty() {
                    dist[idx] = 0;
                    queue.push_back(idx);
                }
            }
        }
        while let Some(u) = queue.pop_front() {
            let next_d = dist[u].saturating_add(1);
            for &v in self.fwd_of_idx(u) {
                if dist[v] == usize::MAX {
                    dist[v] = next_d;
                    queue.push_back(v);
                }
            }
        }
        dist
    }

    fn can_reach_blocking_set(
        &self,
        start_idx: usize,
        target_idx: usize,
        blocked: &[bool],
    ) -> bool {
        let mut visited = vec![false; self.idx_to_id.len()];
        let mut stack = vec![start_idx];
        while let Some(u) = stack.pop() {
            if u == target_idx {
                return true;
            }
            if blocked[u] || visited[u] {
                continue;
            }
            visited[u] = true;
            for &v in self.fwd_of_idx(u) {
                if v == target_idx || (!blocked[v] && !visited[v]) {
                    stack.push(v);
                }
            }
        }
        false
    }

    pub fn loop_parts(&self, loop_id: &str) -> (Option<String>, Option<String>) {
        let Some(&loop_idx) = self.id_to_idx.get(loop_id) else {
            return (None, None);
        };
        let successors = self.fwd_of_idx(loop_idx);
        // Identify outer/enclosing loop headers (other `loop` control nodes strictly
        // closer to the graph start than `loop_id`) so an inner loop's exit edge
        // cannot bounce through an outer loop's back-edge and be misclassified as body.
        let dists = self.bfs_distances_from_starts();
        let my_dist = dists[loop_idx];
        let mut blocked = vec![false; self.idx_to_id.len()];
        blocked[loop_idx] = true;
        for (idx, id) in self.idx_to_id.iter().enumerate() {
            if idx == loop_idx {
                continue;
            }
            let is_loop = self
                .nodes
                .get(id)
                .and_then(Value::as_object)
                .is_some_and(|o| {
                    o.get("type").and_then(Value::as_str) == Some("control")
                        && o.get("kind").and_then(Value::as_str) == Some("loop")
                });
            if is_loop && dists[idx] < my_dist {
                blocked[idx] = true;
            }
        }

        let mut body: Option<usize> = None;
        let mut exit_node: Option<usize> = None;
        for &succ in successors {
            if self.can_reach_blocking_set(succ, loop_idx, &blocked) {
                if body.is_none() {
                    body = Some(succ);
                }
            } else if exit_node.is_none() {
                exit_node = Some(succ);
            }
        }
        if body.is_none() {
            body = successors.first().copied();
        }
        if exit_node.is_none() {
            exit_node = successors.iter().copied().find(|&s| Some(s) != body);
        }
        (
            body.map(|i| self.idx_to_id[i].clone()),
            exit_node.map(|i| self.idx_to_id[i].clone()),
        )
    }

    pub fn find_loop_planner(&self, loop_id: &str, body_entry: Option<&str>) -> Option<String> {
        let &loop_idx = self.id_to_idx.get(loop_id)?;
        for &pred_idx in self.rev_of_idx(loop_idx) {
            let pred = self.idx_to_id[pred_idx].as_str();
            let is_role = self
                .nodes
                .get(pred)
                .and_then(Value::as_object)
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("role");
            if !is_role {
                continue;
            }
            if let Some(entry) = body_entry {
                if !entry.is_empty() && self.can_reach(entry, pred, loop_id) {
                    continue;
                }
            }
            return Some(pred.to_string());
        }
        None
    }

    pub fn find_common_barrier(&self, branches: &[String]) -> Option<String> {
        self.find_common_barrier_before(branches, None)
    }

    /// Rank common nodes without following feedback into another iteration.
    /// Computes single-source BFS distances from `branches[0]` once and
    /// intersects remaining branches with integer reachability sweeps.
    pub(crate) fn find_common_barrier_before(
        &self,
        branches: &[String],
        boundary: Option<&str>,
    ) -> Option<String> {
        if branches.is_empty() {
            return None;
        }
        let first_branch = &branches[0];
        if boundary == Some(first_branch.as_str()) {
            return None;
        }
        let Some(&first_idx) = self.id_to_idx.get(first_branch.as_str()) else {
            // Unindexed branch only reaches itself; common iff every branch equals it.
            return branches
                .iter()
                .all(|b| b == first_branch)
                .then(|| first_branch.clone());
        };
        let boundary_idx = boundary.and_then(|b| self.id_to_idx.get(b).copied());
        let total = self.idx_to_id.len();

        // Single BFS from `first_branch` yields both its reachable set AND
        // exact shortest-path distances to every reachable candidate.
        let mut dist_from_first = vec![1_i64 << 30; total];
        let mut common_count = vec![0usize; total];
        let mut queue = VecDeque::new();
        dist_from_first[first_idx] = 0;
        common_count[first_idx] = 1;
        queue.push_back(first_idx);
        let mut first_reachable: Vec<usize> = Vec::new();
        while let Some(u) = queue.pop_front() {
            first_reachable.push(u);
            let next_dist = dist_from_first[u] + 1;
            for &v in self.fwd_of_idx(u) {
                if boundary_idx != Some(v) && common_count[v] == 0 {
                    common_count[v] = 1;
                    dist_from_first[v] = next_dist;
                    queue.push_back(v);
                }
            }
        }

        // Reuse one stamp array and one stack across all remaining branches.
        let mut stamp_seen = vec![0usize; total];
        let mut stack: Vec<usize> = Vec::new();
        for (offset, branch) in branches[1..].iter().enumerate() {
            if boundary == Some(branch.as_str()) {
                return None;
            }
            let &b_idx = self.id_to_idx.get(branch.as_str())?;
            let stamp = offset + 1;
            let expected_prev = stamp;
            let mut survivors = 0usize;
            stack.clear();
            stack.push(b_idx);
            while let Some(u) = stack.pop() {
                if boundary_idx == Some(u) || stamp_seen[u] == stamp {
                    continue;
                }
                stamp_seen[u] = stamp;
                if common_count[u] == expected_prev {
                    common_count[u] = expected_prev + 1;
                    survivors += 1;
                }
                for &v in self.fwd_of_idx(u) {
                    if boundary_idx != Some(v) && stamp_seen[v] != stamp {
                        stack.push(v);
                    }
                }
            }
            if survivors == 0 {
                return None;
            }
        }

        let target_count = branches.len();
        let mut best_barrier: Option<(i64, usize, usize)> = None;
        let mut best_any: Option<(i64, usize, usize)> = None;
        for u in first_reachable {
            if common_count[u] != target_count {
                continue;
            }
            let key = (dist_from_first[u], self.node_order(u), u);
            if self.is_barrier[u] {
                if best_barrier.is_none_or(|best| (key.0, key.1) < (best.0, best.1)) {
                    best_barrier = Some(key);
                }
            } else if best_barrier.is_none()
                && best_any.is_none_or(|best| (key.0, key.1) < (best.0, best.1))
            {
                best_any = Some(key);
            }
        }

        best_barrier
            .or(best_any)
            .map(|(_, _, idx)| self.idx_to_id[idx].clone())
    }
}

// ── Canvas layout (_layout) ──────────────────────────────────────────

fn is_finite_coord(val: Option<&Value>) -> bool {
    let Some(v) = val else {
        return false;
    };
    if v.is_boolean() {
        return false;
    }
    match v.as_f64() {
        Some(f) => f.is_finite(),
        None => false,
    }
}

pub fn has_definition_layout(defn: &Value) -> bool {
    let Some(nodes) = defn
        .as_object()
        .and_then(|o| o.get("nodes"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    nodes.iter().all(|node| {
        node.as_object()
            .and_then(|o| o.get("pos"))
            .and_then(Value::as_object)
            .is_some_and(|pos| is_finite_coord(pos.get("x")) && is_finite_coord(pos.get("y")))
    })
}

pub fn layout_definition_in_place(defn: &mut Value, x_gap: i64, y_gap: i64, x0: i64, y0: i64) {
    let Some(obj) = defn.as_object_mut() else {
        return;
    };
    let nodes_snapshot: Vec<Value> = match obj.get("nodes").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.clone(),
        _ => return,
    };
    let edges_snapshot: Vec<Value> = obj
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let ids: Vec<String> = nodes_snapshot
        .iter()
        .filter_map(|n| n.as_object())
        .filter_map(|o| o.get("id").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut indeg: HashMap<&str, usize> = ids.iter().map(|id| (id.as_str(), 0)).collect();
    let mut adj: HashMap<&str, Vec<&str>> =
        ids.iter().map(|id| (id.as_str(), Vec::new())).collect();

    for e in &edges_snapshot {
        let Some(eo) = e.as_object() else {
            continue;
        };
        let (Some(s), Some(d)) = (
            eo.get("from").and_then(Value::as_str),
            eo.get("to").and_then(Value::as_str),
        ) else {
            continue;
        };
        if id_set.contains(s) && id_set.contains(d) {
            adj.entry(s).or_default().push(d);
            *indeg.entry(d).or_insert(0) += 1;
        }
    }

    let mut seeds: Vec<&str> = Vec::new();
    for n in &nodes_snapshot {
        let Some(no) = n.as_object() else {
            continue;
        };
        let Some(nid) = no
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let is_start = no.get("kind").and_then(Value::as_str) == Some("start");
        let is_source = indeg.get(nid).copied().unwrap_or(0) == 0;
        if is_start || is_source {
            seeds.push(nid);
        }
    }
    if seeds.is_empty() && !ids.is_empty() {
        seeds.push(ids[0].as_str());
    }

    let mut layer: HashMap<&str, usize> = HashMap::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    for sid in seeds {
        layer.insert(sid, 0);
        queue.push_back(sid);
    }
    while let Some(u) = queue.pop_front() {
        let u_layer = layer[u];
        if let Some(neighbors) = adj.get(u) {
            for &v in neighbors {
                if !layer.contains_key(v) {
                    layer.insert(v, u_layer + 1);
                    queue.push_back(v);
                }
            }
        }
    }

    let max_layer = layer.values().copied().max().unwrap_or(0);
    for id in &ids {
        layer.entry(id.as_str()).or_insert(max_layer + 1);
    }

    let mut by_layer: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for id in &ids {
        let lyr = layer[id.as_str()];
        by_layer.entry(lyr).or_default().push(id.as_str());
    }

    let mut undirected: HashMap<&str, Vec<&str>> =
        ids.iter().map(|id| (id.as_str(), Vec::new())).collect();
    for e in &edges_snapshot {
        let Some(eo) = e.as_object() else {
            continue;
        };
        let (Some(s), Some(d)) = (
            eo.get("from").and_then(Value::as_str),
            eo.get("to").and_then(Value::as_str),
        ) else {
            continue;
        };
        if id_set.contains(s) && id_set.contains(d) && s != d {
            undirected.entry(s).or_default().push(d);
            undirected.entry(d).or_default().push(s);
        }
    }

    let mut order: HashMap<&str, usize> = HashMap::new();
    for members in by_layer.values() {
        for (i, &nid) in members.iter().enumerate() {
            order.insert(nid, i);
        }
    }

    let layers_sorted: Vec<usize> = by_layer.keys().copied().collect();
    for sweep in 0..4 {
        let going_down = sweep % 2 == 0;
        let seq: Vec<usize> = if going_down {
            layers_sorted.clone()
        } else {
            layers_sorted.iter().rev().copied().collect()
        };
        for lyr in seq {
            let adj_lyr: Option<usize> = if going_down {
                lyr.checked_sub(1)
            } else {
                Some(lyr + 1)
            };
            let members = by_layer.get(&lyr).cloned().unwrap_or_default();
            let mut keyed: Vec<(f64, usize, &str)> = Vec::with_capacity(members.len());
            for nid in members {
                let mut refs: Vec<usize> = Vec::new();
                if let Some(target_lyr) = adj_lyr {
                    if let Some(nbrs) = undirected.get(nid) {
                        for &v in nbrs {
                            if layer.get(v).copied() == Some(target_lyr) {
                                refs.push(order[v]);
                            }
                        }
                    }
                }
                let bary = if refs.is_empty() {
                    order[nid] as f64
                } else {
                    refs.iter().sum::<usize>() as f64 / refs.len() as f64
                };
                keyed.push((bary, order[nid], nid));
            }
            keyed.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(b.2))
            });
            let new_members: Vec<&str> = keyed.into_iter().map(|(_, _, nid)| nid).collect();
            for (i, &nid) in new_members.iter().enumerate() {
                order.insert(nid, i);
            }
            by_layer.insert(lyr, new_members);
        }
    }

    let widest = by_layer.values().map(Vec::len).max().unwrap_or(1) as i64;
    let mut positions: HashMap<String, Value> = HashMap::new();
    for lyr in &layers_sorted {
        let members = &by_layer[lyr];
        let offset = (widest - members.len() as i64) * x_gap / 2;
        for (i, &nid) in members.iter().enumerate() {
            positions.insert(
                nid.to_string(),
                json!({
                    "x": x0 + offset + (i as i64) * x_gap,
                    "y": y0 + (*lyr as i64) * y_gap,
                }),
            );
        }
    }

    if let Some(nodes_mut) = obj.get_mut("nodes").and_then(Value::as_array_mut) {
        // Match Python's `id_to_node = {n.get('id'): n ...}`: last node with a given id gets pos.
        let mut last_idx_by_id: HashMap<String, usize> = HashMap::new();
        for (idx, n) in nodes_mut.iter().enumerate() {
            if let Some(nid) = n
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
            {
                last_idx_by_id.insert(nid.to_string(), idx);
            }
        }
        for (nid, pos) in positions {
            if let Some(&idx) = last_idx_by_id.get(&nid) {
                if let Some(no) = nodes_mut[idx].as_object_mut() {
                    no.insert("pos".into(), pos);
                }
            }
        }
    }
}

pub fn project_definition_layout(defn: &Value) -> Value {
    let mut projected = defn.clone();
    if !has_definition_layout(&projected) {
        layout_definition_in_place(&mut projected, 230, 150, 40, 30);
    }
    projected
}

// ── Inline-subflow macro expansion (_subflow_expansion) ──────────────

pub fn expand_subflows(
    definition: &Value,
    resolved_refs: &Map<String, Value>,
    depth: usize,
) -> Result<Value, String> {
    use tofu_contracts::orchestration_subflow::{self, SubflowExpansionError};

    orchestration_subflow::expand_subflows(definition, resolved_refs, depth, &|result| {
        layout_definition_in_place(result, 230, 150, 40, 30);
    })
    .map_err(|error| match error {
        SubflowExpansionError::Depth => {
            format!("subflow nesting exceeds MAX_SUBFLOW_DEPTH ({MAX_SUBFLOW_DEPTH})")
        }
        SubflowExpansionError::InvalidReference { node, reference } => format!(
            "subflow {} ref {} did not resolve to a definition",
            py_repr(&node),
            py_repr(&reference),
        ),
        SubflowExpansionError::UnresolvedReference { node, reference } => format!(
            "subflow {} has a ref {} but no resolver was supplied to expand it",
            py_repr(&node),
            py_repr(&reference),
        ),
        SubflowExpansionError::InconsistentBranchEdges => {
            "subflow expansion could not preserve ordered branch edges".to_owned()
        }
    })
}

// ── Dry-run plan compiler (plan) ─────────────────────────────────────

pub fn compile_plan(definition: &Value) -> Value {
    let verdict = crate::validation::validate_definition(definition, 0, &BTreeSet::new());
    if verdict.get("ok").and_then(Value::as_bool) != Some(true) {
        let err_str = verdict
            .get("errors")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        return json!({
            "ok": false,
            "steps": [],
            "error": err_str,
        });
    }

    let expanded = match expand_subflows(definition, &Map::new(), 0) {
        Ok(d) => d,
        Err(err) => {
            return json!({
                "ok": false,
                "steps": [],
                "error": format!("subflow: {err}"),
            });
        }
    };

    let mut nodes_map = Map::new();
    if let Some(nodes) = expanded.get("nodes").and_then(Value::as_array) {
        for node in nodes {
            if let Some(id) = node.get("id").and_then(Value::as_str) {
                nodes_map.insert(id.to_string(), node.clone());
            }
        }
    }
    let edges = expanded
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let navigator = GraphNavigator::from_edges(nodes_map.clone(), &edges);
    let mut current = match navigator.find_start() {
        Ok(start) => Some(start),
        Err(e) => {
            return json!({
                "ok": false,
                "steps": [],
                "error": e,
            });
        }
    };

    let mut steps: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut guard: usize = 0;
    let limit = nodes_map.len() * 3;

    while let Some(cur) = current.clone() {
        if guard >= limit {
            break;
        }
        guard += 1;
        if seen.contains(&cur) {
            steps.push(json!({"node_id": cur, "action": "loop-back"}));
            break;
        }
        seen.insert(cur.clone());
        let Some(node) = nodes_map.get(&cur) else {
            break;
        };
        let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
        let kind = node.get("kind").and_then(Value::as_str);
        if node_type == "role" {
            steps.push(json!({
                "node_id": cur,
                "role": node.get("role").cloned().unwrap_or(Value::Null),
                "action": "run-agent",
            }));
        } else if node_type == "subflow" {
            steps.push(json!({
                "node_id": cur,
                "role": node.get("role").cloned().unwrap_or(Value::Null),
                "action": "run-subflow",
                "scope": resolve_node_runtime_param(node, "scope"),
            }));
        } else if kind == Some("artifact") {
            steps.push(json!({
                "node_id": cur,
                "kind": "artifact",
                "action": "declare-deliverable",
                "path": resolve_node_runtime_param(node, "path"),
            }));
        } else if kind == Some("human") {
            let mode = resolve_node_runtime_param(node, "mode");
            let mode_str = mode.as_str().unwrap_or("");
            steps.push(json!({
                "node_id": cur,
                "kind": "human",
                "action": format!("human-{mode_str}"),
            }));
        } else {
            let kind_val = node.get("kind").cloned().unwrap_or(Value::Null);
            steps.push(json!({
                "node_id": cur,
                "kind": kind_val.clone(),
                "action": kind_val,
            }));
        }
        if kind == Some("stop") {
            break;
        }
        current = navigator.single_next(&cur);
    }

    json!({
        "ok": true,
        "steps": steps,
        "error": Value::Null,
    })
}

// ── Dynamic fanout expansion validation & DAG check (fanout_runtime) ──

pub fn validate_fanout_expansion_specs(text: &str) -> Result<Value, String> {
    if text.len() > 64 * 1024 {
        return Err("fanout expansion exceeds 64 KiB".to_string());
    }
    let rows_val: Value =
        serde_json::from_str(text).map_err(|_| "fanout requires a JSON task array".to_string())?;
    let Some(rows) = rows_val.as_array() else {
        return Err("fanout requires a nonempty task array".to_string());
    };
    if rows.is_empty() {
        return Err("fanout requires a nonempty task array".to_string());
    }

    const ALLOWED_KEYS: &[&str] = &[
        "id",
        "role",
        "objective",
        "context",
        "depends_on",
        "model_override",
        "tools",
    ];

    let mut specs: Vec<Value> = Vec::with_capacity(rows.len());
    let mut ids_set: BTreeSet<String> = BTreeSet::new();
    let mut objectives_set: BTreeSet<String> = BTreeSet::new();
    let mut deps_by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err("invalid fanout task fields".to_string());
        };
        if obj.keys().any(|k| !ALLOWED_KEYS.contains(&k.as_str())) {
            return Err("invalid fanout task fields".to_string());
        }
        let Some(identity) = obj.get("id").and_then(Value::as_str) else {
            return Err("fanout task requires a bounded id".to_string());
        };
        if identity.trim().is_empty() || identity.chars().count() > 128 {
            return Err("fanout task requires a bounded id".to_string());
        }

        let role = match obj.get("role") {
            None => "general",
            Some(v) => match v.as_str() {
                Some(s) if !s.is_empty() && s.chars().count() <= 128 => s,
                _ => {
                    return Err("invalid fanout task identity, context or dependencies".to_string())
                }
            },
        };
        let objective = match obj.get("objective").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s,
            _ => return Err("invalid fanout task identity, context or dependencies".to_string()),
        };
        let context = match obj.get("context") {
            None => "",
            Some(v) => match v.as_str() {
                Some(s) if s.chars().count() <= 4000 => s,
                _ => {
                    return Err("invalid fanout task identity, context or dependencies".to_string())
                }
            },
        };
        let deps: Vec<String> = match obj.get("depends_on") {
            None => Vec::new(),
            Some(v) => {
                let Some(arr) = v.as_array() else {
                    return Err("invalid fanout task identity, context or dependencies".to_string());
                };
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(
                            "invalid fanout task identity, context or dependencies".to_string()
                        );
                    };
                    out.push(s.to_string());
                }
                out
            }
        };

        let mut role_params = Map::new();
        for key in ["objective", "model_override", "tools"] {
            if let Some(val) = obj.get(key) {
                role_params.insert(key.into(), val.clone());
            }
        }
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        crate::specs::validate_role_params(
            role,
            identity,
            &role_params,
            "",
            &mut errors,
            &mut warnings,
        );
        if !errors.is_empty() {
            let joined = errors
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(joined);
        }

        let model_override = obj
            .get("model_override")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tools_val = obj.get("tools").cloned().unwrap_or(Value::Null);

        ids_set.insert(identity.to_string());
        objectives_set.insert(objective.trim().to_lowercase());
        deps_by_id.insert(identity.to_string(), deps.clone());

        specs.push(json!({
            "id": identity,
            "role": role,
            "objective": objective,
            "context": context,
            "depends_on": deps,
            "model_override": model_override,
            "tools": tools_val,
        }));
    }

    if objectives_set.len() != specs.len() {
        return Err("fanout tasks must have distinct objectives".to_string());
    }
    if ids_set.len() != specs.len()
        || deps_by_id
            .values()
            .any(|deps| deps.iter().any(|d| !ids_set.contains(d)))
    {
        return Err("fanout contains duplicate ids or unknown dependencies".to_string());
    }

    // Kahn's algorithm cycle check matching packages/tofu-orchestration/src
    let mut in_degree: BTreeMap<String, usize> = ids_set.iter().map(|id| (id.clone(), 0)).collect();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, deps) in &deps_by_id {
        for dep in deps {
            if ids_set.contains(dep) {
                *in_degree.entry(id.clone()).or_insert(0) += 1;
                dependents.entry(dep.clone()).or_default().push(id.clone());
            }
        }
    }
    let mut remaining: BTreeSet<String> = ids_set;
    while !remaining.is_empty() {
        let wave: Vec<String> = remaining
            .iter()
            .filter(|id| in_degree.get(*id).copied().unwrap_or(0) == 0)
            .cloned()
            .collect();
        if wave.is_empty() {
            let cycle_ids: Vec<String> = remaining.into_iter().collect();
            return Err(format!(
                "Cycle detected in dependency graph — cannot schedule. Involved IDs: {}",
                crate::specs::py_str_list_repr(&cycle_ids)
            ));
        }
        for sid in wave {
            remaining.remove(&sid);
            if let Some(children) = dependents.get(&sid) {
                for child in children {
                    if let Some(deg) = in_degree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
        }
    }

    Ok(Value::Array(specs))
}

#[cfg(test)]
mod graph_perf_tests {
    use super::*;

    #[test]
    fn navigator_1000_node_fanout_common_barrier_parity_and_speed() {
        let mut nodes = Map::new();
        let mut edges = Vec::new();
        nodes.insert("start".into(), json!({"id": "start", "kind": "start"}));
        let mut branches = Vec::with_capacity(500);
        // 500 parallel branches, each 2 hops long -> 1,002 nodes converging on barrier_near -> barrier_far.
        for i in 0..500usize {
            let b = format!("b_{i:04}");
            let m = format!("m_{i:04}");
            nodes.insert(b.clone(), json!({"id": b, "kind": "step"}));
            nodes.insert(m.clone(), json!({"id": m, "kind": "step"}));
            edges.push(json!({"from": "start", "to": b}));
            edges.push(json!({"from": b, "to": m}));
            edges.push(json!({"from": m, "to": "barrier_near"}));
            branches.push(b);
        }
        nodes.insert(
            "barrier_near".into(),
            json!({"id": "barrier_near", "kind": "barrier"}),
        );
        nodes.insert(
            "barrier_far".into(),
            json!({"id": "barrier_far", "kind": "barrier"}),
        );
        edges.push(json!({"from": "barrier_near", "to": "barrier_far"}));

        let nav = GraphNavigator::from_edges(nodes, &edges);
        let started = std::time::Instant::now();
        let common = nav.find_common_barrier(&branches);
        let elapsed = started.elapsed();

        assert_eq!(common.as_deref(), Some("barrier_near"));
        assert_eq!(nav.distance("b_0000", "barrier_near"), 2);
        assert_eq!(nav.distance("b_0000", "barrier_far"), 3);
        assert!(nav.can_reach("start", "barrier_far", ""));
        assert!(!nav.can_reach("start", "barrier_far", "barrier_near"));
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "1,000-node fanout common barrier took {elapsed:?}"
        );
    }
}
