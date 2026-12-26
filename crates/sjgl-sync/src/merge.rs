//! 字段级 3-way 合并与文本行级 diff（纯函数，零 I/O）。
//!
//! - [`merge_fields`]：对三个 JSON 载荷做字段级三方合并。
//!   单边修改的字段自动采纳；双边改成不同值（含一方删除、另一方修改）
//!   输出到冲突字段名清单，**绝不静默丢数据**（冲突字段在返回的合并值中
//!   暂取 remote，调用方在清单非空时不应把返回值当作最终态落库）。
//! - [`merge_payloads`]：在 [`merge_fields`] 之上对文本类字段（`body` 等）
//!   追加行级 3-way：双边改的是**不同行**时自动合并（该字段从冲突清单
//!   中消解），同一行双边改得不同才保留为冲突。
//! - [`text_merge`]：文本行级 3-way 合并，自实现 LCS 行 diff，不引外部
//!   diff 库。冲突块以 diff3 风格标记写入合并文本并返回 [`ConflictMark`]。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 约定按文本（行级 diff）处理的字段名。
pub const TEXT_FIELD_KEYS: &[&str] = &["body", "body_plain", "summary", "description"];

/// 根载荷（非对象）整体冲突时使用的伪字段名。
pub const ROOT_FIELD: &str = "(payload)";

/// 删除 vs 修改冲突时使用的伪字段名。
pub const DELETE_FIELD: &str = "(delete)";

/// 判断字段是否应按文本做行级 diff/合并：
/// 命中 [`TEXT_FIELD_KEYS`]，或三方值都是字符串且任意一方包含换行。
pub fn is_text_field(key: &str, base: &Value, local: &Value, remote: &Value) -> bool {
    if TEXT_FIELD_KEYS.contains(&key) {
        return true;
    }
    let all_str = [base, local, remote]
        .iter()
        .all(|v| v.as_str().is_some());
    all_str
        && [base, local, remote]
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.contains('\n')))
}

// ------------------------------------------------------------ merge_fields

/// 字段级 3-way 合并。
///
/// 规则（对每个字段 `k`，`None` 表示该侧缺失该键）：
/// 1. `local == remote` → 采纳（含双方都删除了该键）；
/// 2. 仅 local 修改（`base == remote`）→ 采纳 local（含 local 删除）；
/// 3. 仅 remote 修改（`base == local`）→ 采纳 remote（含 remote 删除）；
/// 4. 双边都改且不同：
///    - 三方皆为 JSON 对象 → 递归下钻，冲突字段名以 `a.b` 形式记录；
///    - 否则 → 追加字段名到冲突清单，合并值暂取 remote。
///
/// 键序确定性：base 键序 → local 新增键序 → remote 新增键序
/// （workspace 的 `serde_json` 开启了 `preserve_order`）。
///
/// 三个载荷不全是对象/Null 时退化为“整载荷”单值判断，冲突记
/// [`ROOT_FIELD`]。`base` 允许为 `Null`（基快照缺失时的保守回退：
/// 任何双侧不同取值都会冲突）。
pub fn merge_fields(base: &Value, local: &Value, remote: &Value) -> (Value, Vec<String>) {
    let mut conflicts = Vec::new();
    let merged = merge_value(base, local, remote, "", &mut conflicts);
    (merged, conflicts)
}

fn objectish(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Object(_))
}

