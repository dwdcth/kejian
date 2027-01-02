//! D13：笔记内任务/工时提取与锚点双向联动（SPEC §5.2.1）。
//!
//! 本模块是**纯逻辑层**（零 DB、零时钟；`today` 与 Short Syntax 解析器均由
//! 调用方注入），数据库事务由 `service::NotesService` 包装：
//! - [`parse_note_directives`]：逐行扫描提取任务行（`- [ ]`/`- [x]`，兼容
//!   `*` 前缀与全角空格）与工时行（`- @time <HH:MM-HH:MM | 日期 区间 | @45m>`）；
//!   严格跳过围栏代码块（``` 与 ~~~，含缩进围栏）内的一切行与含 `#nolink`
//!   的行；行尾 `^t_<8hex>`/`^e_<8hex>` 锚点剥出填入 `anchor`。
//! - [`sync_note_directives`]：无锚点行生成新锚点（与 DB 既有锚点查重）→
//!   经 [`EntitySink`] 回调创建实体 → 回写锚点到正文行尾；有锚点行比对
//!   `line_hash` 变化才更新实体；删除行仅通知解绑，绝不物理删任务/工时。
//! - [`update_note_line_from_entity`]：实体侧状态翻转（`- [ ]`↔`- [x]`、
//!   停表回填区间）同步回写笔记行，锚点不动。

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, Offset, TimeDelta, TimeZone, Utc};
use kejian_core::contracts::{
    AnchorId, DirectiveKind, EntityLineChange, EntityLineUpdate, Id, NoteDirective,
    NoteDirectiveText, TimeRange,
};
use kejian_core::error::KejianResult;

/// 全角空格（列表标记与 `[ ]`、`@time` 载荷之间的空白兼容）。
const IDEOGRAPHIC_SPACE: char = '\u{3000}';

/// 跳过行首/段首空白（半角空格、Tab、全角空格）。返回的切片是输入的后缀。
fn skip_ws(s: &str) -> &str {
    s.trim_start_matches([' ', '\t', IDEOGRAPHIC_SPACE])
}

/// Short Syntax 解析器与日期/时区基准的注入上下文。
///
/// Short Syntax（`+项目 #tag 30m @日期 !deadline`）由 `kejian-core` 提供
/// （`kejian_core::short_syntax::parse`，见 [`CoreSyntaxAdapter`]），
/// 本 crate 不实现——测试用桩闭包，生产由 service/backend 注入。
pub struct Syntax<'a> {
    /// 解析一行去标记后的自然语言文本 → 结构化字段。
    pub parse_short_syntax: &'a (dyn Fn(&str) -> NoteDirectiveText + Sync),
    /// `@time HH:MM-HH:MM`（无显式日期）形态的日期基准（调用方给本地今天）。
    pub today: NaiveDate,
    /// 本地时区（墙钟 HH:MM → UTC 换算；与
    /// `kejian_core::short_syntax::ParseContext::tz` 对齐）。
    pub tz: FixedOffset,
    /// `@time @45m` 相对时长的锚点时刻（区间 = `now..now+45m`；与
    /// `kejian_core::short_syntax::ParseContext::now` 对齐）。
    pub now: DateTime<Utc>,
}

impl<'a> Syntax<'a> {
    /// 便捷构造：墙钟按 UTC 解释、`now` 取调用时刻（测试/UTC 组织用）。
    pub fn new(
        parse_short_syntax: &'a (dyn Fn(&str) -> NoteDirectiveText + Sync),
        today: NaiveDate,
    ) -> Self {
        Self { parse_short_syntax, today, tz: Utc.fix(), now: Utc::now() }
    }
}

/// 把 `kejian_core::short_syntax` 桥接为 [`Syntax`] 的适配器。
///
/// `kejian-notes` 不实现 Short Syntax（归 `kejian-core` 所有）：生产调用方用
/// `ParseContext` 构造本适配器（`today`/`tz`/`now` 全量对齐），测试用桩
/// 闭包直接构造 [`Syntax`]。
pub struct CoreSyntaxAdapter<'a> {
    parse: Box<dyn Fn(&str) -> NoteDirectiveText + Send + Sync + 'a>,
    today: NaiveDate,
    tz: FixedOffset,
    now: DateTime<Utc>,
}

impl<'a> CoreSyntaxAdapter<'a> {
    pub fn new(ctx: &'a kejian_core::short_syntax::ParseContext) -> Self {
        Self {
            parse: Box::new(move |t| kejian_core::short_syntax::parse(t, ctx)),
            today: ctx.today,
            tz: ctx.tz,
            now: ctx.now,
        }
    }

    /// 借用适配器构造 [`Syntax`]（在适配器存活期内有效）。
    pub fn syntax(&self) -> Syntax<'_> {
        Syntax {
            parse_short_syntax: &*self.parse,
            today: self.today,
            tz: self.tz,
            now: self.now,
        }
    }
}

