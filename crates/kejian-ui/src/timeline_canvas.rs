//! 交互式 TimeTagger 风格时间轴画布：
//! - **日视图**：左侧圆角竖直时间轨 + 斜角连接颈（beveled polygon）+ 智能防重叠圆角记录卡片 + 内联 `#标签` 高亮 + 虚线 Now 指示；
//! - **周视图**：周一至周日 7 列交互网格，支持跨天拖拽移动；
//! - 全视图统一支持：拖拽空白创建区间、拖拽上下边缘调时、整块移动、磁吸邻近块/Now、双击填缝/编辑、⌘+滚轮/双指缩放、`Shift` 1 分钟微调。

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use chrono::{Datelike, Duration, NaiveDate};
use cpui::{
    Color, CursorIcon, Font, Frame, Key, Rect, Response, Stroke, StrokeStyle, TextDirection, Theme,
    Ui,
};
use kejian_core::timeline_colors::split_text_and_tags;
pub use kejian_core::timeline_colors::extract_inline_tags;
use kejian_core::Id;

use crate::state::{
    resolve_block_stripes, weekday_zh, BlockKind, TimelineBlock, TimelineColorPrefs,
};

/// `ui.custom_area` / `App::paint` 共享的时间轴画布标签。
pub const TIMELINE_CANVAS_TAG: u32 = 105;

const LEFT_GUTTER: f32 = 54.0;
const RAIL_W: f32 = 34.0;
const NECK_W: f32 = 22.0;
const CARD_MIN_H: f32 = 34.0;
const CARD_GAP: f32 = 5.0;
const CARD_COL_GAP: f32 = 6.0;
const CARD_MIN_COL_W: f32 = 116.0;
const RIGHT_PAD: f32 = 10.0;

#[inline]
fn kind_sort_rank(kind: BlockKind) -> u8 {
    match kind {
        BlockKind::Actual => 0,
        BlockKind::Planned => 1,
        BlockKind::Fixed => 2,
    }
}
const BOTTOM_PAD: f32 = 12.0;
const TOP_PAD_DAY: f32 = 14.0;
const TOP_PAD_WEEK: f32 = 34.0;
const EDGE_HIT_PX: f32 = 10.0;
const MIN_VIEW_SPAN_MIN: f32 = 120.0;
const MAX_VIEW_SPAN_MIN: f32 = 1440.0;
const MIN_BLOCK_MIN: i32 = 5;
const MAGNET_RADIUS_PX: f32 = 8.0;