fn merge_value(
    base: &Value,
    local: &Value,
    remote: &Value,
    path: &str,
    conflicts: &mut Vec<String>,
) -> Value {
    if objectish(base) && objectish(local) && objectish(remote) {
        let b = base.as_object();
        let l = local.as_object();
        let r = remote.as_object();

        let mut keys: Vec<&String> = Vec::new();
        for src in [b, l, r].into_iter().flatten() {
            for k in src.keys() {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }

        let mut out = Map::new();
        for key in keys {
            let bv = b.and_then(|m| m.get(key));
            let lv = l.and_then(|m| m.get(key));
            let rv = r.and_then(|m| m.get(key));
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };

            match (bv, lv, rv) {
                (_, None, None) => {
                    // 双方都删除了该键（或键仅存在于 base 之外的侧——不可达）
                }
                (_, Some(l), Some(r)) if l == r => {
                    out.insert(key.clone(), l.clone());
                }
                (Some(b), Some(l), _) if b == l => {
                    if let Some(r) = rv {
                        out.insert(key.clone(), r.clone());
                    }
                }
                (Some(b), _, Some(r)) if b == r => {
                    if let Some(l) = lv {
                        out.insert(key.clone(), l.clone());
                    }
                }
                (Some(b), Some(l), Some(r)) if b.is_object() && l.is_object() && r.is_object() => {
                    let inner = merge_value(b, l, r, &child_path, conflicts);
                    out.insert(key.clone(), inner);
                }
                (None, Some(l), None) => {
                    // 仅 local 新增
                    out.insert(key.clone(), l.clone());
                }
                (None, None, Some(r)) => {
                    // 仅 remote 新增
                    out.insert(key.clone(), r.clone());
                }
                _ => {
                    conflicts.push(child_path);
                    out.insert(key.clone(), rv.cloned().unwrap_or(Value::Null));
                }
            }
        }
        Value::Object(out)
    } else if local == remote {
        local.clone()
    } else if base == local {
        remote.clone()
    } else if base == remote {
        local.clone()
    } else {
        conflicts.push(if path.is_empty() {
            ROOT_FIELD.to_owned()
        } else {
            path.to_owned()
        });
        remote.clone()
    }
}

// ----------------------------------------------------------- merge_payloads

/// 在 [`merge_fields`] 之上对文本字段做行级 3-way 自动合并。
///
/// 对所有“双边同字段冲突且三方均为字符串”的顶层字段运行 [`text_merge`]：
/// 若行级合并无冲突（`None`），把合并文本写回结果并从冲突清单中移除该
/// 字段；否则保持为冲突（行级冲突详情由 [`crate::conflict::diff_for_ui`]
/// 与 [`text_merge`] 的 [`ConflictMark`] 提供）。
pub fn merge_payloads(base: &Value, local: &Value, remote: &Value) -> (Value, Vec<String>) {
    let (mut merged, mut conflicts) = merge_fields(base, local, remote);
    conflicts.retain(|field| {
        if field.contains('.') || field.starts_with('(') {
            return true;
        }
        let b = field_value(base, field).and_then(Value::as_str);
        let l = field_value(local, field).and_then(Value::as_str);
        let r = field_value(remote, field).and_then(Value::as_str);
        if let (Some(b), Some(l), Some(r)) = (b, l, r) {
            let (text, mark) = text_merge(b, l, r);
            if mark.is_none() {
                if let Some(obj) = merged.as_object_mut() {
                    obj.insert(field.clone(), Value::String(text));
                }
                return false;
            }
        }
        true
    });
    (merged, conflicts)
}

fn field_value<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |acc, key| acc.get(key))
}

// ---------------------------------------------------------------- 行级 diff

/// 文本合并遇到的冲突块（记录三方原文与合并结果中的行区间）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictHunk {
    /// 合并结果文本中冲突块起始行（0-based，含标记行）。
    pub start_line: usize,
    /// 合并结果文本中冲突块结束行（不含，`end_line > start_line`）。
    pub end_line: usize,
    /// 冲突区域在 base 中的行。
    pub base_lines: Vec<String>,
    /// 冲突区域 local 侧的行。
    pub local_lines: Vec<String>,
    /// 冲突区域 remote 侧的行。
    pub remote_lines: Vec<String>,
}

/// 文本合并冲突标记汇总（`None` 表示干净合并）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictMark {
    pub hunks: Vec<ConflictHunk>,
}