/// 剥出行尾锚点：`... ^t_abcd1234` → (`...`, Some)。锚点必须严格是
/// `^t_`/`^e_` + 8 位小写 hex，位于 trim 后行尾，且**锚点行首或前一个字符
/// 是空白**（防 `foo^t_abcd1234` 这类正文被误剥）。返回的正文保留锚点前
/// 的原有空白。
fn strip_anchor(line: &str) -> (&str, Option<AnchorId>) {
    let t = line.trim_end();
    let b = t.as_bytes();
    let n = b.len();
    // 锚点恰为 11 字节（`^t_`/`^e_` + 8 hex）；`n >= 11` 允许行首纯锚点行
    //（`^t_abcd1234` 整行），`n == 11` 时 `before` 为空串、边界判定为真。
    if n >= 11
        && b[n - 11] == b'^'
        && (b[n - 10] == b't' || b[n - 10] == b'e')
        && b[n - 9] == b'_'
        && b[n - 8..]
            .iter()
            .all(|&x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
    {
        // 前导边界：行首或前一个字符为空白（含全角空格）。
        // 前置字节校验已保证 n-11 落在字符边界上。
        let before = &t[..n - 11];
        let at_boundary = before.chars().next_back().is_none_or(|c| c.is_whitespace());
        if !at_boundary {
            return (line, None);
        }
        let anchor = AnchorId(t[n - 11..].to_string());
        (before, Some(anchor))
    } else {
        (line, None)
    }
}

/// 列表前缀（`-` 或 `*`）之后的文本（无前缀返回 None）。
fn bullet_rest(line: &str) -> Option<&str> {
    let t = skip_ws(line);
    let first = t.as_bytes().first().copied()?;
    if first != b'-' && first != b'*' {
        return None;
    }
    Some(skip_ws(&t[1..]))
}

/// 任务行：`- [ ]` / `- [x]` / `- 【】` / `- 【 】` / `- 【x】`（大小写 x 均可）→ (done, 描述文本)。
fn task_rest(line: &str) -> Option<(bool, &str)> {
    let rest = bullet_rest(line)?;
    let b = rest.as_bytes();
    if b.len() >= 3 && b[0] == b'[' && b[2] == b']' {
        let done = match b[1] {
            b' ' => false,
            b'x' | b'X' => true,
            _ => return None,
        };
        return Some((done, skip_ws(&rest[3..])));
    }
    if let Some(after) = rest.strip_prefix("【") {
        if let Some(tail) = after.strip_prefix("】") {
            return Some((false, skip_ws(tail)));
        }
        if let Some(tail) = after.strip_prefix(" 】").or_else(|| after.strip_prefix("\u{3000}】"))
        {
            return Some((false, skip_ws(tail)));
        }
        if let Some(tail) = after.strip_prefix("x】").or_else(|| after.strip_prefix("X】")) {
            return Some((true, skip_ws(tail)));
        }
    }
    None
}

/// 工时行：`- @time <载荷> 描述`（兼容全角 `＠time`）。返回 `@time` 之后的文本（载荷起点）。
fn time_rest(line: &str) -> Option<&str> {
    let rest = bullet_rest(line)?;
    let after = rest
        .strip_prefix("@time")
        .or_else(|| rest.strip_prefix("＠time"))?;
    // `@time` 后必须跟空白（排除 `@timer` 等词）。
    let first = after.chars().next()?;
    if first != ' ' && first != '\t' && first != IDEOGRAPHIC_SPACE {
        return None;
    }
    Some(skip_ws(after))
}

/// `@time` 载荷：区间（可选日期）或时长。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Payload {
    Range {
        date: Option<NaiveDate>,
        start: NaiveTime,
        end: NaiveTime,
    },
    /// `@45m` / `@1h30m` / `@2h`：分钟数。
    Minutes(i32),
}

/// `HH:MM`（1-2 位时、2 位分）。
fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let (h, m) = s.split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, 0)
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

fn parse_minutes(s: &str) -> Option<i32> {
    let body = s.strip_prefix('@')?;
    let digits = |x: &str| -> Option<i32> {
        (!x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
            .then(|| x.parse().ok())
            .flatten()
    };
    if let Some((h, rest)) = body.split_once('h') {
        let h = digits(h)?;
        let m = if rest.is_empty() {
            0
        } else {
            digits(rest.strip_suffix('m')?)?
        };
        Some(h * 60 + m)
    } else {
        digits(body.strip_suffix('m')?)
    }
}

/// `HH:MM-HH:MM` 区间 token。
fn parse_range_token(tok: &str, date: Option<NaiveDate>) -> Option<Payload> {
    let (a, b) = tok.split_once('-')?;
    Some(Payload::Range { date, start: parse_hhmm(a)?, end: parse_hhmm(b)? })
}

/// 切出第一个空白分隔 token 与其余文本（其余已去前导空白）。
fn split_first_token(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], skip_ws(&s[i..])),
        None => (s, ""),
    }
}

/// 解析 `@time` 之后的载荷与描述。三种形态：
/// `@45m 描述` / `HH:MM-HH:MM 描述` / `YYYY-MM-DD HH:MM-HH:MM 描述`。
fn parse_payload(rest: &str) -> Option<(Payload, &str)> {
    let (t1, after1) = split_first_token(rest);
    if let Some(m) = parse_minutes(t1) {
        return Some((Payload::Minutes(m), after1));
    }
    if let Some(r) = parse_range_token(t1, None) {
        return Some((r, after1));
    }
    let day = parse_date(t1)?;
    let (t2, after2) = split_first_token(after1);
    Some((parse_range_token(t2, Some(day))?, after2))
}

/// 本地墙钟 → UTC（`FixedOffset` 时区换算）。
fn local_to_utc(day: NaiveDate, t: NaiveTime, tz: FixedOffset) -> DateTime<Utc> {
    Utc.from_utc_datetime(&(day.and_time(t) - tz))
}