/// 根据画布宽度返回日视图 `(轨道宽度, 斜角连接颈宽度)`，渲染与命中测试共享同一来源。
#[inline]
fn day_rail_metrics(w: f32) -> (f32, f32) {
    if w < 380.0 {
        (24.0, 14.0)
    } else {
        (RAIL_W, NECK_W)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeEdge {
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineContextTarget {
    Block(Id),
    Empty { date: NaiveDate, min: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineCanvasAction {
    OpenCreateDialog {
        date: NaiveDate,
        start_min: i32,
        end_min: i32,
        running: bool,
    },
    OpenEditDialog {
        block_id: Id,
    },
    CommitUpdateTime {
        block_id: Id,
        date: NaiveDate,
        start_min: i32,
        end_min: i32,
    },
    DeleteBlock {
        block_id: Id,
    },
    JumpToTask {
        task_id: Id,
    },
}

#[derive(Debug, Clone)]
enum TimelineDrag {
    Create {
        col: usize,
        date: NaiveDate,
        anchor_min: i32,
        start_ptr: (f32, f32),
        active: bool,
        cur_start: i32,
        cur_end: i32,
        snap_line: Option<i32>,
    },
    Resize {
        block_id: Id,
        col: usize,
        date: NaiveDate,
        edge: ResizeEdge,
        orig_start: i32,
        orig_end: i32,
        cur_start: i32,
        cur_end: i32,
        running: bool,
        snap_line: Option<i32>,
        color: u32,
    },
    Move {
        block_id: Id,
        orig_date: NaiveDate,
        orig_start: i32,
        orig_end: i32,
        duration_min: i32,
        grab_offset_min: f32,
        start_ptr: (f32, f32),
        active: bool,
        cur_col: usize,
        cur_date: NaiveDate,
        cur_start: i32,
        cur_end: i32,
        snap_line: Option<i32>,
        color: u32,
        title: String,
    },
}

#[derive(Debug, Clone)]
struct RenderedBlockHit {
    id: Id,
    kind: BlockKind,
    task_id: Option<Id>,
    date: NaiveDate,
    col: usize,
    start_min: i32,
    end_min: i32,
    running: bool,
    /// 竖直轨道内的色条矩形（日视图）或网格列矩形（周视图）。
    rail_rect: Rect,
    /// 右侧展开的圆角记录卡片矩形（日视图）或与 `rail_rect` 相同（周视图）。
    card_rect: Rect,
    /// 日视图重叠分栏列号（0 = 最左列，绘制斜角连接颈）。
    card_col: usize,
    title: String,
    color: u32,
    stripe_colors: Vec<u32>,
    pinned: bool,
    dimmed: bool,
}

#[derive(Debug, Clone, Default)]
struct TimelineRenderSnapshot {
    w: f32,
    h: f32,
    is_week: bool,
    visible_dates: Vec<NaiveDate>,
    today: Option<NaiveDate>,
    now_min: i32,
    blocks: Vec<RenderedBlockHit>,
    source_blocks: Vec<TimelineBlock>,
    drag_ghost: Option<DragGhost>,
}

#[derive(Debug, Clone)]
struct DragGhost {
    col: usize,
    start_min: i32,
    end_min: i32,
    color: u32,
    label: String,
    snap_line: Option<i32>,
    is_create: bool,
}

/// 交互式时间轴画布状态机。
#[derive(Debug, Clone)]
pub struct TimelineCanvasState {
    pub view_start_min: f32,
    pub view_span_min: f32,
    pub selected_block_id: Option<Id>,
    pub active_tag_filter: Option<String>,
    pub hovered_block_id: Option<Id>,
    pub hovered_edge: Option<(Id, ResizeEdge)>,
    pub hover_time: Option<(usize, i32)>,
    drag: Option<TimelineDrag>,
    pointer_down: bool,
    pub consumed_wheel: bool,
    pub ctx_target: Option<TimelineContextTarget>,
    pub drop_preview: Option<(usize, i32, i32, String)>,
    last_rect_size: (f32, f32),
    color_prefs: TimelineColorPrefs,
    color_prefs_rev: u64,
    render_snap: TimelineRenderSnapshot,
}

impl Default for TimelineCanvasState {
    fn default() -> Self {
        Self {
            view_start_min: 450.0, // 07:30
            view_span_min: 690.0,  // 11.5h -> 19:00
            selected_block_id: None,
            active_tag_filter: None,
            hovered_block_id: None,
            hovered_edge: None,
            hover_time: None,
            drag: None,
            pointer_down: false,
            consumed_wheel: false,
            ctx_target: None,
            drop_preview: None,
            last_rect_size: (720.0, 520.0),
            color_prefs: TimelineColorPrefs::default(),
            color_prefs_rev: 0,
            render_snap: TimelineRenderSnapshot::default(),
        }
    }
}

impl TimelineCanvasState {
    /// 同步组织级时间块配色偏好，供多标签叠色条、内联 `#tag` 着色与重绘哈希使用。
    pub fn sync_color_prefs(&mut self, prefs: &TimelineColorPrefs) {
        if &self.color_prefs != prefs {
            self.color_prefs = prefs.clone();
            let mut h = DefaultHasher::new();
            (prefs.priority as u8).hash(&mut h);
            prefs.unassigned_color.hash(&mut h);
            prefs.planned_color.hash(&mut h);
            prefs.fixed_color.hash(&mut h);
            prefs.tag_colors.hash(&mut h);
            self.color_prefs_rev = h.finish();
        }
    }

    pub fn context_target(&self) -> Option<&TimelineContextTarget> {
        self.ctx_target.as_ref()
    }

    pub fn has_active_drag(&self) -> bool {
        self.drag.is_some()
    }

    /// Esc 取消当前拖拽或选中块，返回是否消费了 Esc。
    pub fn cancel_drag_or_selection(&mut self) -> bool {
        if self.drag.take().is_some() {
            self.pointer_down = false;
            return true;
        }
        if self.selected_block_id.take().is_some() {
            return true;
        }
        false
    }

    /// 关窗退居托盘时释放渲染快照与瞬态交互状态，保留视口缩放位置、标签筛选与配色偏好。
    pub fn release_render_caches(&mut self) {
        self.render_snap = TimelineRenderSnapshot::default();
        self.drop_preview = None;
        self.drag = None;
        self.pointer_down = false;
        self.hovered_block_id = None;
        self.hovered_edge = None;
        self.hover_time = None;
        self.ctx_target = None;
        self.consumed_wheel = false;
    }

    pub fn fit_workday(&mut self) {
        self.view_start_min = 480.0;
        self.view_span_min = 660.0;
    }

    pub fn fit_full_day(&mut self) {
        self.view_start_min = 0.0;
        self.view_span_min = 1440.0;
    }

    pub fn zoom_detail(&mut self, center_min: f32) {
        self.view_span_min = 240.0;
        self.view_start_min = (center_min - self.view_span_min * 0.5)
            .clamp(0.0, MAX_VIEW_SPAN_MIN - self.view_span_min);
    }

    /// 将视口纵向居中定位到指定分钟（如当前时刻）。
    /// 若当前处于近似 24h 全景视图（跨度 >= 1200 分钟），自动收窄为 8 小时（480 分钟）聚焦窗口以便清晰查看；
    /// 否则保留用户当前缩放跨度。
    pub fn focus_minute(&mut self, target_min: f32) {
        if !target_min.is_finite() {
            return;
        }
        let target = target_min.clamp(0.0, MAX_VIEW_SPAN_MIN);
        let span = if self.view_span_min >= 1200.0 {
            480.0
        } else {
            self.view_span_min.clamp(MIN_VIEW_SPAN_MIN, MAX_VIEW_SPAN_MIN)
        };
        self.view_span_min = span;
        self.view_start_min = (target - span * 0.5).clamp(0.0, MAX_VIEW_SPAN_MIN - span);
    }

    /// 若 `target_min` 落在当前视口外或过于贴近上下边缘，则将其居中定位；
    /// 若已处于视口舒适区内，则保持用户当前视图不动。
    pub fn ensure_minute_visible(&mut self, target_min: f32) {
        if !target_min.is_finite() {
            return;
        }
        let target = target_min.clamp(0.0, MAX_VIEW_SPAN_MIN);
        let margin = (self.view_span_min * 0.12).min(60.0);
        let vis_start = self.view_start_min + margin;
        let vis_end = self.view_start_min + self.view_span_min - margin;
        if target < vis_start || target > vis_end {
            self.focus_minute(target);
        }
    }

    /// 围绕画布纵向比例 `anchor_y_frac`（0..=1）平滑缩放时间范围。
    pub fn zoom_around(&mut self, factor: f32, anchor_y_frac: f32) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let frac = anchor_y_frac.clamp(0.0, 1.0);
        let anchor_min = self.view_start_min + frac * self.view_span_min;
        let next_span = (self.view_span_min / factor).clamp(MIN_VIEW_SPAN_MIN, MAX_VIEW_SPAN_MIN);
        let next_start = (anchor_min - frac * next_span).clamp(0.0, MAX_VIEW_SPAN_MIN - next_span);
        self.view_span_min = next_span;
        self.view_start_min = next_start;
    }

    /// 按垂直像素偏移平移视口（滚轮向下时 `dy > 0`，显示更晚时刻）。
    pub fn pan_by_pixels(&mut self, dy: f32, plot_h: f32) {
        if plot_h <= 1.0 || self.view_span_min >= MAX_VIEW_SPAN_MIN - 0.5 {
            return;
        }
        let delta_min = (dy / plot_h) * self.view_span_min;
        self.view_start_min =
            (self.view_start_min + delta_min).clamp(0.0, MAX_VIEW_SPAN_MIN - self.view_span_min);
    }

    /// 将归一化坐标 `(rx, ry)` 映射为目标列下标、日期与 15 分钟对齐的起始分钟数。
    pub fn drop_slot_from_relative(
        &self,
        w: f32,
        h: f32,
        visible_dates: &[NaiveDate],
        rx: f32,
        ry: f32,
    ) -> Option<(usize, NaiveDate, i32)> {
        if visible_dates.is_empty() || w <= 1.0 || h <= 1.0 {
            return None;
        }
        let is_week = visible_dates.len() > 1;
        let plot = self.plot_rect(w, h, is_week);
        let px = (rx.clamp(0.0, 1.0)) * w;
        let py = (ry.clamp(0.0, 1.0)) * h;
        let col = self.x_to_col(px, plot, visible_dates.len());
        let date = visible_dates.get(col).copied()?;
        let raw_m = self.y_to_min(py, plot);
        let (snapped, _) = snap_minute(raw_m, 15, &[], 0.0);
        Some((col, date, snapped.clamp(0, 1425)))
    }

    /// 返回当前可见绘图区矩形（画布局部坐标）。
    pub fn plot_rect(&self, w: f32, h: f32, is_week: bool) -> Rect {
        let top_pad = if is_week { TOP_PAD_WEEK } else { TOP_PAD_DAY };
        Rect::new(
            LEFT_GUTTER,
            top_pad,
            (w - LEFT_GUTTER - RIGHT_PAD).max(80.0),
            (h - top_pad - BOTTOM_PAD).max(80.0),
        )
    }

    #[cfg(any(test, debug_assertions))]
    pub fn block_hit_rect(&self, id: Id) -> Option<Rect> {
        self.render_snap
            .blocks
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.card_rect)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn block_rail_rect(&self, id: Id) -> Option<Rect> {
        self.render_snap
            .blocks
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.rail_rect)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn last_plot_rect(&self) -> Rect {
        self.plot_rect(
            self.render_snap.w.max(self.last_rect_size.0),
            self.render_snap.h.max(self.last_rect_size.1),
            self.render_snap.is_week,
        )
    }

    /// 计算确定性重绘版本号（供 `custom_area.revision(...)` 使用）。
    pub fn paint_revision(
        &self,
        blocks: &[TimelineBlock],
        visible_dates: &[NaiveDate],
        now_min: i32,
        dark: bool,
        accent: u32,
    ) -> u64 {
        let mut h = DefaultHasher::new();
        self.view_start_min.to_bits().hash(&mut h);
        self.view_span_min.to_bits().hash(&mut h);
        (
            self.last_rect_size.0.round() as i32,
            self.last_rect_size.1.round() as i32,
        )
            .hash(&mut h);
        self.selected_block_id.hash(&mut h);
        self.active_tag_filter.hash(&mut h);
        self.hovered_block_id.hash(&mut h);
        self.hovered_edge
            .map(|(id, e)| (id, e as u8))
            .hash(&mut h);
        self.hover_time.hash(&mut h);
        now_min.hash(&mut h);
        dark.hash(&mut h);
        accent.hash(&mut h);
        self.color_prefs_rev.hash(&mut h);
        visible_dates.hash(&mut h);
        for b in blocks {
            if !visible_dates.contains(&b.date) {
                continue;
            }
            b.id.hash(&mut h);
            (b.kind as u8).hash(&mut h);
            b.title.hash(&mut h);
            b.date.hash(&mut h);
            b.start_min.hash(&mut h);
            b.end_min.hash(&mut h);
            b.lane.hash(&mut h);
            b.lane_count.hash(&mut h);
            b.color.hash(&mut h);
            b.color_override.hash(&mut h);
            b.running.hash(&mut h);
            b.pinned.hash(&mut h);
        }
        if let Some(ref d) = self.drag {
            match d {
                TimelineDrag::Create {
                    col,
                    active,
                    cur_start,
                    cur_end,
                    snap_line,
                    ..
                } => {
                    1u8.hash(&mut h);
                    col.hash(&mut h);
                    active.hash(&mut h);
                    cur_start.hash(&mut h);
                    cur_end.hash(&mut h);
                    snap_line.hash(&mut h);
                }
                TimelineDrag::Resize {
                    block_id,
                    cur_start,
                    cur_end,
                    snap_line,
                    ..
                } => {
                    2u8.hash(&mut h);
                    block_id.hash(&mut h);
                    cur_start.hash(&mut h);
                    cur_end.hash(&mut h);
                    snap_line.hash(&mut h);
                }
                TimelineDrag::Move {
                    block_id,
                    active,
                    cur_col,
                    cur_start,
                    cur_end,
                    snap_line,
                    ..
                } => {
                    3u8.hash(&mut h);
                    block_id.hash(&mut h);
                    active.hash(&mut h);
                    cur_col.hash(&mut h);
                    cur_start.hash(&mut h);
                    cur_end.hash(&mut h);
                    snap_line.hash(&mut h);
                }
            }
        }
        if let Some((col, sm, em, ref title)) = self.drop_preview {
            9u8.hash(&mut h);
            col.hash(&mut h);
            sm.hash(&mut h);
            em.hash(&mut h);
            title.hash(&mut h);
        }
        h.finish()
    }

    fn y_to_min(&self, py: f32, plot: Rect) -> f32 {
        let frac = ((py - plot.y) / plot.h.max(1.0)).clamp(0.0, 1.0);
        (self.view_start_min + frac * self.view_span_min).clamp(0.0, 1440.0)
    }

    fn min_to_y(&self, min: f32, plot: Rect) -> f32 {
        plot.y + ((min - self.view_start_min) / self.view_span_min.max(1.0)) * plot.h
    }

    fn x_to_col(&self, px: f32, plot: Rect, cols: usize) -> usize {
        if cols <= 1 {
            return 0;
        }
        let col_w = plot.w / cols as f32;
        (((px - plot.x) / col_w.max(1.0)).floor() as isize).clamp(0, cols as isize - 1) as usize
    }

    fn step_for_input(&self, shift: bool) -> i32 {
        if shift {
            1
        } else if self.view_span_min <= 600.0 {
            5
        } else {
            15
        }
    }

    fn magnet_radius_min(&self, plot: Rect) -> f32 {
        (MAGNET_RADIUS_PX / plot.h.max(1.0)) * self.view_span_min
    }

    fn collect_magnet_targets(
        blocks: &[TimelineBlock],
        date: NaiveDate,
        exclude_id: Option<Id>,
        today: NaiveDate,
        now_min: i32,
    ) -> Vec<i32> {
        let mut out = Vec::new();
        for b in blocks {
            if b.date == date && Some(b.id) != exclude_id {
                out.push(b.start_min);
                out.push(b.end_min);
            }
        }
        if date == today {
            out.push(now_min.clamp(0, 1440));
        }
        out
    }

    fn matches_tag_filter(b: &TimelineBlock, filter_lower: Option<&str>) -> bool {
        let Some(fl) = filter_lower else {
            return true;
        };
        if fl == "未分类" {
            return b.tags.is_empty() && extract_inline_tags(&b.title).is_empty();
        }
        b.tags.iter().any(|tg| tg.to_lowercase() == fl)
            || b.title.to_lowercase().contains(&format!("#{fl}"))
    }

    fn hit_test_block(&self, px: f32, py: f32) -> Option<(RenderedBlockHit, Option<ResizeEdge>)> {
        for hit in self.render_snap.blocks.iter().rev() {
            let in_rail = hit.rail_rect.contains(px, py);
            let in_card = hit.card_rect.contains(px, py);
            if !in_rail && !in_card {
                continue;
            }
            if matches!(hit.kind, BlockKind::Actual | BlockKind::Planned) {
                let target_r = if in_rail { hit.rail_rect } else { hit.card_rect };
                let edge_h = EDGE_HIT_PX.min(target_r.h * 0.35);
                if py - target_r.y <= edge_h {
                    return Some((hit.clone(), Some(ResizeEdge::Start)));
                }
                if !hit.running && (target_r.y + target_r.h) - py <= edge_h {
                    return Some((hit.clone(), Some(ResizeEdge::End)));
                }
            }
            return Some((hit.clone(), None));
        }
        None
    }

    fn compute_layout_hits(
        &self,
        w: f32,
        h: f32,
        blocks: &[TimelineBlock],
        visible_dates: &[NaiveDate],
    ) -> Vec<RenderedBlockHit> {
        let is_week = visible_dates.len() > 1;
        let plot = self.plot_rect(w, h, is_week);
        let filter_lower = self.active_tag_filter.as_deref().map(str::to_lowercase);
        let view_end = self.view_start_min + self.view_span_min;

        let mut hits = Vec::new();
        if !is_week {
            // ── 日视图：TimeTagger 竖直时间轨 + 重叠分栏卡片（避免长块把重叠短块推至底端）──
            let Some(&day_date) = visible_dates.first() else {
                return Vec::new();
            };
            let rail_x = plot.x;
            let (rail_w, neck_w) = day_rail_metrics(w);
            let card_x = rail_x + rail_w + neck_w;
            let card_area_w = (w - card_x - RIGHT_PAD).max(120.0);
            let max_cols = ((card_area_w + CARD_COL_GAP) / CARD_MIN_COL_W)
                .floor()
                .clamp(1.0, 3.0) as usize;

            let mut day_blocks: Vec<&TimelineBlock> = blocks
                .iter()
                .filter(|b| {
                    b.date == day_date
                        && (b.end_min as f32) >= self.view_start_min - 5.0
                        && (b.start_min as f32) <= view_end + 5.0
                })
                .collect();
            day_blocks.sort_by_key(|b| {
                (
                    b.start_min,
                    b.end_min,
                    b.lane,
                    kind_sort_rank(b.kind),
                    b.id,
                )
            });

            // 预计算每张卡片的可视裁剪纵坐标、水平分栏区间
            struct CardBox {
                cx: f32,
                cw: f32,
                cy: f32,
                ch: f32,
                card_col: usize,
                y0: f32,
                y1: f32,
            }
            let mut boxes: Vec<CardBox> = day_blocks
                .iter()
                .map(|b| {
                    let (col_cnt, card_col) = if b.lane_count > 1 && max_cols > 1 {
                        let cc = b.lane_count.min(max_cols);
                        (cc, b.lane % cc)
                    } else {
                        (1, 0)
                    };
                    let y0 = self
                        .min_to_y(b.start_min as f32, plot)
                        .clamp(plot.y, plot.y + plot.h);
                    let y1 = self
                        .min_to_y(b.end_min as f32, plot)
                        .clamp(y0, plot.y + plot.h);
                    let min_h = if col_cnt > 1 { 42.0 } else { CARD_MIN_H };
                    let ch = (y1 - y0).max(min_h).min(plot.h);
                    let cy = ((y0 + y1) * 0.5 - ch * 0.5)
                        .clamp(plot.y, (plot.y + plot.h - ch).max(plot.y));
                    let cw = if col_cnt > 1 {
                        ((card_area_w - CARD_COL_GAP * (col_cnt - 1) as f32) / col_cnt as f32)
                            .max(60.0)
                    } else {
                        card_area_w
                    };
                    let cx = card_x + card_col as f32 * (cw + CARD_COL_GAP);
                    CardBox {
                        cx,
                        cw,
                        cy,
                        ch,
                        card_col,
                        y0,
                        y1,
                    }
                })
                .collect();

            // 按水平实际重叠关系推开卡片（并行分栏卡片互不推移）
            for i in 1..boxes.len() {
                let mut target_y = boxes[i].cy;
                let xi0 = boxes[i].cx;
                let xi1 = boxes[i].cx + boxes[i].cw;
                for j in 0..i {
                    let xj0 = boxes[j].cx;
                    let xj1 = boxes[j].cx + boxes[j].cw;
                    if xi0 < xj1 - 0.5 && xj0 < xi1 - 0.5 {
                        let prev_bottom = boxes[j].cy + boxes[j].ch + CARD_GAP;
                        if target_y < prev_bottom {
                            target_y = prev_bottom;
                        }
                    }
                }
                boxes[i].cy = target_y;
            }
            // 若底边溢出，仅按水平重叠关系反向适度回收
            let max_bottom = plot.y + plot.h;
            for i in (0..boxes.len()).rev() {
                let limit_bottom = (max_bottom - boxes[i].ch).max(plot.y);
                if boxes[i].cy > limit_bottom {
                    boxes[i].cy = limit_bottom;
                }
                let xi0 = boxes[i].cx;
                let xi1 = boxes[i].cx + boxes[i].cw;
                let max_prev_bottom = boxes[i].cy - CARD_GAP;
                for j in (0..i).rev() {
                    let xj0 = boxes[j].cx;
                    let xj1 = boxes[j].cx + boxes[j].cw;
                    if xi0 < xj1 - 0.5 && xj0 < xi1 - 0.5 {
                        let max_y = (max_prev_bottom - boxes[j].ch).max(plot.y);
                        if boxes[j].cy > max_y {
                            boxes[j].cy = max_y;
                        }
                    }
                }
            }

            for (b, bx) in day_blocks.into_iter().zip(boxes) {
                let y0 = bx.y0;
                let y1 = bx.y1.max(y0 + 6.0).min((plot.y + plot.h).max(y0 + 6.0));
                let lane_cnt = b.lane_count.max(1) as f32;
                let inner_rail_w = (rail_w - 6.0).max(8.0);
                let lw = inner_rail_w / lane_cnt;
                let rx = rail_x + 3.0 + b.lane as f32 * lw;
                let rw = (lw - if lane_cnt > 1.5 { 1.5 } else { 0.0 }).max(5.0);
                let rail_rect = Rect::new(rx, y0, rw, (y1 - y0).max(8.0));
                let card_rect = Rect::new(bx.cx, bx.cy, bx.cw, bx.ch);
                let dimmed = !Self::matches_tag_filter(b, filter_lower.as_deref());
                let stripe_colors = resolve_block_stripes(
                    &self.color_prefs,
                    b.color_override,
                    b.kind,
                    &b.tags,
                    b.color,
                );
                hits.push(RenderedBlockHit {
                    id: b.id,
                    kind: b.kind,
                    task_id: b.task_id,
                    date: b.date,
                    col: 0,
                    start_min: b.start_min,
                    end_min: b.end_min,
                    running: b.running,
                    rail_rect,
                    card_rect,
                    card_col: bx.card_col,
                    title: b.title.clone(),
                    color: b.color,
                    stripe_colors,
                    pinned: b.pinned,
                    dimmed,
                });
            }
        } else {
            // ── 周视图：7 列交互网格 ──
            let cols = visible_dates.len().max(1);
            let col_w = plot.w / cols as f32;
            for b in blocks {
                let Some(col) = visible_dates.iter().position(|d| *d == b.date) else {
                    continue;
                };
                if (b.end_min as f32) < self.view_start_min - 5.0
                    || (b.start_min as f32) > view_end + 5.0
                {
                    continue;
                }
                let lane_cnt = b.lane_count.max(1) as f32;
                let inner_w = (col_w - 6.0).max(20.0);
                let lane_w = inner_w / lane_cnt;
                let x = plot.x + col as f32 * col_w + 3.0 + b.lane as f32 * lane_w;
                let bw = (lane_w - if lane_cnt > 1.5 { 2.5 } else { 0.0 }).max(16.0);
                let y0 = self.min_to_y(b.start_min as f32, plot);
                let y1 = self.min_to_y(b.end_min as f32, plot);
                let rect = Rect::new(x, y0, bw, (y1 - y0).max(18.0));
                let dimmed = !Self::matches_tag_filter(b, filter_lower.as_deref());
                let stripe_colors = resolve_block_stripes(
                    &self.color_prefs,
                    b.color_override,
                    b.kind,
                    &b.tags,
                    b.color,
                );
                hits.push(RenderedBlockHit {
                    id: b.id,
                    kind: b.kind,
                    task_id: b.task_id,
                    date: b.date,
                    col,
                    start_min: b.start_min,
                    end_min: b.end_min,
                    running: b.running,
                    rail_rect: rect,
                    card_rect: rect,
                    card_col: 0,
                    title: b.title.clone(),
                    color: b.color,
                    stripe_colors,
                    pinned: b.pinned,
                    dimmed,
                });
            }
        }

        // 先画固定/计划，再画实际块（确定性排序保证实际工时与稳定 ID 优先命中）
        hits.sort_by_key(|hb| {
            (
                match hb.kind {
                    BlockKind::Fixed => 0u8,
                    BlockKind::Planned => 1u8,
                    BlockKind::Actual => 2u8,
                },
                hb.start_min,
                hb.end_min,
                hb.id,
            )
        });
        hits
    }

    fn rebuild_layout(
        &mut self,
        w: f32,
        h: f32,
        blocks: &[TimelineBlock],
        visible_dates: &[NaiveDate],
        today: NaiveDate,
        now_min: i32,
    ) {
        let is_week = visible_dates.len() > 1;
        let hits = self.compute_layout_hits(w, h, blocks, visible_dates);
        let source_blocks: Vec<TimelineBlock> = blocks
            .iter()
            .filter(|b| visible_dates.contains(&b.date))
            .cloned()
            .collect();

        let drag_ghost = self.drag.as_ref().and_then(|d| match d {
            TimelineDrag::Create {
                col,
                active: true,
                cur_start,
                cur_end,
                snap_line,
                ..
            } => Some(DragGhost {
                col: *col,
                start_min: *cur_start,
                end_min: *cur_end,
                color: 0x3B63D6,
                label: format!(
                    "{}–{} · {}",
                    format_hhmm(*cur_start),
                    format_hhmm(*cur_end),
                    format_duration_hm((*cur_end - *cur_start).max(0))
                ),
                snap_line: *snap_line,
                is_create: true,
            }),
            TimelineDrag::Create { active: false, .. } => None,
            TimelineDrag::Resize {
                col,
                cur_start,
                cur_end,
                color,
                snap_line,
                ..
            } => Some(DragGhost {
                col: *col,
                start_min: *cur_start,
                end_min: *cur_end,
                color: *color,
                label: format!(
                    "{}–{} · {}",
                    format_hhmm(*cur_start),
                    format_hhmm(*cur_end),
                    format_duration_hm((*cur_end - *cur_start).max(0))
                ),
                snap_line: *snap_line,
                is_create: false,
            }),
            TimelineDrag::Move {
                active,
                cur_col,
                cur_start,
                cur_end,
                color,
                snap_line,
                title,
                ..
            } if *active => Some(DragGhost {
                col: *cur_col,
                start_min: *cur_start,
                end_min: *cur_end,
                color: *color,
                label: format!(
                    "{}  {}–{}",
                    title,
                    format_hhmm(*cur_start),
                    format_hhmm(*cur_end)
                ),
                snap_line: *snap_line,
                is_create: false,
            }),
            _ => None,
        });

        self.last_rect_size = (w, h);
        self.render_snap = TimelineRenderSnapshot {
            w,
            h,
            is_week,
            visible_dates: visible_dates.to_vec(),
            today: visible_dates.contains(&today).then_some(today),
            now_min,
            blocks: hits,
            source_blocks,
            drag_ghost,
        };
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_ui(
        &mut self,
        ui: &mut Ui<'_>,
        resp: &Response,
        blocks: &[TimelineBlock],
        visible_dates: &[NaiveDate],
        today: NaiveDate,
        now_min: i32,
        allow_keyboard: bool,
    ) -> Vec<TimelineCanvasAction> {
        let mut actions = Vec::new();
        self.consumed_wheel = false;

        let rect = resp.rect();
        let w = rect.w.max(120.0);
        let h = rect.h.max(120.0);
        let is_week = visible_dates.len() > 1;
        let plot = self.plot_rect(w, h, is_week);

        self.rebuild_layout(w, h, blocks, visible_dates, today, now_min);

        let local_ptr = ui.pointer().map(|(x, y)| (x - rect.x, y - rect.y));
        let shift = ui.input().shift;
        let scroll_dy = ui.input().scroll;
        let step = self.step_for_input(shift);
        let mag_r = self.magnet_radius_min(plot);

        // 1. 双指 / ⌘+滚轮 缩放
        if let Some(pinch) = ui.pinch_on(resp) {
            let frac = ((pinch.center.1 - plot.y) / plot.h.max(1.0)).clamp(0.0, 1.0);
            self.zoom_around(pinch.factor, frac);
            self.consumed_wheel = true;
            self.rebuild_layout(w, h, blocks, visible_dates, today, now_min);
        } else if resp.hovered()
            && scroll_dy.abs() > 0.01
            && self.view_span_min < MAX_VIEW_SPAN_MIN - 0.5
        {
            self.pan_by_pixels(scroll_dy, plot.h);
            self.consumed_wheel = true;
            self.rebuild_layout(w, h, blocks, visible_dates, today, now_min);
        }

        // 2. 悬停态与光标
        self.hovered_block_id = None;
        self.hovered_edge = None;
        self.hover_time = None;
        if let Some(ref drag) = self.drag {
            let cur = match drag {
                TimelineDrag::Resize { .. } => CursorIcon::ResizeVertical,
                TimelineDrag::Move { active: true, .. } => CursorIcon::Grabbing,
                _ => CursorIcon::Default,
            };
            ui.set_cursor(cur);
        } else if resp.hovered()
            && let Some((px, py)) = local_ptr
        {
            if let Some((hit, edge)) = self.hit_test_block(px, py) {
                self.hovered_block_id = Some(hit.id);
                if let Some(ed) = edge {
                    self.hovered_edge = Some((hit.id, ed));
                    ui.set_cursor(CursorIcon::ResizeVertical);
                } else if matches!(hit.kind, BlockKind::Actual | BlockKind::Planned) && !hit.running
                {
                    ui.set_cursor(CursorIcon::Grab);
                } else {
                    ui.set_cursor(CursorIcon::Pointer);
                }
            } else if plot.contains(px, py) {
                let col = self.x_to_col(px, plot, visible_dates.len().max(1));
                let raw_m = self.y_to_min(py, plot);
                let (snapped, _) = snap_minute(raw_m, step, &[], 0.0);
                self.hover_time = Some((col, snapped));
                ui.set_cursor(CursorIcon::Default);
            }
        }

        // 3. 右键菜单目标
        if resp.secondary_clicked()
            && let Some((px, py)) = local_ptr
        {
            if let Some((hit, _)) = self.hit_test_block(px, py) {
                self.selected_block_id = Some(hit.id);
                self.ctx_target = Some(TimelineContextTarget::Block(hit.id));
            } else if plot.contains(px, py) {
                let col = self.x_to_col(px, plot, visible_dates.len().max(1));
                let date = visible_dates.get(col).copied().unwrap_or(today);
                let (m, _) = snap_minute(self.y_to_min(py, plot), step, &[], 0.0);
                self.ctx_target = Some(TimelineContextTarget::Empty { date, min: m });
            } else {
                self.ctx_target = None;
            }
        }

        // 4. 双击：记录 -> 打开编辑；空白 -> 自动填补相邻空隙并弹出新建
        if resp.double_clicked()
            && let Some((px, py)) = local_ptr
        {
            self.drag = None;
            self.pointer_down = false;
            if let Some((hit, _)) = self.hit_test_block(px, py) {
                match hit.kind {
                    BlockKind::Actual => actions.push(TimelineCanvasAction::OpenEditDialog {
                        block_id: hit.id,
                    }),
                    BlockKind::Planned => {
                        if let Some(tid) = hit.task_id {
                            actions.push(TimelineCanvasAction::JumpToTask { task_id: tid });
                        }
                    }
                    BlockKind::Fixed => {}
                }
            } else if plot.contains(px, py) {
                let col = self.x_to_col(px, plot, visible_dates.len().max(1));
                let date = visible_dates.get(col).copied().unwrap_or(today);
                let click_min = self.y_to_min(py, plot).round() as i32;
                let now_opt = (date == today).then_some(now_min);
                let (s, e) = find_gap_around(blocks, date, click_min, now_opt);
                actions.push(TimelineCanvasAction::OpenCreateDialog {
                    date,
                    start_min: s,
                    end_min: e,
                    running: date == today,
                });
            }
            return actions;
        }

        // 5. 左键按下 / 拖拽 / 释放
        if resp.pressed() {
            if !self.pointer_down {
                self.pointer_down = true;
                if let Some((px, py)) = local_ptr {
                    if let Some((hit, edge)) = self.hit_test_block(px, py) {
                        self.selected_block_id = Some(hit.id);
                        if matches!(hit.kind, BlockKind::Actual | BlockKind::Planned) {
                            if let Some(ed) = edge {
                                self.drag = Some(TimelineDrag::Resize {
                                    block_id: hit.id,
                                    col: hit.col,
                                    date: hit.date,
                                    edge: ed,
                                    orig_start: hit.start_min,
                                    orig_end: hit.end_min,
                                    cur_start: hit.start_min,
                                    cur_end: hit.end_min,
                                    running: hit.running,
                                    snap_line: None,
                                    color: hit.color,
                                });
                            } else if !hit.running {
                                let dur = (hit.end_min - hit.start_min).max(MIN_BLOCK_MIN);
                                let grab_y = if hit.card_rect.contains(px, py)
                                    && !hit.rail_rect.contains(px, py)
                                {
                                    py - (hit.card_rect.y - hit.rail_rect.y)
                                } else {
                                    py
                                };
                                let grab_min = (self.y_to_min(grab_y, plot) - hit.start_min as f32)
                                    .clamp(0.0, dur as f32);
                                self.drag = Some(TimelineDrag::Move {
                                    block_id: hit.id,
                                    orig_date: hit.date,
                                    orig_start: hit.start_min,
                                    orig_end: hit.end_min,
                                    duration_min: dur,
                                    grab_offset_min: grab_min,
                                    start_ptr: (px, py),
                                    active: false,
                                    cur_col: hit.col,
                                    cur_date: hit.date,
                                    cur_start: hit.start_min,
                                    cur_end: hit.end_min,
                                    snap_line: None,
                                    color: hit.color,
                                    title: hit.title,
                                });
                            }
                        }
                    } else if plot.contains(px, py) {
                        self.selected_block_id = None;
                        let col = self.x_to_col(px, plot, visible_dates.len().max(1));
                        let date = visible_dates.get(col).copied().unwrap_or(today);
                        let targets =
                            Self::collect_magnet_targets(blocks, date, None, today, now_min);
                        let (anchor, snap_line) =
                            snap_minute(self.y_to_min(py, plot), step, &targets, mag_r);
                        self.drag = Some(TimelineDrag::Create {
                            col,
                            date,
                            anchor_min: anchor,
                            start_ptr: (px, py),
                            active: false,
                            cur_start: anchor,
                            cur_end: (anchor + step).min(1440),
                            snap_line,
                        });
                    }
                }
            } else if let Some((px, py)) = local_ptr
                && let Some(mut drag) = self.drag.take()
            {
                let raw_min = self.y_to_min(py, plot);
                match &mut drag {
                    TimelineDrag::Create {
                        date,
                        anchor_min,
                        start_ptr,
                        active,
                        cur_start,
                        cur_end,
                        snap_line,
                        ..
                    } => {
                        if !*active
                            && ((px - start_ptr.0).abs() > 4.0 || (py - start_ptr.1).abs() > 4.0)
                        {
                            *active = true;
                        }
                        if *active {
                            let targets =
                                Self::collect_magnet_targets(blocks, *date, None, today, now_min);
                            let (snapped, sl) = snap_minute(raw_min, step, &targets, mag_r);
                            if snapped >= *anchor_min {
                                *cur_start = *anchor_min;
                                *cur_end = snapped.max((*anchor_min + MIN_BLOCK_MIN).min(1440));
                            } else {
                                *cur_start = snapped.min((*anchor_min - MIN_BLOCK_MIN).max(0));
                                *cur_end = *anchor_min;
                            }
                            *snap_line = sl;
                        }
                    }
                    TimelineDrag::Resize {
                        block_id,
                        date,
                        edge,
                        orig_start,
                        orig_end,
                        cur_start,
                        cur_end,
                        running,
                        snap_line,
                        ..
                    } => {
                        let targets = Self::collect_magnet_targets(
                            blocks,
                            *date,
                            Some(*block_id),
                            today,
                            now_min,
                        );
                        let (snapped, sl) = snap_minute(raw_min, step, &targets, mag_r);
                        match edge {
                            ResizeEdge::Start => {
                                let max_start = if *running {
                                    (*orig_end - 1).max(0)
                                } else {
                                    (*orig_end - MIN_BLOCK_MIN).max(0)
                                };
                                *cur_start = snapped.clamp(0, max_start);
                                *cur_end = *orig_end;
                            }
                            ResizeEdge::End if !*running => {
                                let min_end = (*orig_start + MIN_BLOCK_MIN).min(1440);
                                *cur_start = *orig_start;
                                *cur_end = snapped.clamp(min_end, 1440);
                            }
                            ResizeEdge::End => {}
                        }
                        *snap_line = sl;
                    }
                    TimelineDrag::Move {
                        block_id,
                        duration_min,
                        grab_offset_min,
                        start_ptr,
                        active,
                        cur_col,
                        cur_date,
                        cur_start,
                        cur_end,
                        snap_line,
                        ..
                    } => {
                        if !*active
                            && ((px - start_ptr.0).abs() > 4.0 || (py - start_ptr.1).abs() > 4.0)
                        {
                            *active = true;
                        }
                        if *active {
                            let col = self.x_to_col(px, plot, visible_dates.len().max(1));
                            let date = visible_dates.get(col).copied().unwrap_or(*cur_date);
                            let targets = Self::collect_magnet_targets(
                                blocks,
                                date,
                                Some(*block_id),
                                today,
                                now_min,
                            );
                            let raw_start = (raw_min - *grab_offset_min)
                                .clamp(0.0, (1440 - *duration_min).max(0) as f32);
                            let (s_snap, s_line) = snap_minute(raw_start, step, &targets, mag_r);
                            let (e_snap, e_line) = snap_minute(
                                raw_start + *duration_min as f32,
                                step,
                                &targets,
                                mag_r,
                            );
                            let (final_s, final_line) = if s_line.is_some() {
                                (s_snap.clamp(0, (1440 - *duration_min).max(0)), s_line)
                            } else if e_line.is_some() {
                                (
                                    (e_snap - *duration_min).clamp(0, (1440 - *duration_min).max(0)),
                                    e_line,
                                )
                            } else {
                                (s_snap.clamp(0, (1440 - *duration_min).max(0)), None)
                            };
                            *cur_col = col;
                            *cur_date = date;
                            *cur_start = final_s;
                            *cur_end = (final_s + *duration_min).min(1440);
                            *snap_line = final_line;
                        }
                    }
                }
                self.drag = Some(drag);
                self.rebuild_layout(w, h, blocks, visible_dates, today, now_min);
            }
        } else if self.pointer_down {
            self.pointer_down = false;
            if let Some(drag) = self.drag.take() {
                match drag {
                    TimelineDrag::Create {
                        date,
                        active,
                        cur_start,
                        cur_end,
                        ..
                    } => {
                        if active && cur_end - cur_start >= MIN_BLOCK_MIN {
                            actions.push(TimelineCanvasAction::OpenCreateDialog {
                                date,
                                start_min: cur_start,
                                end_min: cur_end,
                                running: date == today,
                            });
                        }
                    }
                    TimelineDrag::Resize {
                        block_id,
                        date,
                        orig_start,
                        orig_end,
                        cur_start,
                        cur_end,
                        ..
                    } => {
                        if cur_start != orig_start || cur_end != orig_end {
                            actions.push(TimelineCanvasAction::CommitUpdateTime {
                                block_id,
                                date,
                                start_min: cur_start,
                                end_min: cur_end,
                            });
                        }
                    }
                    TimelineDrag::Move {
                        block_id,
                        active,
                        orig_date,
                        orig_start,
                        orig_end,
                        cur_date,
                        cur_start,
                        cur_end,
                        ..
                    } => {
                        if active
                            && (cur_date != orig_date
                                || cur_start != orig_start
                                || cur_end != orig_end)
                        {
                            actions.push(TimelineCanvasAction::CommitUpdateTime {
                                block_id,
                                date: cur_date,
                                start_min: cur_start,
                                end_min: cur_end,
                            });
                        }
                    }
                }
                self.rebuild_layout(w, h, blocks, visible_dates, today, now_min);
            }
        }

        // 6. 画布键盘操作
        if allow_keyboard
            && let Some(sel_id) = self.selected_block_id
            && let Some(blk) = blocks
                .iter()
                .find(|b| b.id == sel_id && b.kind == BlockKind::Actual)
        {
            if ui.key_pressed(Key::Enter) {
                actions.push(TimelineCanvasAction::OpenEditDialog { block_id: blk.id });
            } else if ui.key_pressed(Key::Delete) || ui.key_pressed(Key::Backspace) {
                actions.push(TimelineCanvasAction::DeleteBlock { block_id: blk.id });
            }
        }

        actions
    }

    pub fn paint(&self, frame: &mut Frame<'_>, rect: Rect, theme: &Theme, dark: bool) {
        let snap = &self.render_snap;
        let ox = rect.x;
        let oy = rect.y;
        let w = rect.w;
        let h = rect.h;
        if w < 24.0 || h < 24.0 {
            return;
        }
        let plot = self.plot_rect(w, h, snap.is_week);
        let plot_abs = Rect::new(ox + plot.x, oy + plot.y, plot.w, plot.h);

        frame.rect(rect, theme.surface);

        // 若当帧容器尺寸变化（如底卡切换/窗体缩放），立即按精确 rect 重算卡片位置，杜绝刻度与卡片错拍
        let size_mismatch = (w - snap.w).abs() > 0.5 || (h - snap.h).abs() > 0.5;
        let fresh_hits = (size_mismatch && !snap.visible_dates.is_empty()).then(|| {
            self.compute_layout_hits(
                w.max(120.0),
                h.max(120.0),
                &snap.source_blocks,
                &snap.visible_dates,
            )
        });
        let hits = fresh_hits.as_deref().unwrap_or(&snap.blocks);

        if !snap.is_week {
            self.paint_day_view(frame, rect, plot, plot_abs, hits, theme, dark);
        } else {
            self.paint_week_view(frame, rect, plot, plot_abs, hits, theme, dark);
        }

        // 左侧悬停时刻胶囊（坐标轴 gutter 上，不遮挡内容）
        if self.drag.is_none()
            && let Some((_, m)) = self.hover_time
        {
            let hy = oy + self.min_to_y(m as f32, plot);
            let pr = Rect::new(ox + 6.0, hy - 8.5, LEFT_GUTTER - 12.0, 17.0);
            frame.rounded(pr, 4.0, theme.accent);
            let lf = Font::mono(10.0).bold();
            let lm = frame.metrics(lf);
            let lbl = format_hhmm(m);
            let lw = frame.measure_line(lf, &lbl, TextDirection::Ltr);
            frame.text_line(
                lf,
                (
                    pr.x + (pr.w - lw) * 0.5,
                    pr.y + (17.0 - lm.ascent - lm.descent) * 0.5 + lm.ascent,
                ),
                &lbl,
                TextDirection::Ltr,
                Color::hex(0xFFFFFF),
                rect,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_day_view(
        &self,
        frame: &mut Frame<'_>,
        rect: Rect,
        plot: Rect,
        plot_abs: Rect,
        hits: &[RenderedBlockHit],
        theme: &Theme,
        dark: bool,
    ) {
        let snap = &self.render_snap;
        let ox = rect.x;
        let oy = rect.y;
        let (rail_w, neck_w) = day_rail_metrics(rect.w);
        let rail_x = ox + plot.x;
        let rail_right = rail_x + rail_w;
        let card_x = rail_right + neck_w;
        let rail_capsule = Rect::new(rail_x, oy + plot.y, rail_w, plot.h);

        // 1. 竖直时间轨道底槽（融合 kejian 明暗主题）
        frame.rounded(
            rail_capsule,
            7.0,
            theme.muted.alpha(if dark { 0.55 } else { 0.85 }),
        );

        // 2. 自适应刻度线与左侧时间标签
        let (minor_step, label_step) = if self.view_span_min <= 240.0 {
            (15, 30)
        } else if self.view_span_min <= 600.0 {
            (30, 60)
        } else if self.view_span_min <= 1140.0 {
            (60, 60)
        } else {
            (60, 120)
        };
        let view_end = self.view_start_min + self.view_span_min;
        let mut tick = ((self.view_start_min / minor_step as f32).floor() as i32 * minor_step).max(0);
        let mono_font = Font::mono(10.5);
        let mono_m = frame.metrics(mono_font);
        while tick <= 1440 && (tick as f32) <= view_end + 1.0 {
            let y = oy + self.min_to_y(tick as f32, plot);
            if y >= oy + plot.y && y <= oy + plot.y + plot.h {
                let is_major = tick % 60 == 0;
                // 轨道内部刻度
                frame.rect(
                    Rect::new(rail_x + 1.0, y, rail_w - 2.0, 1.0),
                    theme.border.alpha(if is_major {
                        if dark { 0.75 } else { 0.9 }
                    } else {
                        if dark { 0.3 } else { 0.4 }
                    }),
                );
                // 画布背景极淡辅助横线
                if is_major {
                    frame.rect(
                        Rect::new(rail_right, y, (plot.w - rail_w).max(0.0), 1.0),
                        theme.border.alpha(if dark { 0.2 } else { 0.28 }),
                    );
                }
                if tick % label_step == 0 && y >= oy + plot.y + 4.0 && y <= oy + plot.y + plot.h - 4.0
                {
                    let lbl = format_hhmm(tick);
                    let lw = frame.measure_line(mono_font, &lbl, TextDirection::Ltr);
                    frame.text_line(
                        mono_font,
                        (ox + LEFT_GUTTER - lw - 8.0, y + mono_m.ascent * 0.35),
                        &lbl,
                        TextDirection::Ltr,
                        theme.muted_foreground,
                        rect,
                    );
                }
            }
            tick += minor_step;
        }

        // 轨道边框描边
        frame.stroke_rounded(
            rail_capsule,
            7.0,
            StrokeStyle::new(1.5),
            theme.border.alpha(if dark { 0.9 } else { 1.0 }),
            rect,
        );

        // 3. 绘制记录：轨道色条 + 斜角连接颈 + 圆角卡片
        frame.within(plot_abs, |frame| {
            for hb in hits {
                let rr = Rect::new(
                    ox + hb.rail_rect.x,
                    oy + hb.rail_rect.y,
                    hb.rail_rect.w,
                    hb.rail_rect.h,
                );
                let cr = Rect::new(
                    ox + hb.card_rect.x,
                    oy + hb.card_rect.y,
                    hb.card_rect.w,
                    hb.card_rect.h,
                );
                let base = Color::hex(hb.color);
                let amul = if hb.dimmed { 0.24 } else { 1.0 };
                let is_sel = self.selected_block_id == Some(hb.id);
                let is_hov = self.hovered_block_id == Some(hb.id);

                // (a) 轨道内色条（多自定义 #tag 时分层叠色）
                let rail_alpha = match hb.kind {
                    BlockKind::Actual => (if is_hov { 0.98 } else { 0.9 }) * amul,
                    BlockKind::Planned => 0.36 * amul,
                    BlockKind::Fixed => 0.52 * amul,
                };
                if hb.kind == BlockKind::Actual && hb.stripe_colors.len() >= 2 {
                    let n = hb.stripe_colors.len();
                    let seg_h = rr.h / n as f32;
                    frame.rounded(rr, 3.5, Color::hex(hb.stripe_colors[0]).alpha(rail_alpha));
                    frame.within(rr, |frame| {
                        for (idx, &sc) in hb.stripe_colors.iter().enumerate() {
                            let sy = rr.y + idx as f32 * seg_h;
                            let sh = if idx + 1 == n {
                                (rr.y + rr.h - sy).max(1.0)
                            } else {
                                seg_h
                            };
                            frame.rect(
                                Rect::new(rr.x, sy, rr.w, sh),
                                Color::hex(sc).alpha(rail_alpha),
                            );
                        }
                    });
                } else {
                    frame.rounded(rr, 3.5, base.alpha(rail_alpha));
                }

                // (b) 卡片背景与描边色调
                let card_bg = match hb.kind {
                    BlockKind::Actual => {
                        if is_sel {
                            base.alpha((if dark { 0.22 } else { 0.1 }) * amul)
                        } else if is_hov {
                            theme.muted.alpha(if dark { 0.85 } else { 0.65 })
                        } else {
                            theme.surface.alpha(if hb.dimmed { 0.45 } else { 1.0 })
                        }
                    }
                    BlockKind::Planned => base.alpha((if dark { 0.14 } else { 0.08 }) * amul),
                    BlockKind::Fixed => base.alpha((if dark { 0.18 } else { 0.11 }) * amul),
                };
                let card_border = if is_sel {
                    if hb.kind == BlockKind::Actual {
                        base
                    } else {
                        theme.accent
                    }
                } else if is_hov {
                    base.alpha(0.75 * amul)
                } else {
                    theme.border.alpha(if dark { 0.85 } else { 0.95 } * amul)
                };
                let stroke_w = if is_sel { 1.75 } else { 1.0 };

                // (c) 斜角连接颈多边形（仅最左列绘制，避免右列连接颈横穿左列卡片）
                if hb.card_col == 0 {
                    let neck_pts = [
                        (rail_right - 0.5, rr.y + 1.0),
                        (card_x + 1.5, cr.y + 3.0),
                        (card_x + 1.5, cr.y + cr.h - 3.0),
                        (rail_right - 0.5, rr.y + rr.h - 1.0),
                    ];
                    let neck_fill = if is_sel {
                        base.alpha((if dark { 0.18 } else { 0.09 }) * amul)
                    } else {
                        theme.muted.alpha((if dark { 0.42 } else { 0.5 }) * amul)
                    };
                    frame.polygon(&neck_pts, neck_fill, plot_abs);
                    frame.stroke(
                        &[
                            Stroke::Line(rail_right, rr.y + 1.0, card_x + 1.0, cr.y + 3.0),
                            Stroke::Line(
                                rail_right,
                                rr.y + rr.h - 1.0,
                                card_x + 1.0,
                                cr.y + cr.h - 3.0,
                            ),
                        ],
                        stroke_w,
                        card_border.alpha(0.75),
                        plot_abs,
                    );
                }

                // (d) 圆角记录卡片主体
                frame.rounded(cr, 7.0, card_bg);
                frame.stroke_rounded(cr, 7.0, StrokeStyle::new(stroke_w), card_border, plot_abs);
                // 左侧彩色指示条（多自定义 #tag 时分层叠色）
                let bar_rect = Rect::new(cr.x + 2.0, cr.y + 3.0, 4.0, (cr.h - 6.0).max(12.0));
                let bar_alpha = match hb.kind {
                    BlockKind::Actual => amul,
                    BlockKind::Planned => 0.78 * amul,
                    BlockKind::Fixed => 0.85 * amul,
                };
                if hb.kind == BlockKind::Actual && hb.stripe_colors.len() >= 2 {
                    let n = hb.stripe_colors.len();
                    let seg_h = bar_rect.h / n as f32;
                    frame.rounded(
                        bar_rect,
                        2.0,
                        Color::hex(hb.stripe_colors[0]).alpha(bar_alpha),
                    );
                    frame.within(bar_rect, |frame| {
                        for (idx, &sc) in hb.stripe_colors.iter().enumerate() {
                            let sy = bar_rect.y + idx as f32 * seg_h;
                            let sh = if idx + 1 == n {
                                (bar_rect.y + bar_rect.h - sy).max(1.0)
                            } else {
                                seg_h
                            };
                            frame.rect(
                                Rect::new(bar_rect.x, sy, bar_rect.w, sh),
                                Color::hex(sc).alpha(bar_alpha),
                            );
                        }
                    });
                } else {
                    frame.rounded(bar_rect, 2.0, base.alpha(bar_alpha));
                }

                // 悬停或选中时显示上下拖拽边缘提示
                if matches!(hb.kind, BlockKind::Actual | BlockKind::Planned)
                    && (is_hov || is_sel)
                    && cr.h >= 28.0
                {
                    let bar_w = 34.0f32.min((cr.w - 16.0).max(14.0));
                    let bx = cr.x + (cr.w - bar_w) * 0.5;
                    let top_hot = self.hovered_edge == Some((hb.id, ResizeEdge::Start));
                    frame.rounded(
                        Rect::new(bx, cr.y + 2.0, bar_w, 3.0),
                        1.5,
                        base.alpha(if top_hot { 0.95 } else { 0.4 }),
                    );
                    if !hb.running {
                        let bot_hot = self.hovered_edge == Some((hb.id, ResizeEdge::End));
                        frame.rounded(
                            Rect::new(bx, cr.y + cr.h - 5.0, bar_w, 3.0),
                            1.5,
                            base.alpha(if bot_hot { 0.95 } else { 0.4 }),
                        );
                    }
                }

                // (e) 卡片内容：窄分栏自动切换紧凑双行（标题 + 时长/区间），宽栏沿用单行布局
                let dur_min = (hb.end_min - hb.start_min).max(0);
                let dur_lbl = if hb.running {
                    "计时中".to_string()
                } else {
                    format_duration_hm(dur_min)
                };
                let dur_col = if hb.running {
                    theme.danger.alpha(amul)
                } else {
                    theme.muted_foreground.alpha(amul)
                };
                let desc_text = if hb.kind == BlockKind::Planned {
                    format!("{}{}", if hb.pinned { "[锁] " } else { "" }, hb.title)
                } else {
                    hb.title.clone()
                };
                let default_tag_color = if dark {
                    Color::hex(0xFBBF24)
                } else {
                    Color::hex(0xB45309)
                }
                .alpha(amul);

                frame.within(cr, |frame| {
                    if cr.w < 210.0 && cr.h >= 34.0 {
                        let pad_x = cr.x + 10.0;
                        let right_lim = cr.x + cr.w - 6.0;
                        let tf = Font::ui(11.0);
                        let tm = frame.metrics(tf);
                        let top_y = cr.y + 6.0 + tm.ascent;
                        let title_clip = Rect::new(pad_x, cr.y, (right_lim - pad_x).max(0.0), 22.0);
                        let mut cur_x = pad_x;
                        for (seg, is_tag) in split_text_and_tags(&desc_text) {
                            if cur_x >= right_lim {
                                break;
                            }
                            let col = if is_tag {
                                self.color_prefs
                                    .tag_color(seg)
                                    .map(|rgb| crate::theme::legible_tag_color(rgb, dark).alpha(amul))
                                    .unwrap_or(default_tag_color)
                            } else {
                                theme.foreground.alpha(amul)
                            };
                            let seg_font = if is_tag { tf.bold() } else { tf };
                            frame.text_line(
                                seg_font,
                                (cur_x, top_y),
                                seg,
                                TextDirection::Ltr,
                                col,
                                title_clip,
                            );
                            cur_x += frame.measure_line(seg_font, seg, TextDirection::Ltr);
                        }
                        let meta_font = Font::mono(9.5).bold();
                        let mm = frame.metrics(meta_font);
                        let meta_text = if cr.w >= 145.0 {
                            if hb.running {
                                format!("{dur_lbl} · {}–现在", format_hhmm(hb.start_min))
                            } else if hb.kind == BlockKind::Planned {
                                format!(
                                    "{}–{} 计",
                                    format_hhmm(hb.start_min),
                                    format_hhmm(hb.end_min)
                                )
                            } else {
                                format!(
                                    "{dur_lbl} · {}–{}",
                                    format_hhmm(hb.start_min),
                                    format_hhmm(hb.end_min)
                                )
                            }
                        } else {
                            dur_lbl.clone()
                        };
                        frame.text_line(
                            meta_font,
                            (pad_x, cr.y + cr.h - 6.0 - mm.descent),
                            &meta_text,
                            TextDirection::Ltr,
                            dur_col,
                            cr,
                        );
                    } else {
                        let cy_mid = cr.y + cr.h * 0.5;
                        let dur_font = Font::mono(11.0).bold();
                        let dm = frame.metrics(dur_font);
                        let dur_x = cr.x + 14.0;
                        frame.text_line(
                            dur_font,
                            (dur_x, cy_mid - (dm.ascent + dm.descent) * 0.5 + dm.ascent),
                            &dur_lbl,
                            TextDirection::Ltr,
                            dur_col,
                            cr,
                        );

                        // 右侧时间区间（宽度足够时展示）
                        let mut text_right_limit = cr.x + cr.w - 12.0;
                        if cr.w > 340.0 {
                            let span_lbl = if hb.kind == BlockKind::Planned {
                                format!(
                                    "{}–{} 计划",
                                    format_hhmm(hb.start_min),
                                    format_hhmm(hb.end_min)
                                )
                            } else if hb.running {
                                format!("{}–现在", format_hhmm(hb.start_min))
                            } else {
                                format!(
                                    "{}–{}",
                                    format_hhmm(hb.start_min),
                                    format_hhmm(hb.end_min)
                                )
                            };
                            let sf = Font::mono(10.0);
                            let sm = frame.metrics(sf);
                            let sw = frame.measure_line(sf, &span_lbl, TextDirection::Ltr);
                            let sx = cr.x + cr.w - sw - 12.0;
                            frame.text_line(
                                sf,
                                (sx, cy_mid - (sm.ascent + sm.descent) * 0.5 + sm.ascent),
                                &span_lbl,
                                TextDirection::Ltr,
                                theme.muted_foreground.alpha(0.85 * amul),
                                cr,
                            );
                            text_right_limit = sx - 10.0;
                        }

                        // 描述与内联 #tag 彩色分段绘制
                        let desc_x = cr.x + 74.0;
                        let desc_clip = Rect::new(
                            desc_x,
                            cr.y,
                            (text_right_limit - desc_x).max(0.0),
                            cr.h,
                        );
                        let tf = Font::ui(12.0);
                        let tm = frame.metrics(tf);
                        let ty = cy_mid - (tm.ascent + tm.descent) * 0.5 + tm.ascent;
                        let mut cur_x = desc_x;
                        for (seg, is_tag) in split_text_and_tags(&desc_text) {
                            if cur_x >= text_right_limit {
                                break;
                            }
                            let col = if is_tag {
                                self.color_prefs
                                    .tag_color(seg)
                                    .map(|rgb| crate::theme::legible_tag_color(rgb, dark).alpha(amul))
                                    .unwrap_or(default_tag_color)
                            } else {
                                theme.foreground.alpha(amul)
                            };
                            let seg_font = if is_tag { tf.bold() } else { tf };
                            frame.text_line(
                                seg_font,
                                (cur_x, ty),
                                seg,
                                TextDirection::Ltr,
                                col,
                                desc_clip,
                            );
                            cur_x += frame.measure_line(seg_font, seg, TextDirection::Ltr);
                        }
                    }
                });
            }

            // 4. 悬停参考线（横贯轨道与卡片区）
            if self.drag.is_none()
                && let Some((_, m)) = self.hover_time
            {
                let hy = oy + self.min_to_y(m as f32, plot);
                frame.rect(
                    Rect::new(rail_x, hy, (plot.w).max(0.0), 1.0),
                    theme.accent.alpha(0.32),
                );
            }

            // 5. 虚线 Now 指示器（横贯竖直轨道）
            if snap.today.is_some() {
                let ny = oy + self.min_to_y(snap.now_min as f32, plot);
                if ny >= oy + plot.y - 2.0 && ny <= oy + plot.y + plot.h + 2.0 {
                    let mut dx = rail_x + 2.0;
                    while dx < rail_right - 2.0 {
                        let seg_w = (rail_right - 2.0 - dx).min(4.0);
                        frame.rect(Rect::new(dx, ny - 1.0, seg_w, 2.0), theme.danger);
                        dx += 7.0;
                    }
                }
            }

            // 6. 拖拽建立/调时/移动的实时幽灵预览（轨道色条 + 斜角颈 + 浮动标签卡片）
            if let Some(ref ghost) = snap.drag_ghost {
                let gy0 = oy + self.min_to_y(ghost.start_min as f32, plot);
                let gy1 = oy + self.min_to_y(ghost.end_min as f32, plot);
                let gh = (gy1 - gy0).max(12.0);
                let gc = Color::hex(ghost.color);

                let g_rail = Rect::new(rail_x + 3.0, gy0, (rail_w - 6.0).max(8.0), gh);
                frame.rounded(g_rail, 3.5, gc.alpha(if ghost.is_create { 0.45 } else { 0.55 }));
                frame.stroke_rounded(g_rail, 3.5, StrokeStyle::new(1.5), gc, plot_abs);

                let g_card_h = gh.max(30.0);
                let g_card_y = ((gy0 + gy1) * 0.5 - g_card_h * 0.5)
                    .clamp(oy + plot.y, (oy + plot.y + plot.h - g_card_h).max(oy + plot.y));
                let g_card = Rect::new(card_x, g_card_y, (rect.x + rect.w - card_x - RIGHT_PAD).max(120.0), g_card_h);
                let g_pts = [
                    (rail_right, gy0 + 1.0),
                    (card_x, g_card.y + 3.0),
                    (card_x, g_card.y + g_card.h - 3.0),
                    (rail_right, gy0 + gh - 1.0),
                ];
                frame.polygon(&g_pts, gc.alpha(0.18), plot_abs);
                frame.rounded(g_card, 7.0, gc.alpha(if dark { 0.25 } else { 0.14 }));
                frame.stroke_rounded(g_card, 7.0, StrokeStyle::new(2.0), gc, plot_abs);

                let lf = Font::mono(11.0).bold();
                let lm = frame.metrics(lf);
                frame.text_line(
                    lf,
                    (
                        g_card.x + 12.0,
                        g_card.y + (g_card.h - lm.ascent - lm.descent) * 0.5 + lm.ascent,
                    ),
                    &ghost.label,
                    TextDirection::Ltr,
                    if dark { Color::hex(0xFFFFFF) } else { gc },
                    g_card,
                );

                if let Some(sl) = ghost.snap_line {
                    let sy = oy + self.min_to_y(sl as f32, plot);
                    frame.rect(Rect::new(rail_x - 2.0, sy - 0.75, rail_w + neck_w + 40.0, 1.5), theme.warning);
                }
            }

            // 7. 外部任务拖入悬停预览幽灵块
            if let Some((_, sm, em, ref title)) = self.drop_preview {
                let gy0 = oy + self.min_to_y(sm as f32, plot);
                let gy1 = oy + self.min_to_y(em as f32, plot);
                let gh = (gy1 - gy0).max(24.0);
                let gc = theme.accent;
                let g_card = Rect::new(
                    card_x,
                    gy0,
                    (rect.x + rect.w - card_x - RIGHT_PAD).max(80.0),
                    gh,
                );
                frame.rounded(g_card, 7.0, gc.alpha(if dark { 0.26 } else { 0.14 }));
                frame.stroke_rounded(g_card, 7.0, StrokeStyle::new(1.8), gc, plot_abs);
                let label = format!("{}–{} {}", format_hhmm(sm), format_hhmm(em), title);
                let lf = Font::ui(11.0).bold();
                let lm = frame.metrics(lf);
                frame.text_line(
                    lf,
                    (g_card.x + 10.0, g_card.y + (g_card.h - lm.ascent - lm.descent) * 0.5 + lm.ascent),
                    &label,
                    TextDirection::Ltr,
                    if dark { Color::hex(0xFFFFFF) } else { gc },
                    g_card,
                );
            }
        });

        // 在左侧坐标轴 gutter 绘制 Now 时刻红标与圆点（不裁剪、不遮挡右侧卡片）
        if snap.today.is_some() {
            let ny = oy + self.min_to_y(snap.now_min as f32, plot);
            if ny >= oy + plot.y - 2.0 && ny <= oy + plot.y + plot.h + 2.0 {
                frame.rounded(
                    Rect::new(rail_x - 3.5, ny - 3.5, 7.0, 7.0),
                    3.5,
                    theme.danger,
                );
                let lbl = format_hhmm(snap.now_min);
                let nf = Font::mono(10.0).bold();
                let nm = frame.metrics(nf);
                let nw = frame.measure_line(nf, &lbl, TextDirection::Ltr);
                let pr = Rect::new(ox + 4.0, ny - 8.5, LEFT_GUTTER - 10.0, 17.0);
                frame.rounded(pr, 4.0, theme.danger);
                frame.text_line(
                    nf,
                    (
                        pr.x + (pr.w - nw) * 0.5,
                        pr.y + (17.0 - nm.ascent - nm.descent) * 0.5 + nm.ascent,
                    ),
                    &lbl,
                    TextDirection::Ltr,
                    Color::hex(0xFFFFFF),
                    rect,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_week_view(
        &self,
        frame: &mut Frame<'_>,
        rect: Rect,
        plot: Rect,
        plot_abs: Rect,
        hits: &[RenderedBlockHit],
        theme: &Theme,
        dark: bool,
    ) {
        let snap = &self.render_snap;
        let ox = rect.x;
        let oy = rect.y;
        let w = rect.w;
        let h = rect.h;
        let cols = snap.visible_dates.len().max(1);
        let col_w = plot.w / cols as f32;

        for (i, d) in snap.visible_dates.iter().enumerate() {
            let cx = ox + plot.x + i as f32 * col_w;
            let is_today = snap.today == Some(*d);
            let is_weekend = matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun);
            if is_today {
                frame.rect(
                    Rect::new(cx, oy + plot.y, col_w, plot.h),
                    theme.accent.alpha(if dark { 0.06 } else { 0.035 }),
                );
            } else if is_weekend {
                frame.rect(
                    Rect::new(cx, oy + plot.y, col_w, plot.h),
                    theme.muted.alpha(if dark { 0.35 } else { 0.55 }),
                );
            }
            if is_today {
                frame.rounded(
                    Rect::new(cx + 4.0, oy + 5.0, (col_w - 8.0).max(20.0), plot.y - 10.0),
                    6.0,
                    theme.accent.alpha(if dark { 0.24 } else { 0.14 }),
                );
            }
            let lbl = format!("周{} {}", weekday_zh(d.weekday()), d.format("%m/%d"));
            let font = Font::ui(11.0).bold();
            let m = frame.metrics(font);
            let base = oy + (plot.y - m.ascent - m.descent) * 0.5 + m.ascent;
            let lw = frame.measure_line(font, &lbl, TextDirection::Ltr);
            frame.text_line(
                font,
                (cx + (col_w - lw) * 0.5, base),
                &lbl,
                TextDirection::Ltr,
                if is_today {
                    theme.accent
                } else {
                    theme.muted_foreground
                },
                rect,
            );
            frame.rect(
                Rect::new(cx, oy, 1.0, h),
                theme.border.alpha(if dark { 0.55 } else { 0.7 }),
            );
        }
        frame.rect(Rect::new(ox, oy + plot.y, w, 1.0), theme.border);

        let (minor_step, label_step) = if self.view_span_min <= 240.0 {
            (15, 30)
        } else if self.view_span_min <= 600.0 {
            (30, 60)
        } else if self.view_span_min <= 1140.0 {
            (60, 60)
        } else {
            (60, 120)
        };
        let view_end = self.view_start_min + self.view_span_min;
        let mut tick = ((self.view_start_min / minor_step as f32).floor() as i32 * minor_step).max(0);
        let mono_font = Font::mono(10.5);
        let mono_m = frame.metrics(mono_font);
        while tick <= 1440 && (tick as f32) <= view_end + 1.0 {
            let y = oy + self.min_to_y(tick as f32, plot);
            if y >= oy + plot.y - 1.0 && y <= oy + plot.y + plot.h + 1.0 {
                let is_major = tick % 60 == 0;
                frame.rect(
                    Rect::new(ox + plot.x, y, plot.w, 1.0),
                    theme.border.alpha(if is_major {
                        if dark { 0.6 } else { 0.75 }
                    } else {
                        if dark { 0.25 } else { 0.35 }
                    }),
                );
                if tick % label_step == 0 && y >= oy + plot.y + 3.0 && y <= oy + plot.y + plot.h - 2.0
                {
                    let lbl = format_hhmm(tick);
                    let lw = frame.measure_line(mono_font, &lbl, TextDirection::Ltr);
                    frame.text_line(
                        mono_font,
                        (ox + LEFT_GUTTER - lw - 8.0, y + mono_m.ascent * 0.35),
                        &lbl,
                        TextDirection::Ltr,
                        theme.muted_foreground,
                        rect,
                    );
                }
            }
            tick += minor_step;
        }

        frame.within(plot_abs, |frame| {
            for hb in hits {
                let br = Rect::new(
                    ox + hb.card_rect.x,
                    oy + hb.card_rect.y,
                    hb.card_rect.w,
                    hb.card_rect.h,
                );
                let base_color = Color::hex(hb.color);
                let alpha_mul = if hb.dimmed { 0.22 } else { 1.0 };
                let is_sel = self.selected_block_id == Some(hb.id);
                let is_hov = self.hovered_block_id == Some(hb.id);

                match hb.kind {
                    BlockKind::Actual => {
                        let fg = crate::theme::contrast_text_on(hb.color);
                        frame.rounded(
                            br,
                            6.0,
                            base_color.alpha((if is_hov { 0.96 } else { 0.9 }) * alpha_mul),
                        );
                        if hb.running {
                            frame.rounded(
                                Rect::new(br.x + 2.0, br.y + 2.0, 4.0, (br.h - 4.0).max(10.0)),
                                2.0,
                                fg.alpha(0.9 * alpha_mul),
                            );
                        }
                        if is_sel {
                            frame.stroke_rounded(
                                br,
                                6.0,
                                StrokeStyle::new(2.0),
                                if dark { Color::hex(0xFFFFFF) } else { theme.foreground },
                                plot_abs,
                            );
                        }
                        let t_font = Font::ui(11.0).bold();
                        let tm = frame.metrics(t_font);
                        frame.within(br, |frame| {
                            frame.text_line(
                                t_font,
                                (br.x + 8.0, br.y + 4.0 + tm.ascent),
                                &hb.title,
                                TextDirection::Ltr,
                                fg.alpha(alpha_mul),
                                br,
                            );
                            if br.h >= 34.0 {
                                let s_font = Font::mono(9.5);
                                let sm = frame.metrics(s_font);
                                let meta = format!(
                                    "{}–{} · {}",
                                    format_hhmm(hb.start_min),
                                    format_hhmm(hb.end_min),
                                    format_duration_short((hb.end_min - hb.start_min).max(0))
                                );
                                frame.text_line(
                                    s_font,
                                    (br.x + 8.0, br.y + 19.0 + sm.ascent),
                                    &meta,
                                    TextDirection::Ltr,
                                    fg.alpha(0.86 * alpha_mul),
                                    br,
                                );
                            }
                        });
                    }
                    BlockKind::Planned => {
                        frame.rounded(
                            br,
                            6.0,
                            base_color.alpha((if dark { 0.22 } else { 0.14 }) * alpha_mul),
                        );
                        frame.rounded(
                            Rect::new(br.x, br.y, 3.5, br.h),
                            1.75,
                            base_color.alpha(0.9 * alpha_mul),
                        );
                        let t_font = Font::ui(10.5).bold();
                        let tm = frame.metrics(t_font);
                        frame.within(br, |frame| {
                            frame.text_line(
                                t_font,
                                (br.x + 8.0, br.y + 4.0 + tm.ascent),
                                &format!("[计划] {}", hb.title),
                                TextDirection::Ltr,
                                theme.foreground.alpha(alpha_mul),
                                br,
                            );
                        });
                    }
                    BlockKind::Fixed => {
                        frame.rounded(
                            br,
                            6.0,
                            base_color.alpha((if dark { 0.28 } else { 0.18 }) * alpha_mul),
                        );
                        frame.rounded(
                            Rect::new(br.x, br.y, 3.5, br.h),
                            1.75,
                            base_color.alpha(0.85 * alpha_mul),
                        );
                        let t_font = Font::ui(10.5).bold();
                        let tm = frame.metrics(t_font);
                        frame.within(br, |frame| {
                            frame.text_line(
                                t_font,
                                (br.x + 8.0, br.y + 4.0 + tm.ascent),
                                &hb.title,
                                TextDirection::Ltr,
                                theme.foreground.alpha(alpha_mul),
                                br,
                            );
                        });
                    }
                }
            }

            if self.drag.is_none()
                && let Some((col, m)) = self.hover_time
            {
                let hy = oy + self.min_to_y(m as f32, plot);
                let cx = ox + plot.x + col as f32 * col_w;
                frame.rect(Rect::new(cx, hy, col_w, 1.0), theme.accent.alpha(0.35));
            }

            if let Some(today) = snap.today
                && let Some(tcol) = snap.visible_dates.iter().position(|d| *d == today)
            {
                let ny = oy + self.min_to_y(snap.now_min as f32, plot);
                if ny >= oy + plot.y - 2.0 && ny <= oy + plot.y + plot.h + 2.0 {
                    let cx = ox + plot.x + tcol as f32 * col_w;
                    frame.rect(Rect::new(cx, ny - 0.5, col_w, 2.0), theme.danger);
                    frame.rounded(Rect::new(cx - 3.5, ny - 3.5, 7.0, 7.0), 3.5, theme.danger);
                }
            }

            if let Some(ref ghost) = snap.drag_ghost {
                let cx = ox + plot.x + ghost.col as f32 * col_w;
                let gy0 = oy + self.min_to_y(ghost.start_min as f32, plot);
                let gy1 = oy + self.min_to_y(ghost.end_min as f32, plot);
                let gr = Rect::new(cx + 3.0, gy0, (col_w - 6.0).max(20.0), (gy1 - gy0).max(16.0));
                let gc = Color::hex(ghost.color);
                frame.rounded(gr, 6.0, gc.alpha(if ghost.is_create { 0.28 } else { 0.42 }));
                frame.stroke_rounded(gr, 6.0, StrokeStyle::new(2.0), gc, plot_abs);
                if let Some(sl) = ghost.snap_line {
                    let sy = oy + self.min_to_y(sl as f32, plot);
                    frame.rect(Rect::new(cx, sy - 0.75, col_w, 1.5), theme.warning);
                }
            }

            if let Some((dcol, sm, em, ref title)) = self.drop_preview
                && dcol < snap.visible_dates.len()
            {
                let cx = ox + plot.x + dcol as f32 * col_w;
                let gy0 = oy + self.min_to_y(sm as f32, plot);
                let gy1 = oy + self.min_to_y(em as f32, plot);
                let gr = Rect::new(cx + 3.0, gy0, (col_w - 6.0).max(20.0), (gy1 - gy0).max(22.0));
                let gc = theme.accent;
                frame.rounded(gr, 6.0, gc.alpha(if dark { 0.28 } else { 0.16 }));
                frame.stroke_rounded(gr, 6.0, StrokeStyle::new(1.8), gc, plot_abs);
                let label = format!("{}–{} {}", format_hhmm(sm), format_hhmm(em), title);
                let lf = Font::ui(10.5).bold();
                let lm = frame.metrics(lf);
                frame.within(gr, |frame| {
                    frame.text_line(
                        lf,
                        (gr.x + 7.0, gr.y + 4.0 + lm.ascent),
                        &label,
                        TextDirection::Ltr,
                        if dark { Color::hex(0xFFFFFF) } else { gc },
                        gr,
                    );
                });
            }
        });
    }
}

/// 聚合可见日期范围内的 `#tag` 实际工时统计：`(tag, total_secs, count)` 按时长降序。
pub fn aggregate_tag_totals(
    blocks: &[TimelineBlock],
    visible_dates: &[NaiveDate],
) -> Vec<(String, i64, usize)> {
    let mut map: BTreeMap<String, (String, i64, usize)> = BTreeMap::new();
    for b in blocks {
        if b.kind != BlockKind::Actual || !visible_dates.contains(&b.date) {
            continue;
        }
        let secs = ((b.end_min - b.start_min).max(0) as i64) * 60;
        let tags = if b.tags.is_empty() {
            extract_inline_tags(&b.title)
        } else {
            b.tags.clone()
        };
        for tg in tags {
            let key = tg.to_lowercase();
            let entry = map.entry(key).or_insert_with(|| (tg.clone(), 0, 0));
            entry.1 += secs;
            entry.2 += 1;
        }
    }
    let mut out: Vec<(String, i64, usize)> = map.into_values().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    out
}

/// TimeTagger 总览聚合（支持自定义 `#tag` 与默认色规则）：
/// 返回 `(总秒数, Vec<(标签名, 秒数, 色值, 记录数)>)`，无标签归入 `"未分类"`。
pub fn aggregate_overview_items_with_prefs(
    blocks: &[TimelineBlock],
    visible_dates: &[NaiveDate],
    prefs: &TimelineColorPrefs,
) -> (i64, Vec<(String, i64, u32, usize)>) {
    let mut total_secs = 0i64;
    let mut map: BTreeMap<String, (String, i64, u32, usize)> = BTreeMap::new();
    let unassigned_col = if prefs.unassigned_color == 0x3B63D6 {
        0x94A3B8
    } else {
        prefs.unassigned_color
    };
    for b in blocks {
        if b.kind != BlockKind::Actual || !visible_dates.contains(&b.date) {
            continue;
        }
        let secs = ((b.end_min - b.start_min).max(0) as i64) * 60;
        total_secs += secs;
        let tags = if b.tags.is_empty() {
            extract_inline_tags(&b.title)
        } else {
            b.tags.clone()
        };
        if tags.is_empty() {
            let entry = map
                .entry("未分类".into())
                .or_insert_with(|| ("未分类".into(), 0, unassigned_col, 0));
            entry.1 += secs;
            entry.3 += 1;
        } else {
            for tg in tags {
                let key = TimelineColorPrefs::normalize_tag_key(&tg);
                let pref_col = prefs.tag_color(&tg);
                let entry = map
                    .entry(key)
                    .or_insert_with(|| (tg.clone(), 0, pref_col.unwrap_or(b.color), 0));
                if let Some(pc) = pref_col {
                    entry.2 = pc;
                }
                entry.1 += secs;
                entry.3 += 1;
            }
        }
    }
    let mut items: Vec<(String, i64, u32, usize)> = map.into_values().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    (total_secs, items)
}

/// TimeTagger 总览聚合（默认配色兼容入口）。
pub fn aggregate_overview_items(
    blocks: &[TimelineBlock],
    visible_dates: &[NaiveDate],
) -> (i64, Vec<(String, i64, u32, usize)>) {
    aggregate_overview_items_with_prefs(blocks, visible_dates, &TimelineColorPrefs::default())
}

/// 返回 `anchor` 所在周的周一至周日（7 天）。
pub fn compute_week_dates(anchor: NaiveDate) -> [NaiveDate; 7] {
    let monday = anchor - Duration::days(anchor.weekday().num_days_from_monday() as i64);
    std::array::from_fn(|i| monday + Duration::days(i as i64))
}

/// 对分钟数进行磁吸优先、网格兜底对齐。返回 `(对齐后分钟, 命中的磁吸参考线)`.
pub fn snap_minute(
    raw_min: f32,
    step_min: i32,
    magnet_targets: &[i32],
    magnet_radius_min: f32,
) -> (i32, Option<i32>) {
    if magnet_radius_min > 0.0 {
        let mut best: Option<(f32, i32)> = None;
        for &t in magnet_targets {
            let clamped = t.clamp(0, 1440);
            let dist = (clamped as f32 - raw_min).abs();
            if dist <= magnet_radius_min && best.is_none_or(|(bd, _)| dist < bd) {
                best = Some((dist, clamped));
            }
        }
        if let Some((_, target)) = best {
            return (target, Some(target));
        }
    }
    let step = step_min.max(1) as f32;
    let snapped = ((raw_min / step).round() * step) as i32;
    (snapped.clamp(0, 1440), None)
}

/// TimeTagger 风格空白双击智能填缝：返回紧贴左右实际块（或当前时刻）的空隙区间。
pub fn find_gap_around(
    blocks: &[TimelineBlock],
    date: NaiveDate,
    click_min: i32,
    now_min: Option<i32>,
) -> (i32, i32) {
    let click = click_min.clamp(0, 1435);
    let mut prev_end: Option<i32> = None;
    let mut next_start: Option<i32> = None;
    for b in blocks {
        if b.date != date || b.kind != BlockKind::Actual {
            continue;
        }
        if b.end_min <= click {
            prev_end = Some(prev_end.map_or(b.end_min, |p| p.max(b.end_min)));
        }
        if b.start_min >= click {
            next_start = Some(next_start.map_or(b.start_min, |n| n.min(b.start_min)));
        }
    }

    match (prev_end, next_start) {
        (Some(pe), Some(ns)) if ns - pe >= MIN_BLOCK_MIN => {
            (pe.clamp(0, 1435), ns.clamp(pe + MIN_BLOCK_MIN, 1440))
        }
        (Some(pe), None) => {
            if let Some(nm) = now_min
                && nm > pe
                && nm - pe <= 240
                && nm - pe >= MIN_BLOCK_MIN
            {
                (pe.clamp(0, 1435), nm.clamp(pe + MIN_BLOCK_MIN, 1440))
            } else {
                let s = pe.clamp(0, 1435);
                let e = (s + 30).min(1440).max(s + MIN_BLOCK_MIN);
                (s, e)
            }
        }
        (None, Some(ns)) => {
            let e = ns.clamp(MIN_BLOCK_MIN, 1440);
            let s = (e - 30).max(0);
            (s, e)
        }
        _ => {
            let s = ((click as f32 / 15.0).floor() as i32 * 15).clamp(0, 1410);
            (s, (s + 30).min(1440))
        }
    }
}

/// 按本地日期对全部时间块（Actual / Planned / Fixed）按重叠连通簇独立分配泳道。
/// 非重叠块始终保持 `lane = 0, lane_count = 1`（全宽显示）；确定性排序杜绝刷新后列序抖动。
pub fn assign_day_lanes_all_kinds(blocks: &mut [TimelineBlock]) {
    let mut by_date: BTreeMap<NaiveDate, Vec<usize>> = BTreeMap::new();
    for (idx, b) in blocks.iter().enumerate() {
        by_date.entry(b.date).or_default().push(idx);
    }
    for (_date, mut idxs) in by_date {
        idxs.sort_by_key(|&idx| {
            let b = &blocks[idx];
            (b.start_min, b.end_min, kind_sort_rank(b.kind), b.id)
        });
        let flush_cluster = |blocks: &mut [TimelineBlock], cluster: &[usize]| {
            if cluster.is_empty() {
                return;
            }
            let mut lane_ends: Vec<i32> = Vec::new();
            let mut assigned: Vec<(usize, usize)> = Vec::with_capacity(cluster.len());
            for &idx in cluster {
                let s = blocks[idx].start_min;
                let e = blocks[idx].end_min.max(s + 1);
                let lane = lane_ends
                    .iter()
                    .position(|&le| le <= s)
                    .unwrap_or_else(|| {
                        lane_ends.push(e);
                        lane_ends.len() - 1
                    });
                if lane_ends[lane] < e {
                    lane_ends[lane] = e;
                }
                assigned.push((idx, lane));
            }
            let lane_count = lane_ends.len().max(1);
            for (idx, lane) in assigned {
                blocks[idx].lane = lane;
                blocks[idx].lane_count = lane_count;
            }
        };

        let mut cluster: Vec<usize> = Vec::new();
        let mut cluster_max_end = i32::MIN;
        for idx in idxs {
            let s = blocks[idx].start_min;
            let eff_end = blocks[idx].end_min.max((s + MIN_BLOCK_MIN).min(1440));
            if !cluster.is_empty() && s >= cluster_max_end {
                flush_cluster(blocks, &cluster);
                cluster.clear();
                cluster_max_end = i32::MIN;
            }
            cluster.push(idx);
            cluster_max_end = cluster_max_end.max(eff_end);
        }
        flush_cluster(blocks, &cluster);
    }
}

/// 按本地日期重新分配多泳道 `lane` / `lane_count`（统一覆盖 Actual / Planned / Fixed）。
pub fn reassign_day_lanes(blocks: &mut [TimelineBlock]) {
    assign_day_lanes_all_kinds(blocks);
}

pub fn format_hhmm(min: i32) -> String {
    let m = min.clamp(0, 1440);
    format!("{:02}:{:02}", m / 60, m % 60)
}

pub fn parse_hhmm(s: &str) -> Option<i32> {
    let trimmed = s.trim();
    let (hh_s, mm_s) = trimmed.split_once(':')?;
    let hh: i32 = hh_s.trim().parse().ok()?;
    let mm: i32 = mm_s.trim().parse().ok()?;
    if hh == 24 && mm == 0 {
        return Some(1440);
    }
    if (0..=23).contains(&hh) && (0..=59).contains(&mm) {
        Some(hh * 60 + mm)
    } else {
        None
    }
}

pub fn format_duration_short(mins: i32) -> String {
    let m = mins.max(0);
    let h = m / 60;
    let rem = m % 60;
    if h == 0 {
        format!("{rem}m")
    } else if rem == 0 {
        format!("{h}h")
    } else {
        format!("{h}h {rem}m")
    }
}

/// TimeTagger 风格等宽时长格式，如 `"0h 29m"`、`"1h 16m"`。
pub fn format_duration_hm(mins: i32) -> String {
    let m = mins.max(0);
    format!("{}h {:02}m", m / 60, m % 60)
}

/// 解析 `"0h 29m"`、`"1h15m"`、`"1h"`、`"45m"`、`"1:30"` 或纯分钟 `"30"` → 分钟数 (`1..=1440`)。
pub fn parse_duration_input(s: &str) -> Option<i32> {
    let t = s.trim().to_lowercase();
    if t.is_empty() {
        return None;
    }
    if let Some((hh_s, mm_s)) = t.split_once(':') {
        let h: i32 = hh_s.trim().parse().ok()?;
        let m: i32 = mm_s.trim().parse().ok()?;
        let total = h.checked_mul(60)?.checked_add(m)?;
        return (1..=1440).contains(&total).then_some(total);
    }
    if t.contains('h') || t.contains('m') {
        let mut h = 0i32;
        let mut m = 0i32;
        let mut rest = t.as_str();
        if let Some((hp, after)) = rest.split_once('h') {
            h = hp.trim().parse().ok()?;
            rest = after;
        }
        let rest_m = rest.trim().trim_end_matches('m').trim();
        if !rest_m.is_empty() {
            m = rest_m.parse().ok()?;
        }
        let total = h.checked_mul(60)?.checked_add(m)?;
        return (1..=1440).contains(&total).then_some(total);
    }
    let mins: i32 = t.parse().ok()?;
    (1..=1440).contains(&mins).then_some(mins)
}

#[cfg(test)]
mod drop_tests {
    use super::*;

    #[test]
    fn day_rail_metrics_shrinks_on_narrow_panes() {
        assert_eq!(day_rail_metrics(340.0), (24.0, 14.0));
        assert_eq!(day_rail_metrics(520.0), (RAIL_W, NECK_W));
    }

    #[test]
    fn drop_slot_from_relative_maps_single_and_dual_day_columns() {
        let state = TimelineCanvasState::default();
        let d0 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

        let (col0, date0, min0) = state
            .drop_slot_from_relative(360.0, 500.0, &[d0], 0.5, 0.5)
            .expect("single day drop");
        assert_eq!(col0, 0);
        assert_eq!(date0, d0);
        assert_eq!(min0 % 15, 0);
        assert!(min0 > 450 && min0 < 1140);

        let (cl, dl, _) = state
            .drop_slot_from_relative(540.0, 500.0, &[d0, d1], 0.3, 0.4)
            .expect("dual left drop");
        assert_eq!((cl, dl), (0, d0));

        let (cr, dr, _) = state
            .drop_slot_from_relative(540.0, 500.0, &[d0, d1], 0.8, 0.4)
            .expect("dual right drop");
        assert_eq!((cr, dr), (1, d1));
    }
}