/// 文本行级 3-way 合并。
///
/// 返回 `(merged_text, mark)`：
/// - 无冲突：`merged_text` 是三方能自动调和的合并结果，`mark = None`；
/// - 有冲突：冲突块以 diff3 风格标记写入 `merged_text`
///   （`<<<<<<< local` / `||||||| base` / `=======` / `>>>>>>> remote`），
///   `mark` 给出各冲突块的三方原文与行区间，供 UI 高亮。
///
/// 实现：自实现 LCS 行 diff（O(n·m) DP），把 base→local 与 base→remote
/// 两个编辑脚本按 base 坐标聚簇；仅一侧改动的簇自动采纳，双侧改同一区域
/// 且结果不同则成冲突块。保留末尾换行（三方任一有末尾换行即保留）。
pub fn text_merge(base: &str, local: &str, remote: &str) -> (String, Option<ConflictMark>) {
    let b = split_lines(base);
    let l = split_lines(local);
    let r = split_lines(remote);

    if l == r {
        return (local.to_owned(), None);
    }
    if b == l {
        return (remote.to_owned(), None);
    }
    if b == r {
        return (local.to_owned(), None);
    }

    let chunks = line_merge_chunks(&b, &l, &r);
    let mut out: Vec<String> = Vec::new();
    let mut hunks: Vec<ConflictHunk> = Vec::new();
    for chunk in chunks {
        if chunk.conflicted {
            let start_line = out.len();
            out.extend(chunk.out.iter().cloned());
            hunks.push(ConflictHunk {
                start_line,
                end_line: out.len(),
                base_lines: chunk.base,
                local_lines: chunk.local,
                remote_lines: chunk.remote,
            });
        } else {
            out.extend(chunk.out);
        }
    }

    let trailing = base.ends_with('\n') || local.ends_with('\n') || remote.ends_with('\n');
    let mut merged = out.join("\n");
    if trailing && !merged.is_empty() {
        merged.push('\n');
    }
    if hunks.is_empty() {
        (merged, None)
    } else {
        (merged, Some(ConflictMark { hunks }))
    }
}

fn split_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(|s| s.to_owned()).collect();
    if lines.last().is_some_and(|s| s.is_empty()) {
        lines.pop();
    }
    lines
}

/// 合并结果的一个块：要么是稳定/自动采纳块，要么是冲突块（`out` 含标记行）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Chunk {
    pub conflicted: bool,
    pub base: Vec<String>,
    pub local: Vec<String>,
    pub remote: Vec<String>,
    pub out: Vec<String>,
}

fn stable_chunk(lines: &[String]) -> Chunk {
    Chunk {
        conflicted: false,
        base: Vec::new(),
        local: Vec::new(),
        remote: Vec::new(),
        out: lines.to_vec(),
    }
}

/// base 坐标上的一次编辑：`base[start..end]` 被 `repl` 替换；
/// `start == end` 表示在 `start` 处纯插入。
#[derive(Debug, Clone, PartialEq)]
struct Edit {
    start: usize,
    end: usize,
    repl: Vec<String>,
}

/// LCS 匹配对（`(base_index, other_index)`，双序递增）。
fn lcs_pairs(a: &[String], b: &[String]) -> Vec<(usize, usize)> {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        return Vec::new();
    }
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// base → other 的编辑脚本（按 base 坐标有序、互不重叠）。
fn diff_script(base: &[String], other: &[String]) -> Vec<Edit> {
    let pairs = lcs_pairs(base, other);
    let mut edits: Vec<Edit> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    // 追加哨兵对齐尾部剩余行
    let tail = (base.len(), other.len());
    for &(mi, mj) in pairs.iter().chain(std::iter::once(&tail)) {
        if mi > i || mj > j {
            edits.push(Edit {
                start: i,
                end: mi,
                repl: other[j..mj].to_vec(),
            });
        }
        i = mi + 1;
        j = mj + 1;
    }
    edits
}

/// 把 `edits` 投影到 base 区间 `[from, to)` 上得到的行序列
/// （区间内无编辑覆盖的行取 base 原文）。
fn project(edits: &[Edit], base: &[String], from: usize, to: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut i = from;
    let mut k = 0usize;
    while i < to {
        // 跳过完全落在 i 之前的编辑（i 处的纯插入除外）
        while k < edits.len() {
            let e = &edits[k];
            if e.end <= i && !(e.start == e.end && e.start == i) {
                k += 1;
            } else {
                break;
            }
        }
        match edits.get(k) {
            Some(e) if e.start <= i && i < e.end => {
                out.extend(e.repl.iter().cloned());
                i = e.end;
            }
            Some(e) if e.start == e.end && e.start == i => {
                out.extend(e.repl.iter().cloned());
                k += 1;
            }
            _ => {
                out.push(base[i].clone());
                i += 1;
            }
        }
    }
    // 退化区间（如空 base 簇上的纯插入）：收集恰好落在区间终点/起点的纯插入
    while let Some(e) = edits.get(k) {
        if e.start == e.end && e.start == to && to == from {
            out.extend(e.repl.iter().cloned());
            k += 1;
        } else {
            break;
        }
    }
    out
}