/// 载荷 → `TimeRange`（语义与 `kejian_core::short_syntax` 对齐）：
/// - `Range`：无显式日期用 `date_hint` 或 `today`；墙钟按 `syntax.tz`
///   换算 UTC；跨零点区间结束日 +1；
/// - `Minutes`（`@45m`）：相对区间 `now..now+45m`。
fn payload_range(p: Payload, date_hint: Option<NaiveDate>, syntax: &Syntax<'_>) -> TimeRange {
    match p {
        Payload::Minutes(m) => TimeRange {
            start: syntax.now,
            end: syntax.now + TimeDelta::minutes(i64::from(m)),
        },
        Payload::Range { date, start, end } => {
            let day = date.or(date_hint).unwrap_or(syntax.today);
            let s = local_to_utc(day, start, syntax.tz);
            let mut e = local_to_utc(day, end, syntax.tz);
            if e <= s {
                e += TimeDelta::days(1);
            }
            TimeRange { start: s, end: e }
        }
    }
}

/// D13 提取主函数：见模块文档。纯函数、零 IO。
pub fn parse_note_directives(md: &str, syntax: &Syntax<'_>) -> Vec<NoteDirective> {
    let mut out = Vec::new();
    for (line_no, line) in crate::fence::lines_outside_fences(md) {
        // `#nolink`：普通清单跳过，避免误建垃圾任务（D13 ①）。
        if line.contains("#nolink") {
            continue;
        }
        let (body, anchor) = strip_anchor(line);
        if let Some((done, desc)) = task_rest(body) {
            if desc.trim().is_empty() {
                continue; // `- [ ]` 空描述不算指令
            }
            let text = (syntax.parse_short_syntax)(desc);
            // 锚点前缀必须与行类型一致（`^t_`↔任务），错配视为无锚点新行。
            let anchor = anchor.filter(|a| a.is_task());
            out.push(NoteDirective {
                line_no,
                raw_line: line.to_string(),
                anchor,
                kind: DirectiveKind::Task { done },
                text,
            });
            continue;
        }
        if let Some(rest) = time_rest(body) {
            if let Some((payload, desc)) = parse_payload(rest) {
                let mut text = (syntax.parse_short_syntax)(desc);
                let payload_date = match payload {
                    Payload::Range { date, .. } => date,
                    Payload::Minutes(_) => None,
                };
                text.time = Some(payload_range(payload, text.date, syntax));
                if text.date.is_none() {
                    text.date = payload_date;
                }
                let anchor = anchor.filter(|a| a.is_time_entry());
                out.push(NoteDirective {
                    line_no,
                    raw_line: line.to_string(),
                    anchor,
                    kind: DirectiveKind::TimeEntry,
                    text,
                });
            }
        }
    }
    out
}

/// 生成新锚点：`^t_`/`^e_` + uuid v4 前 8 位 hex（小写），与 `existing`
/// （org 内全部锚点，含软删）查重，碰撞重试。
pub fn anchor_for(kind: &DirectiveKind, existing: &[AnchorId]) -> AnchorId {
    let prefix = match kind {
        DirectiveKind::Task { .. } => "^t_",
        DirectiveKind::TimeEntry => "^e_",
    };
    loop {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        let candidate = AnchorId(format!("{prefix}{}", &raw[..8]));
        if !existing.contains(&candidate) {
            return candidate;
        }
    }
}

/// 行内容指纹（剥锚点后整行 trim 的 FNV-1a 64，十六进制小写）。
///
/// 非密码学哈希：仅用于“行是否变过”的快速判断（跨版本稳定，无对抗场景）。
pub fn line_hash(line: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for &b in strip_anchor(line).0.trim().as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    format!("{h:016x}")
}

fn kind_entity_type(kind: &DirectiveKind) -> &'static str {
    match kind {
        DirectiveKind::Task { .. } => "task",
        DirectiveKind::TimeEntry => "time_entry",
    }
}

/// DB 中一条 `note_entity_refs`（`sync_note_directives` 的输入；`active`
/// 表示未软删）。`refs_in_db` 语义为 **org 内全部锚点**（含软删、含其他
/// note 的行）：软删与他 note 的行只参与锚点查重/占用判定，不参与本 note
/// 的同步决策。
#[derive(Clone, Debug, PartialEq)]
pub struct DirectiveRefRow {
    pub note_id: Id,
    pub anchor: AnchorId,
    /// `task` | `time_entry`。
    pub entity_type: String,
    pub entity_id: Id,
    pub line_hash: String,
    pub active: bool,
}

/// D13 同步引擎的实体回调（DB 事务由 `service`/上层包装；tasks/time_entries
/// 的创建与更新属于 `kejian-core` 域，由 backend 注入实现）。
pub trait EntitySink: Send {
    /// 无锚点行 → 创建正式任务，返回 entity_id。未显式 `+项目` 时实现方应
    /// 继承笔记的 `project_id`/`task_id`（SPEC §5.2.1）。
    fn create_task(&mut self, anchor: &AnchorId, directive: &NoteDirective) -> KejianResult<Id>;
    /// 行变化（标题/完成态…）→ 更新既有任务（`- [x]`↔done 由 `directive.kind` 携带）。
    fn update_task(
        &mut self,
        anchor: &AnchorId,
        entity_id: Id,
        directive: &NoteDirective,
    ) -> KejianResult<()>;
    fn create_time_entry(&mut self, anchor: &AnchorId, directive: &NoteDirective) -> KejianResult<Id>;
    fn update_time_entry(
        &mut self,
        anchor: &AnchorId,
        entity_id: Id,
        directive: &NoteDirective,
    ) -> KejianResult<()>;
    /// 笔记行已删除：仅软删解绑 `note_entity_refs`，**绝不物理删任务/工时**。
    /// （`note_entity_refs` 行本身的软删由 service 落库，此回调供实现方做
    /// 域内记账。）
    fn line_removed(&mut self, anchor: &AnchorId, entity_id: Id) -> KejianResult<()>;
    /// 正文中锚点回写完成后的最终正文（service 将其写入 `notes.body`）。
    fn write_note_body(&mut self, body: &str) -> KejianResult<()>;
}

/// 一次 D13 同步的结果汇总。
#[derive(Clone, Debug, Default)]
pub struct SyncOutcome {
    /// 锚点回写后的正文（无新锚点时与输入相同）。
    pub new_body: String,
    pub created_tasks: usize,
    pub created_time_entries: usize,
    /// 有锚点行且行内容变化（含软删 ref 复活绑定）触发的实体更新次数。
    pub updated: usize,
    /// 行被删除而解绑的 ref 数（软删，不物理删实体）。
    pub unbound: usize,
    /// 因锚点异常（同锚多行、被他 note 占用、类型错配）跳过的行数。
    pub skipped: usize,
    /// 同步后应保留（含复活）的 ref 状态：service 据此 upsert
    /// `note_entity_refs`（`active=true`，软删行复活为 `deleted_at=NULL`）。
    pub refs: Vec<DirectiveRefRow>,
}

impl SyncOutcome {
    pub fn created_total(&self) -> usize {
        self.created_tasks + self.created_time_entries
    }
}

/// D13 同步主函数（纯逻辑编排，SPEC §5.2.1）。
///
/// 幂等保证：同一正文重复同步不重复建实体/锚点（按 anchor 关联）；
/// 多端并发时各自生成的锚点不同（随机 8 hex），合并侧按 anchor 去重。
#[allow(clippy::too_many_lines)]
pub fn sync_note_directives(
    note_id: Id,
    md: &str,
    refs_in_db: &[DirectiveRefRow],
    syntax: &Syntax<'_>,
    sink: &mut dyn EntitySink,
) -> KejianResult<SyncOutcome> {
    let directives = parse_note_directives(md, syntax);
    // 锚点池：org 内全部既有锚点（含软删），新生成锚点与之查重。
    let mut pool: Vec<AnchorId> = refs_in_db.iter().map(|r| r.anchor.clone()).collect();
    let mut lines: Vec<String> = md.split('\n').map(str::to_string).collect();
    let mut kept: Vec<DirectiveRefRow> = Vec::new();
    let mut seen: Vec<AnchorId> = Vec::new();
    let mut outcome = SyncOutcome::default();

    for d in &directives {
        let Some(anchor) = d.anchor.clone() else {
            // 无锚点行：新锚点 → 创建实体 → 回写行尾（D13 ②）。
            let a = anchor_for(&d.kind, &pool);
            let entity_id = match &d.kind {
                DirectiveKind::Task { .. } => {
                    let id = sink.create_task(&a, d)?;
                    outcome.created_tasks += 1;
                    id
                }
                DirectiveKind::TimeEntry => {
                    let id = sink.create_time_entry(&a, d)?;
                    outcome.created_time_entries += 1;
                    id
                }
            };
            let rewritten = format!("{} {}", lines[d.line_no].trim_end(), a.0);
            lines[d.line_no] = rewritten;
            pool.push(a.clone());
            seen.push(a.clone());
            kept.push(DirectiveRefRow {
                note_id,
                anchor: a,
                entity_type: kind_entity_type(&d.kind).to_string(),
                entity_id,
                line_hash: line_hash(&d.raw_line),
                active: true,
            });
            continue;
        };

        if seen.contains(&anchor) {
            outcome.skipped += 1; // 同锚点出现多行（异常粘贴）：只认第一行
            continue;
        }
        seen.push(anchor.clone());

        let Some(row) = refs_in_db.iter().find(|r| r.anchor == anchor) else {
            // 锚点不在 DB：他端已建本地未见 / 行携带锚点迁移——按锚点
            // 幂等绑定新实体，行不动（多端合并按 anchor 去重的前提）。
            let entity_id = match &d.kind {
                DirectiveKind::Task { .. } => {
                    let id = sink.create_task(&anchor, d)?;
                    outcome.created_tasks += 1;
                    id
                }
                DirectiveKind::TimeEntry => {
                    let id = sink.create_time_entry(&anchor, d)?;
                    outcome.created_time_entries += 1;
                    id
                }
            };
            kept.push(DirectiveRefRow {
                note_id,
                anchor: anchor.clone(),
                entity_type: kind_entity_type(&d.kind).to_string(),
                entity_id,
                line_hash: line_hash(&d.raw_line),
                active: true,
            });
            continue;
        };

        if row.note_id != note_id || row.entity_type != kind_entity_type(&d.kind) {
            // 他 note 占用该锚 / 实体类型与行类型错配：不动行，不建实体。
            outcome.skipped += 1;
            continue;
        }

        let hash = line_hash(&d.raw_line);
        let changed = hash != row.line_hash;
        if !row.active || changed {
            match &d.kind {
                DirectiveKind::Task { .. } => {
                    sink.update_task(&anchor, row.entity_id, d)?;
                }
                DirectiveKind::TimeEntry => {
                    sink.update_time_entry(&anchor, row.entity_id, d)?;
                }
            }
            outcome.updated += 1;
        }
        kept.push(DirectiveRefRow { anchor, line_hash: hash, active: true, ..row.clone() });
    }

    // 删除行：仅软删解绑（绝不物理删任务/工时，D13 防误删工时）。
    for row in refs_in_db {
        if row.active && row.note_id == note_id && !seen.contains(&row.anchor) {
            sink.line_removed(&row.anchor, row.entity_id)?;
            outcome.unbound += 1;
        }
    }

    let new_body = lines.join("\n");
    if new_body != md {
        sink.write_note_body(&new_body)?;
    }
    outcome.new_body = new_body;
    outcome.refs = kept;
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// 实体 → 行回写（update_note_line_from_entity）
// ---------------------------------------------------------------------------

/// 实体侧变化回写笔记行：任务完成态翻转改行首 `[ ]`/`[x]`；工时停表把
/// `@time` 载荷重写为实际区间（`@45m`→`HH:MM-HH:MM`，跨日区间带日期）。
/// 锚点保持不动；找不到锚点行（已删）时原样返回（幂等）。
///
/// 本函数按 UTC 墙钟格式化；调用方有时区上下文时用
/// [`update_note_line_from_entity_tz`]。
pub fn update_note_line_from_entity(md: &str, update: &EntityLineUpdate) -> String {
    update_note_line_from_entity_tz(md, update, Utc.fix())
}

/// 带时区版：`TimeRange`（UTC）按 `tz` 的本地墙钟写成行内文本（自动兼容 DocxXML 无损原位回写）。
pub fn update_note_line_from_entity_tz(
    body: &str,
    update: &EntityLineUpdate,
    tz: FixedOffset,
) -> String {
    if crate::engine::looks_like_docxml(body)
        && let Ok(mut doc) = fdl_core::docxml::parse(body)
    {
        fn patch_blocks(
            blocks: &mut [fdl_core::model::Block],
            update: &EntityLineUpdate,
            tz: FixedOffset,
        ) -> bool {
            for b in blocks {
                if !matches!(b.kind, fdl_core::model::BlockKind::Code { .. }) && b.kind.has_text() {
                    let trimmed = b.text.text.trim_end();
                    if trimmed.ends_with(update.anchor.0.as_str()) {
                        let before = &trimmed[..trimmed.len() - update.anchor.0.len()];
                        if before.chars().next_back().is_none_or(char::is_whitespace) {
                            match &update.change {
                                EntityLineChange::TaskDone { done } => {
                                    if matches!(b.kind, fdl_core::model::BlockKind::Todo { .. }) {
                                        b.kind = fdl_core::model::BlockKind::Todo { done: *done };
                                        return true;
                                    }
                                }
                                EntityLineChange::TimeEntryDuration { range, .. } => {
                                    let synth = format!("- {}", b.text.text.trim_start());
                                    let updated_synth = rewrite_time_payload(&synth, range, tz);
                                    let next_text = updated_synth
                                        .strip_prefix("- ")
                                        .unwrap_or(&updated_synth)
                                        .to_string();
                                    let old_anchor_pos = b.text.text.rfind(update.anchor.0.as_str());
                                    let new_anchor_pos = next_text.rfind(update.anchor.0.as_str());
                                    if let (Some(oa), Some(na)) = (old_anchor_pos, new_anchor_pos) {
                                        let mut rt = fdl_core::model::RichText::plain(&next_text[..na]);
                                        let tail = &b.text.text[oa..];
                                        rt.push(tail, fdl_core::model::Marks::default());
                                        b.text = rt;
                                    } else {
                                        b.text = fdl_core::model::RichText::plain(next_text);
                                    }
                                    return true;
                                }
                            }
                        }
                    }
                }
                if patch_blocks(&mut b.children, update, tz) {
                    return true;
                }
                if let fdl_core::model::BlockKind::Table(t) = &mut b.kind {
                    for cell in t.rows.iter_mut().flatten() {
                        if patch_blocks(&mut cell.blocks, update, tz) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        if patch_blocks(&mut doc.blocks, update, tz) {
            return fdl_core::docxml::serialize(&doc);
        }
        return body.to_string();
    }

    let mut lines: Vec<String> = body.split('\n').map(str::to_string).collect();
    for (i, line) in crate::fence::lines_outside_fences(body) {
        let trimmed = line.trim_end();
        if !trimmed.ends_with(update.anchor.0.as_str()) {
            continue;
        }
        // 与 strip_anchor 同一边界规则：锚点前须为行首或空白。
        let before = &trimmed[..trimmed.len() - update.anchor.0.len()];
        if !before.chars().next_back().is_none_or(|c| c.is_whitespace()) {
            continue;
        }
        let new_line = match &update.change {
            EntityLineChange::TaskDone { done } => set_task_done(line, *done),
            EntityLineChange::TimeEntryDuration { range, .. } => {
                rewrite_time_payload(line, range, tz)
            }
        };
        lines[i] = new_line;
        break; // 锚点 per-org 唯一，最多一行
    }
    lines.join("\n")
}

/// DocxXML 无损 D13 同步：仅抽取待办与 `@time` 块生成合成指令行交给
/// 快速判断正文是否可能包含 D13 任务/工时指令（用于保存时跳过全组织 `note_entity_refs` 扫描）。
pub fn note_has_directives(body: &str, is_docxml: bool, syntax: &Syntax<'_>) -> bool {
    if is_docxml {
        if !body.contains("<checkbox") && !body.contains("@time") {
            return false;
        }
        let Ok(doc) = crate::engine::parse_docxml(body) else {
            return true;
        };
        fn check_blocks(blocks: &[fdl_core::model::Block], syntax: &Syntax<'_>) -> bool {
            for b in blocks {
                match b.kind {
                    fdl_core::model::BlockKind::Code { .. } => {}
                    fdl_core::model::BlockKind::Todo { done } => {
                        let synth = format!("- [{}] {}", if done { 'x' } else { ' ' }, b.text.text);
                        if !parse_note_directives(&synth, syntax).is_empty() {
                            return true;
                        }
                    }
                    fdl_core::model::BlockKind::Bullet | fdl_core::model::BlockKind::Text => {
                        let trimmed = b.text.text.trim_start();
                        if let Some(after) = trimmed.strip_prefix("@time")
                            && after.chars().next().is_some_and(char::is_whitespace)
                        {
                            let synth = format!("- {trimmed}");
                            if !parse_note_directives(&synth, syntax).is_empty() {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
                if check_blocks(&b.children, syntax) {
                    return true;
                }
                if let fdl_core::model::BlockKind::Table(t) = &b.kind {
                    for cell in t.rows.iter().flatten() {
                        if check_blocks(&cell.blocks, syntax) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        check_blocks(&doc.blocks, syntax)
    } else {
        if !body.contains('[') && !body.contains("@time") {
            return false;
        }
        !parse_note_directives(body, syntax).is_empty()
    }
}

/// [`sync_note_directives`] 处理，随后把新锚点与工时回写**原位**附加回对应
/// `BlockId`（完全保留文档其余块、文字颜色、荧光高亮、块背景、折叠态与图片宽度）。
pub fn sync_docxml_directives(
    note_id: Id,
    xml: &str,
    refs_in_db: &[DirectiveRefRow],
    syntax: &Syntax<'_>,
    sink: &mut dyn EntitySink,
) -> KejianResult<SyncOutcome> {
    let mut doc = crate::engine::parse_docxml(xml)?;
    let mut candidates: Vec<(fdl_core::model::BlockId, bool, String, String)> = Vec::new();

    fn collect(
        blocks: &[fdl_core::model::Block],
        out: &mut Vec<(fdl_core::model::BlockId, bool, String, String)>,
    ) {
        for b in blocks {
            match b.kind {
                fdl_core::model::BlockKind::Code { .. } => {}
                fdl_core::model::BlockKind::Todo { done } => {
                    let orig = b.text.text.clone();
                    let synth = format!("- [{}] {orig}", if done { 'x' } else { ' ' });
                    out.push((b.id, true, orig, synth));
                }
                fdl_core::model::BlockKind::Bullet | fdl_core::model::BlockKind::Text => {
                    let trimmed = b.text.text.trim_start();
                    if let Some(after) = trimmed.strip_prefix("@time")
                        && after.chars().next().is_some_and(char::is_whitespace)
                    {
                        let orig = b.text.text.clone();
                        let synth = format!("- {trimmed}");
                        out.push((b.id, false, orig, synth));
                    }
                }
                _ => {}
            }
            collect(&b.children, out);
            if let fdl_core::model::BlockKind::Table(t) = &b.kind {
                for cell in t.rows.iter().flatten() {
                    collect(&cell.blocks, out);
                }
            }
        }
    }
    collect(&doc.blocks, &mut candidates);

    struct SuppressBodySink<'a>(&'a mut dyn EntitySink);
    impl EntitySink for SuppressBodySink<'_> {
        fn create_task(
            &mut self,
            anchor: &AnchorId,
            directive: &NoteDirective,
        ) -> KejianResult<Id> {
            self.0.create_task(anchor, directive)
        }
        fn update_task(
            &mut self,
            anchor: &AnchorId,
            entity_id: Id,
            directive: &NoteDirective,
        ) -> KejianResult<()> {
            self.0.update_task(anchor, entity_id, directive)
        }
        fn create_time_entry(
            &mut self,
            anchor: &AnchorId,
            directive: &NoteDirective,
        ) -> KejianResult<Id> {
            self.0.create_time_entry(anchor, directive)
        }
        fn update_time_entry(
            &mut self,
            anchor: &AnchorId,
            entity_id: Id,
            directive: &NoteDirective,
        ) -> KejianResult<()> {
            self.0.update_time_entry(anchor, entity_id, directive)
        }
        fn line_removed(&mut self, anchor: &AnchorId, entity_id: Id) -> KejianResult<()> {
            self.0.line_removed(anchor, entity_id)
        }
        fn write_note_body(&mut self, _body: &str) -> KejianResult<()> {
            Ok(())
        }
    }

    let synth_md = candidates
        .iter()
        .map(|(_, _, _, line)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut outcome = {
        let mut suppressed = SuppressBodySink(&mut *sink);
        sync_note_directives(note_id, &synth_md, refs_in_db, syntax, &mut suppressed)?
    };
    let updated_lines: Vec<&str> = if synth_md.is_empty() {
        Vec::new()
    } else {
        outcome.new_body.split('\n').collect()
    };

    let mut mutated = false;
    fn find_block_mut<'a>(
        blocks: &'a mut [fdl_core::model::Block],
        target: fdl_core::model::BlockId,
    ) -> Option<&'a mut fdl_core::model::Block> {
        for b in blocks {
            if b.id == target {
                return Some(b);
            }
            if let Some(found) = find_block_mut(&mut b.children, target) {
                return Some(found);
            }
            if let fdl_core::model::BlockKind::Table(t) = &mut b.kind {
                for cell in t.rows.iter_mut().flatten() {
                    if let Some(found) = find_block_mut(&mut cell.blocks, target) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    for ((bid, is_todo, orig, orig_synth), new_synth) in candidates.into_iter().zip(updated_lines) {
        if new_synth == orig_synth {
            continue;
        }
        let updated_text = if is_todo {
            new_synth
                .strip_prefix("- [ ] ")
                .or_else(|| new_synth.strip_prefix("- [x] "))
                .or_else(|| new_synth.strip_prefix("- [X] "))
                .unwrap_or(new_synth)
        } else {
            new_synth.strip_prefix("- ").unwrap_or(new_synth)
        };
        if let Some(blk) = find_block_mut(&mut doc.blocks, bid) {
            if let Some(suffix) = updated_text.strip_prefix(&orig) {
                // 纯锚点追加：直接 push 到原 RichText 尾部，100% 保留原有行内颜色/加粗/高亮 runs！
                blk.text.push(suffix, fdl_core::model::Marks::default());
            } else {
                // @time 载荷被重写（例如 @30m -> 09:00-09:30 ^e_...）
                blk.text = fdl_core::model::RichText::plain(updated_text);
            }
            mutated = true;
        }
    }

    outcome.new_body = if mutated {
        let final_xml = fdl_core::docxml::serialize(&doc);
        sink.write_note_body(&final_xml)?;
        final_xml
    } else {
        xml.to_string()
    };
    Ok(outcome)
}

/// 翻转任务行首完成标记，其余（缩进/前缀/文本/锚点）原样保留。
fn set_task_done(line: &str, done: bool) -> String {
    if task_rest(line).is_none() {
        return line.to_string(); // 行已被手改成非任务形态：不动
    }
    let lead = skip_ws(line);
    let after_bullet = skip_ws(&lead[1..]);
    // `[` 的绝对字节位置（bullet 1 字节 + 其间空白）。
    let box_at = line.len() - after_bullet.len();
    let b = line.as_bytes();
    if box_at + 2 >= b.len() || !matches!(b[box_at + 1], b' ' | b'x' | b'X') {
        return line.to_string();
    }
    let mut out = line.to_string();
    out.replace_range(box_at + 1..box_at + 2, if done { "x" } else { " " });
    out
}

/// `@time` 载荷重写为区间文本。载荷 token 的字节区间定位在剥锚点后的
/// 行文上（`time_rest` 返回尾切片，起点可精确反推）。
fn rewrite_time_payload(line: &str, range: &TimeRange, tz: FixedOffset) -> String {
    let (body, anchor) = strip_anchor(line);
    let Some(rest) = time_rest(body) else {
        return line.to_string(); // 无 @time 载荷：不动
    };
    let Some((start, end)) = payload_span(rest) else {
        return line.to_string();
    };
    let rest_start = body.len() - rest.len();
    let out = format!(
        "{}{}{}",
        &body[..rest_start + start],
        fmt_range(range, tz),
        &body[rest_start + end..]
    );
    match anchor {
        // 锚点前空白规范为单个空格（剥锚时保留的行尾空白不外溢）。
        Some(a) => format!("{} {}", out.trim_end(), a.0),
        None => out,
    }
}

/// 载荷在 `rest` 中的字节区间（同 `parse_payload` 的切分规则）。
fn payload_span(rest: &str) -> Option<(usize, usize)> {
    let cut = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let t1 = &rest[..cut];
    if parse_minutes(t1).is_some() || parse_range_token(t1, None).is_some() {
        return Some((0, cut));
    }
    let day = parse_date(t1)?;
    let after = skip_ws(&rest[cut..]);
    let cut2 = after.find(char::is_whitespace).unwrap_or(after.len());
    parse_range_token(&after[..cut2], Some(day))?;
    let t2_start = cut + (rest[cut..].len() - after.len());
    Some((0, t2_start + cut2))
}

/// 区间文本（`tz` 本地墙钟）：同日 `HH:MM-HH:MM`，跨日
/// `YYYY-MM-DD HH:MM-YYYY-MM-DD HH:MM`。
fn fmt_range(r: &TimeRange, tz: FixedOffset) -> String {
    let (s, e) = (r.start.with_timezone(&tz).naive_local(), r.end.with_timezone(&tz).naive_local());
    if s.date() == e.date() {
        format!("{}-{}", s.format("%H:%M"), e.format("%H:%M"))
    } else {
        format!("{}-{}", s.format("%Y-%m-%d %H:%M"), e.format("%Y-%m-%d %H:%M"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_syntax() -> Syntax<'static> {
        fn parse(s: &str) -> NoteDirectiveText {
            let mut t = NoteDirectiveText::default();
            t.title = s.trim().to_string();
            t
        }
        static PARSE: fn(&str) -> NoteDirectiveText = parse;
        Syntax {
            parse_short_syntax: &PARSE,
            today: NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
            tz: FixedOffset::east_opt(0).unwrap(),
            now: "2026-12-26T08:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
        }
    }

    #[test]
    fn task_line_basic_and_star_prefix() {
        let d = parse_note_directives("- [ ] 买牛奶\n* [x] 写周报", &stub_syntax());
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].kind, DirectiveKind::Task { done: false });
        assert_eq!(d[0].text.title, "买牛奶");
        assert_eq!(d[1].kind, DirectiveKind::Task { done: true });
        assert_eq!(d[1].line_no, 1);
    }

    #[test]
    fn ideographic_space_and_anchor_strip() {
        let d = parse_note_directives("-　[ ] 全角空格任务 ^t_abcd0123", &stub_syntax());
        assert_eq!(d.len(), 1);
        let anchor = d[0].anchor.clone().unwrap();
        assert!(anchor.is_task());
        assert_eq!(anchor.0, "^t_abcd0123");
        assert_eq!(d[0].raw_line, "-　[ ] 全角空格任务 ^t_abcd0123");
    }

    #[test]
    fn anchor_requires_leading_whitespace_boundary() {
        // 无空白的 `foo^t_xxxx` 不是行尾锚点：不剥、不误当绑定键。
        let (body, anchor) = strip_anchor("正文foo^t_abcd1234");
        assert!(anchor.is_none());
        assert_eq!(body, "正文foo^t_abcd1234");
        // 空白（半角/全角）分隔或行首恰为锚点才剥。
        let (_, anchor) = strip_anchor("正文 ^t_abcd1234");
        assert_eq!(anchor.unwrap().0, "^t_abcd1234");
        let (_, anchor) = strip_anchor("正文\u{3000}^e_0000abcd");
        assert_eq!(anchor.unwrap().0, "^e_0000abcd");
        let (_, anchor) = strip_anchor("^t_abcd1234");
        assert!(anchor.is_some());
        // 解析层：无边界锚点整段留在文本，不产生 anchor
        let d = parse_note_directives("- [ ] 正文foo^t_abcd1234", &stub_syntax());
        assert!(d[0].anchor.is_none());
    }

    #[test]
    fn anchor_kind_mismatch_is_dropped() {
        let d = parse_note_directives("- [x] 任务 ^e_00000001", &stub_syntax());
        assert!(d[0].anchor.is_none()); // ^e_ 在任务行上无效
    }

    #[test]
    fn fenced_lines_are_ignored() {
        let md = "- [ ] 真\n```rust\n- [ ] 假\n- @time 09:00-10:00 假\n```\n~~~\n- [x] 假\n~~~\n- [ ] 也真";
        let d = parse_note_directives(md, &stub_syntax());
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].text.title, "真");
        assert_eq!(d[1].text.title, "也真");
    }

    #[test]
    fn nolink_skipped() {
        let d = parse_note_directives("- [ ] 普通清单 #nolink\n- [ ] 正常", &stub_syntax());
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].text.title, "正常");
    }

    #[test]
    fn time_entry_three_forms() {
        let md = "- @time 09:00-10:30 晨会\n- @time 2026-12-27 22:00-23:00 夜班\n- @time @1h30m 深度工作";
        let d = parse_note_directives(md, &stub_syntax());
        assert_eq!(d.len(), 3);
        let r1 = d[0].text.time.unwrap();
        assert_eq!(r1.start, "2026-12-26T09:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        assert_eq!(r1.end, "2026-12-26T10:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        assert_eq!(d[0].text.title, "晨会");
        let r2 = d[1].text.time.unwrap();
        assert_eq!(r2.start, "2026-12-27T22:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        // @1h30m：相对区间 now..now+90m（与 short_syntax 对齐）
        let r3 = d[2].text.time.unwrap();
        assert_eq!(r3.start, "2026-12-26T08:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        assert_eq!(r3.end, "2026-12-26T09:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        assert_eq!(d[2].text.title, "深度工作");
    }

    #[test]
    fn overnight_range_rolls_one_day() {
        let d = parse_note_directives("- @time 22:00-01:00 值守", &stub_syntax());
        let r = d[0].text.time.unwrap();
        assert_eq!(r.start.date_naive(), NaiveDate::from_ymd_opt(2026, 12, 26).unwrap());
        assert_eq!(r.end.date_naive(), NaiveDate::from_ymd_opt(2026, 12, 27).unwrap());
    }

    #[test]
    fn malformed_time_lines_are_ignored() {
        let md = "- @timer 09:00-10:00\n- @time nope\n- @time\n- @time 25:00-26:00";
        assert!(parse_note_directives(md, &stub_syntax()).is_empty());
    }

    #[test]
    fn anchor_for_prefix_and_no_collision() {
        let existing = vec![AnchorId("^t_00000000".into())];
        let a = anchor_for(&DirectiveKind::Task { done: false }, &existing);
        assert!(a.is_task() && a.0.len() == 11 && a != existing[0]);
        let e = anchor_for(&DirectiveKind::TimeEntry, &[]);
        assert!(e.is_time_entry());
    }

    #[test]
    fn set_task_done_flips_marker_keeps_rest() {
        let line = "- [ ] 买牛奶 ^t_abcd0123";
        assert_eq!(set_task_done(line, true), "- [x] 买牛奶 ^t_abcd0123");
        let line2 = "* 　[x]写完";
        assert_eq!(set_task_done(line2, false), "* 　[ ]写完");
    }

    #[test]
    fn rewrite_minutes_payload_to_range() {
        let utc = FixedOffset::east_opt(0).unwrap();
        let line = "- @time @45m 深度工作 ^e_ff000001";
        let range = TimeRange {
            start: "2026-12-26T14:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
            end: "2026-12-26T14:45:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
        };
        assert_eq!(
            rewrite_time_payload(line, &range, utc),
            "- @time 14:00-14:45 深度工作 ^e_ff000001"
        );
    }

    #[test]
    fn rewrite_range_payload_cross_day_and_tz() {
        let utc = FixedOffset::east_opt(0).unwrap();
        let line = "- @time 09:00-10:00 晨会 ^e_ff000002";
        let range = TimeRange {
            start: "2026-12-26T22:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
            end: "2026-12-27T06:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
        };
        assert_eq!(
            rewrite_time_payload(line, &range, utc),
            "- @time 2026-12-26 22:00-2026-12-27 06:00 晨会 ^e_ff000002"
        );
        // 东八区：22:00Z→次日 06:00、06:00Z→次日 14:00，落在同一本地日 → 仅 HH:MM
        let cst = FixedOffset::east_opt(8 * 3600).unwrap();
        assert_eq!(
            rewrite_time_payload(line, &range, cst),
            "- @time 06:00-14:00 晨会 ^e_ff000002"
        );
    }
}