/// 行级 3-way 聚簇合并核心。
pub(crate) fn line_merge_chunks(base: &[String], local: &[String], remote: &[String]) -> Vec<Chunk> {
    let la = diff_script(base, local);
    let ra = diff_script(base, remote);
    let mut chunks: Vec<Chunk> = Vec::new();
    let (mut il, mut ir) = (0usize, 0usize);
    let mut pos = 0usize;

    while il < la.len() || ir < ra.len() {
        let next_l = la.get(il).map(|e| e.start);
        let next_r = ra.get(ir).map(|e| e.start);
        let Some(start) = [next_l, next_r].into_iter().flatten().min() else {
            break;
        };
        if start > pos {
            chunks.push(stable_chunk(&base[pos..start]));
        }

        let l_from = il;
        let r_from = ir;
        let mut cluster_start = start;
        let mut cluster_end = start;
        let mut local_in = false;
        let mut remote_in = false;

        // 聚簇：同起点或与当前簇交叠的编辑并入（纯插入只并入簇起点或簇内部）
        loop {
            let mut progress = false;
            if let Some(e) = la.get(il) {
                if e.start == cluster_start || e.start < cluster_end {
                    if e.end > cluster_end {
                        cluster_end = e.end;
                    }
                    if e.start < cluster_start {
                        cluster_start = e.start;
                    }
                    local_in = true;
                    il += 1;
                    progress = true;
                }
            }
            if let Some(e) = ra.get(ir) {
                if e.start == cluster_start || e.start < cluster_end {
                    if e.end > cluster_end {
                        cluster_end = e.end;
                    }
                    if e.start < cluster_start {
                        cluster_start = e.start;
                    }
                    remote_in = true;
                    ir += 1;
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }

        let base_slice = &base[cluster_start..cluster_end];
        let lp = if local_in {
            project(&la[l_from..il], base, cluster_start, cluster_end)
        } else {
            base_slice.to_vec()
        };
        let rp = if remote_in {
            project(&ra[r_from..ir], base, cluster_start, cluster_end)
        } else {
            base_slice.to_vec()
        };
        pos = cluster_end;

        if local_in && remote_in {
            if lp == rp {
                chunks.push(Chunk {
                    conflicted: false,
                    base: Vec::new(),
                    local: Vec::new(),
                    remote: Vec::new(),
                    out: lp,
                });
            } else if lp == base_slice {
                chunks.push(stable_chunk(&rp));
            } else if rp == base_slice {
                chunks.push(stable_chunk(&lp));
            } else {
                let mut out = Vec::new();
                out.push("<<<<<<< local".to_owned());
                out.extend(lp.iter().cloned());
                out.push("||||||| base".to_owned());
                out.extend(base_slice.iter().cloned());
                out.push("=======".to_owned());
                out.extend(rp.iter().cloned());
                out.push(">>>>>>> remote".to_owned());
                chunks.push(Chunk {
                    conflicted: true,
                    base: base_slice.to_vec(),
                    local: lp,
                    remote: rp,
                    out,
                });
            }
        } else if local_in {
            chunks.push(stable_chunk(&lp));
        } else {
            chunks.push(stable_chunk(&rp));
        }
    }

    if pos < base.len() {
        chunks.push(stable_chunk(&base[pos..]));
    }
    chunks
}

/// 行级 3-way 失败时用于 UI 的原始 hunk 视图（不嵌入标记行）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawHunk {
    pub base: Vec<String>,
    pub local: Vec<String>,
    pub remote: Vec<String>,
    pub conflicted: bool,
}

/// 收集所有双侧/单侧变更的聚簇（供 `diff_for_ui` 展示行级 hunks）。
pub(crate) fn line_change_hunks(
    base: &[String],
    local: &[String],
    remote: &[String],
) -> Vec<RawHunk> {
    let la = diff_script(base, local);
    let ra = diff_script(base, remote);
    let mut hunks: Vec<RawHunk> = Vec::new();
    let (mut il, mut ir) = (0usize, 0usize);
    while il < la.len() || ir < ra.len() {
        let next_l = la.get(il).map(|e| e.start);
        let next_r = ra.get(ir).map(|e| e.start);
        let Some(start) = [next_l, next_r].into_iter().flatten().min() else {
            break;
        };
        let l_from = il;
        let r_from = ir;
        let mut cluster_start = start;
        let mut cluster_end = start;
        let mut local_in = false;
        let mut remote_in = false;
        loop {
            let mut progress = false;
            if let Some(e) = la.get(il) {
                if e.start == cluster_start || e.start < cluster_end {
                    if e.end > cluster_end {
                        cluster_end = e.end;
                    }
                    if e.start < cluster_start {
                        cluster_start = e.start;
                    }
                    local_in = true;
                    il += 1;
                    progress = true;
                }
            }
            if let Some(e) = ra.get(ir) {
                if e.start == cluster_start || e.start < cluster_end {
                    if e.end > cluster_end {
                        cluster_end = e.end;
                    }
                    if e.start < cluster_start {
                        cluster_start = e.start;
                    }
                    remote_in = true;
                    ir += 1;
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        let base_slice = &base[cluster_start..cluster_end];
        let lp = if local_in {
            project(&la[l_from..il], base, cluster_start, cluster_end)
        } else {
            base_slice.to_vec()
        };
        let rp = if remote_in {
            project(&ra[r_from..ir], base, cluster_start, cluster_end)
        } else {
            base_slice.to_vec()
        };
        let conflicted = local_in && remote_in && lp != rp && lp != base_slice && rp != base_slice;
        hunks.push(RawHunk {
            base: base_slice.to_vec(),
            local: lp,
            remote: rp,
            conflicted,
        });
    }
    hunks
}

/// 文本行拆分（供 `diff_for_ui` 复用）。
pub(crate) fn lines_of(text: &str) -> Vec<String> {
    split_lines(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disjoint_field_edits_merge_cleanly() {
        let base = json!({"title": "T", "body": "B", "priority": 1});
        let local = json!({"title": "T-local", "body": "B", "priority": 1});
        let remote = json!({"title": "T", "body": "B-remote", "priority": 1});
        let (merged, conflicts) = merge_fields(&base, &local, &remote);
        assert!(conflicts.is_empty());
        assert_eq!(merged["title"], "T-local");
        assert_eq!(merged["body"], "B-remote");
    }

    #[test]
    fn same_field_edit_conflicts_and_keeps_both_in_conflict_list() {
        let base = json!({"title": "T", "body": "B"});
        let local = json!({"title": "T-local", "body": "B"});
        let remote = json!({"title": "T-remote", "body": "B"});
        let (merged, conflicts) = merge_fields(&base, &local, &remote);
        assert_eq!(conflicts, vec!["title".to_string()]);
        assert_eq!(merged["title"], "T-remote");
        assert_eq!(merged["body"], "B");
    }

    #[test]
    fn delete_vs_modify_is_conflict() {
        let base = json!({"a": 1, "b": 2});
        let local = json!({"b": 2}); // local 删除 a
        let remote = json!({"a": 9, "b": 2}); // remote 修改 a
        let (_, conflicts) = merge_fields(&base, &local, &remote);
        assert_eq!(conflicts, vec!["a".to_string()]);
    }

    #[test]
    fn both_delete_same_field_is_clean() {
        let base = json!({"a": 1, "b": 2});
        let local = json!({"b": 2});
        let remote = json!({"b": 2});
        let (merged, conflicts) = merge_fields(&base, &local, &remote);
        assert!(conflicts.is_empty());
        assert_eq!(merged, json!({"b": 2}));
    }

    #[test]
    fn missing_base_conflicts_on_divergent_adds() {
        let base = Value::Null;
        let local = json!({"a": 1});
        let remote = json!({"a": 2, "b": 3});
        let (merged, conflicts) = merge_fields(&base, &local, &remote);
        assert_eq!(conflicts, vec!["a".to_string()]);
        assert_eq!(merged["b"], 3);
    }

    #[test]
    fn nested_objects_merge_recursively_with_dotted_conflict_names() {
        let base = json!({"meta": {"x": 1, "y": 2}});
        let local = json!({"meta": {"x": 10, "y": 2}});
        let remote = json!({"meta": {"x": 20, "y": 30}});
        let (merged, conflicts) = merge_fields(&base, &local, &remote);
        assert_eq!(conflicts, vec!["meta.x".to_string()]);
        assert_eq!(merged["meta"]["y"], 30);
    }

    #[test]
    fn arrays_are_atomic() {
        let base = json!({"tags": ["a"]});
        let local = json!({"tags": ["a", "b"]});
        let remote = json!({"tags": ["a", "c"]});
        let (_, conflicts) = merge_fields(&base, &local, &remote);
        assert_eq!(conflicts, vec!["tags".to_string()]);
    }

    #[test]
    fn text_merge_clean_when_only_one_side_changed() {
        let (out, mark) = text_merge("a\nb\n", "a\nB\n", "a\nb\n");
        assert_eq!(out, "a\nB\n");
        assert!(mark.is_none());
    }

    #[test]
    fn text_merge_disjoint_lines_auto_merge() {
        let base = "l1\nl2\nl3\nl4\nl5\n";
        let local = "l1\nL2\nl3\nl4\nl5\n";
        let remote = "l1\nl2\nl3\nR4\nl5\n";
        let (out, mark) = text_merge(base, local, remote);
        assert!(mark.is_none());
        assert_eq!(out, "l1\nL2\nl3\nR4\nl5\n");
    }

    #[test]
    fn text_merge_same_line_conflict_emits_markers() {
        let base = "l1\nl2\nl3\n";
        let local = "l1\nLOCAL\nl3\n";
        let remote = "l1\nREMOTE\nl3\n";
        let (out, mark) = text_merge(base, local, remote);
        let mark = mark.expect("应当有冲突标记");
        assert_eq!(mark.hunks.len(), 1);
        assert_eq!(mark.hunks[0].base_lines, vec!["l2"]);
        assert_eq!(mark.hunks[0].local_lines, vec!["LOCAL"]);
        assert_eq!(mark.hunks[0].remote_lines, vec!["REMOTE"]);
        assert!(out.contains("<<<<<<< local"));
        assert!(out.contains("LOCAL"));
        assert!(out.contains("REMOTE"));
        assert!(out.contains(">>>>>>> remote"));
        // 冲突块之外保留上下文
        assert!(out.starts_with("l1\n"));
        assert!(out.ends_with("\n"));
    }

    #[test]
    fn text_merge_both_insert_same_position_conflicts_if_different() {
        let base = "a\nc\n";
        let local = "a\nb1\nc\n";
        let remote = "a\nb2\nc\n";
        let (out, mark) = text_merge(base, local, remote);
        assert!(mark.is_some());
        assert!(out.contains("b1"));
        assert!(out.contains("b2"));
    }

    #[test]
    fn merge_payloads_auto_merges_body_disjoint_lines() {
        let base = json!({"title": "t", "body": "a\nb\nc\nd\ne\n"});
        let local = json!({"title": "t", "body": "a\nB\nc\nd\ne\n"});
        let remote = json!({"title": "t", "body": "a\nb\nc\nD\ne\n"});
        let (merged, conflicts) = merge_payloads(&base, &local, &remote);
        assert!(conflicts.is_empty());
        assert_eq!(merged["body"], "a\nB\nc\nD\ne\n");
    }

    #[test]
    fn merge_payloads_keeps_body_conflict_when_same_line() {
        let base = json!({"body": "a\nb\nc\n"});
        let local = json!({"body": "a\nL\nc\n"});
        let remote = json!({"body": "a\nR\nc\n"});
        let (_, conflicts) = merge_payloads(&base, &local, &remote);
        assert_eq!(conflicts, vec!["body".to_string()]);
    }

    #[test]
    fn lcs_pairs_finds_common_subsequence() {
        let a: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        let b: Vec<String> = ["b", "x", "d"].iter().map(|s| s.to_string()).collect();
        assert_eq!(lcs_pairs(&a, &b), vec![(1, 0), (3, 2)]);
    }
}
